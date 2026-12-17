use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};
use tempfile::NamedTempFile;

#[derive(Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub caller: String,
    pub default_store: String,
    pub fallback_on_error: bool,
    pub stop_holders_on_unmount: bool,
    pub auto_sync: String,
    pub repos: BTreeMap<PathBuf, Repo>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            caller: "orca-cache".into(),
            default_store: "deps".into(),
            fallback_on_error: true,
            stop_holders_on_unmount: true,
            auto_sync: "on-stale".into(),
            repos: BTreeMap::new(),
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Repo {
    slug: String,
    pub mounts: Vec<Mount>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Mount {
    pub path: String,
    pub project: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub lockfile: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub base_lockfile_hash: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub base_dir_fingerprint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_sync: Option<String>,
    pub on_lockfile_drift: String,
    pub sync_compare: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub update_cmd: String,
    pub writeback: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub synced_at: String,
}

impl Mount {
    pub fn automatic(&self, cfg: &Config) -> bool {
        self.auto_sync.as_deref().unwrap_or(&cfg.auto_sync) == "on-stale"
    }
}

pub fn store<'a>(project: &'a str, default: &'a str) -> &'a str {
    project
        .split_once('/')
        .map(|(s, _)| s)
        .filter(|s| !s.is_empty())
        .unwrap_or(if default.is_empty() { "deps" } else { default })
}

pub fn safe_relative(rel: &str) -> bool {
    let p = Path::new(rel);
    p.file_name().is_some()
        && p.components().all(|c| match c {
            Component::Normal(s) => s != ".git",
            Component::CurDir => true,
            _ => false,
        })
}

pub fn missing(err: &anyhow::Error) -> bool {
    err.downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
}

fn is_json(path: &Path) -> bool {
    path.extension().is_some_and(|s| s == "json")
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let data = fs::read_to_string(path)?;
        let mut cfg: Self = if is_json(path) {
            serde_json::from_str(&data)?
        } else {
            toml::from_str(&data)?
        };
        let validate = |mode: &str| -> Result<()> {
            ensure!(
                matches!(mode, "on-stale" | "off"),
                "invalid auto_sync {mode:?}: expected \"on-stale\" or \"off\""
            );
            Ok(())
        };
        validate(&cfg.auto_sync)?;
        for repo in cfg.repos.values_mut() {
            for m in &mut repo.mounts {
                ensure!(safe_relative(&m.path), "invalid mount path {:?}", m.path);
                if let Some(mode) = &m.auto_sync {
                    validate(mode)?
                }
                if m.on_lockfile_drift.is_empty() {
                    m.on_lockfile_drift = "warn".into()
                }
                if m.sync_compare.is_empty() {
                    m.sync_compare = "size-only".into()
                }
            }
        }
        Ok(cfg)
    }

    // Merge only the fields observed before rsync into the newest config.
    pub fn persist(path: &Path, root: &Path, updates: &[Mount]) -> Result<()> {
        let _lock = lock(&lock_path(path, "config.lock"))?;
        let mut cfg = Self::load(path)?;
        let repo = cfg
            .repos
            .get_mut(root)
            .context("repository removed from config")?;
        ensure!(
            updates
                .iter()
                .all(|u| repo.mounts.iter().any(|m| m.path == u.path
                    && m.project == u.project
                    && m.lockfile == u.lockfile)),
            "mount changed during sync"
        );
        let mut changed = false;
        for m in &mut repo.mounts {
            if let Some(new) = updates
                .iter()
                .find(|u| u.path == m.path && u.project == m.project)
            {
                if !new.base_lockfile_hash.is_empty() && new.lockfile == m.lockfile {
                    m.base_lockfile_hash.clone_from(&new.base_lockfile_hash)
                }
                if !new.base_dir_fingerprint.is_empty() {
                    m.base_dir_fingerprint.clone_from(&new.base_dir_fingerprint)
                }
                m.synced_at.clone_from(&new.synced_at);
                changed = true;
            }
        }
        if changed {
            let data = if is_json(path) {
                json_data(&cfg)?
            } else {
                toml::to_string(&cfg)?
            };
            atomic_write(path, &data)?;
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
pub struct State {
    version: u32,
    pub syncs: BTreeMap<PathBuf, PendingSync>,
    #[serde(deserialize_with = "null_default")]
    pub worktrees: BTreeMap<PathBuf, Worktree>,
}

fn null_default<'de, D: serde::Deserializer<'de>, T: Deserialize<'de> + Default>(
    d: D,
) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Worktree {
    pub repo_root: PathBuf,
    #[serde(deserialize_with = "null_default")]
    pub mounts: Vec<Record>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PendingSync {
    pub record: Record,
    pub update: Mount,
    pub config: PathBuf,
    pub published: Option<String>,
    pub source_commit: Option<String>,
    pub outcome: String,
}
#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Forking,
    Mounting,
    #[default]
    Mounted,
    Publishing,
    Published,
    Cleanup,
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Record {
    pub phase: Phase,
    pub home: PathBuf,
    pub workspace_id: String,
    pub branch_id: String,
    pub source: Option<crate::sysmount::Source>,
    pub caller: Option<String>,
    pub listed_at: Option<String>,
    pub directory: Option<(u64, u64)>,
    pub rel_path: String,
    pub mount_path: PathBuf,
    pub project: String,
    pub branch: String,
    pub workspace: String,
    #[serde(default)]
    pub mounted_at: String,
}

impl Record {
    pub fn validate(&self, wt: &Path) -> Result<()> {
        ensure!(
            wt.is_absolute()
                && wt.parent().is_some()
                && !wt.components().any(|c| c == Component::ParentDir)
                && match wt.symlink_metadata() {
                    Ok(m) => m.is_dir(),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => true,
                    Err(e) => return Err(e.into()),
                }
                && safe_relative(&self.rel_path)
                && self.mount_path == wt.join(&self.rel_path)
                && self.branch != "main"
                && !self.branch.is_empty()
                && self.workspace == format!("host:{}", self.branch),
            "unsafe mount record for {}",
            self.mount_path.display()
        );
        check_parents(wt, self.mount_path.parent().context("invalid target")?)?;
        Ok(())
    }
}

pub fn with_state<T>(path: &Path, op: impl FnOnce(&mut State) -> Result<(bool, T)>) -> Result<T> {
    let _lock = lock(&lock_path(path, "state.lock"))?;
    let mut state: State = match fs::read(path) {
        Ok(data) => serde_json::from_slice(&data).context("parse state.json")?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => State::default(),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        state.version <= 2,
        "unsupported cache state version {}",
        state.version
    );
    state.version = 2;
    let (changed, result) = op(&mut state)?;
    if changed {
        atomic_write(path, &json_data(&state)?)?
    }
    Ok(result)
}

fn json_data(v: &impl Serialize) -> Result<String> {
    Ok(serde_json::to_string_pretty(v)? + "\n")
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn atomic_write(path: &Path, data: &str) -> Result<()> {
    let dir = parent(path);
    let mut tmp = NamedTempFile::new_in(dir)?;
    tmp.write_all(data.as_bytes())?;
    let mode = fs::metadata(path).map_or(0o644, |m| m.permissions().mode() & 0o777);
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn lock_path(path: &Path, default: &str) -> PathBuf {
    if path.ends_with("state.json") || path.ends_with("config.toml") {
        parent(path).join(default)
    } else {
        let mut name = path.as_os_str().to_owned();
        name.push(".lock");
        name.into()
    }
}

fn open_lock(path: &Path) -> Result<File> {
    fs::create_dir_all(parent(path))?;
    Ok(OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o644)
        .open(path)?)
}

pub fn lock(path: &Path) -> Result<File> {
    let f = open_lock(path)?;
    f.lock()
        .with_context(|| format!("flock {}", path.display()))?;
    Ok(f)
}

pub fn keyed_lock(state: &Path, kind: &str, key: &[u8]) -> PathBuf {
    let hash = format!("{:x}", Sha256::digest(key));
    parent(state).join(format!("{kind}-{}.lock", &hash[..16]))
}

pub fn sync_lock(
    state: &Path,
    root: &Path,
    m: &Mount,
    on_wait: impl FnOnce(),
) -> Result<(File, bool)> {
    let clean: PathBuf = Path::new(&m.path)
        .components()
        .filter(|c| *c != Component::CurDir)
        .collect();
    let key = format!("{}\0{}", root.display(), clean.display());
    let f = open_lock(&keyed_lock(state, "sync", key.as_bytes()))?;
    match f.try_lock() {
        Ok(()) => Ok((f, false)),
        Err(fs::TryLockError::WouldBlock) => {
            on_wait();
            f.lock()?;
            Ok((f, true))
        }
        Err(fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

pub fn check_parents(wt: &Path, parent: &Path) -> Result<()> {
    let mut dir = wt.to_owned();
    for part in parent.strip_prefix(wt)?.components() {
        dir.push(part);
        match dir.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(e) => return Err(e.into()),
            Ok(meta) => {
                ensure!(
                    !meta.is_symlink(),
                    "refusing symlink ancestor {}",
                    dir.display()
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn defaults_and_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        for file in ["config.toml", "custom.json"] {
            let p = dir.path().join(file);
            let mut cfg = Config::default();
            let root = Path::new("/repo #1");
            let repo = cfg.repos.entry(root.into()).or_default();
            repo.mounts.push(Mount {
                path: "node_modules".into(),
                project: "deps/nm".into(),
                update_cmd: "echo '# keep'".into(),
                ..Default::default()
            });
            repo.mounts.push(Mount {
                path: "target".into(),
                project: "other/t".into(),
                auto_sync: Some("off".into()),
                sync_compare: "checksum".into(),
                writeback: true,
                ..Default::default()
            });
            let data = if is_json(&p) {
                json_data(&cfg).unwrap()
            } else {
                toml::to_string(&cfg).unwrap()
            };
            fs::write(&p, data).unwrap();
            let mut updates = Config::load(&p).unwrap().repos[root].mounts.clone();
            updates[0].base_dir_fingerprint = "fp1:abc".into();
            updates[1].synced_at = "2026-01-01T00:00:00Z".into();
            Config::persist(&p, root, &updates).unwrap();
            let saved = Config::load(&p).unwrap();
            let m = &saved.repos[root].mounts;
            assert!(m[0].automatic(&saved) && !m[1].automatic(&saved));
            assert_eq!(m[0].base_dir_fingerprint, "fp1:abc");
            assert_eq!(m[0].sync_compare, "size-only");
            assert_eq!(m[0].update_cmd, "echo '# keep'");
            assert_eq!(m[1].sync_compare, "checksum");
            assert!(m[1].writeback);
            assert_eq!(m[1].synced_at, updates[1].synced_at);
        }
        let p = dir.path().join("minimal.toml");
        fs::write(&p, "").unwrap();
        assert_eq!(Config::load(&p).unwrap().auto_sync, "on-stale");
        fs::write(&p, "auto_sync='always'").unwrap();
        assert!(Config::load(&p).is_err());
        for rel in ["../outside", "/repo", ".git/objects", ".", "a/../../b"] {
            assert!(!safe_relative(rel))
        }
        assert_eq!(
            lock_path(Path::new("/a/custom.json"), "state.lock"),
            Path::new("/a/custom.json.lock")
        );
    }

    #[test]
    fn concurrent_state_and_config_writers() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        let state = dir.path().join("state.json");
        let data = (0..16)
            .map(|i| format!("[[repos.'/repo'.mounts]]\npath='dir{i}'\nproject='deps/p{i}'\n"))
            .collect::<String>();
        fs::write(&cfg, data).unwrap();
        let root = Path::new("/repo");
        std::thread::scope(|s| {
            for i in 0..16 {
                let (cfg, state) = (&cfg, &state);
                s.spawn(move || {
                    let mut m = Config::load(cfg).unwrap().repos[root].mounts[i].clone();
                    m.base_lockfile_hash = format!("sha256:{i}");
                    Config::persist(cfg, root, &[m]).unwrap();
                    with_state(state, |st| {
                        st.worktrees
                            .insert(format!("/wt{i}").into(), Worktree::default());
                        Ok((true, ()))
                    })
                    .unwrap()
                });
            }
        });
        let saved = Config::load(&cfg).unwrap();
        for (i, m) in saved.repos[root].mounts.iter().enumerate() {
            assert_eq!(m.base_lockfile_hash, format!("sha256:{i}"))
        }
        assert_eq!(
            with_state(&state, |st| Ok((false, st.worktrees.len()))).unwrap(),
            16
        );
        assert!(dir.path().join("config.lock").exists() && dir.path().join("state.lock").exists());
    }
}
