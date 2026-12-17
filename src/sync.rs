use crate::{
    config::{self, Config, Mount, PendingSync, Phase, Record},
    empty,
    freshness::{busy_lock, Snapshot},
    identity::{self, Host},
    optional_list, pretty, App,
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{fs, path::Path, process::Command, time::Instant};

pub fn nonce() -> Result<String> {
    let mut b = [0; 3];
    getrandom::fill(&mut b).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(format!("{:02x}{:02x}{:02x}", b[0], b[1], b[2]))
}

fn rsync_args(mode: Option<&str>) -> Result<Vec<&'static str>> {
    let mut args = vec!["-a"];
    if let Some(mode) = mode {
        let compare = match mode {
            "size-only" => "--size-only",
            "checksum" => "--checksum",
            _ => bail!("invalid sync_compare {mode:?}: expected \"size-only\" or \"checksum\""),
        };
        // Publishing changes mtimes. Avoid dirtying an otherwise unchanged overlay.
        args.extend(["--delete", compare, "--no-times"]);
    }
    args.extend(["--no-specials", "--no-devices", "--chmod=ug-s,-t"]);
    Ok(args)
}

fn rsync(src: &Path, dst: &Path, mode: Option<&str>) -> Result<u128> {
    let start = Instant::now();
    let out = Command::new("rsync")
        .args(rsync_args(mode)?)
        .arg(src.join(""))
        .arg(dst.join(""))
        .output()?;
    ensure!(
        out.status.success(),
        "{}\n{}{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(start.elapsed().as_millis())
}

#[derive(Default)]
pub struct AutoSync {
    pub synced: bool,
    pub ms: u128,
    pub waited: bool,
    pub skipped: String,
}

struct SyncResult {
    report: Value,
    outcome: String,
    unchanged: bool,
}

impl App {
    pub fn init(&self, root: &Path, mounts: &[Mount]) -> Result<()> {
        self.client.home()?;
        let default = config::store("", &self.cfg.default_store);
        self.client.ensure_store(default)?;
        let mut items = Vec::new();
        let mut updates = mounts.to_vec();
        for m in &mut updates {
            let src = root.join(&m.path);
            ensure!(
                !empty(&src).with_context(|| format!("source dir {}", src.display()))?,
                "source dir {} is empty",
                src.display()
            );
            let store = config::store(&m.project, default);
            if store != default {
                self.client.ensure_store(store)?
            }
            let before = Snapshot::read(root, m);
            let stage = tempfile::Builder::new()
                .prefix("layerfs-cache-stage-")
                .tempdir()?;
            let rsync_ms = rsync(&src, stage.path(), None)
                .with_context(|| format!("rsync staging {}", src.display()))?;
            let init_ms = self
                .client
                .init(&m.project, stage.path())
                .with_context(|| format!("project init {}", m.project))?;
            before.apply(m);
            let mut item = json!({"rel_path":m.path,"project":m.project,"rsync_ms":rsync_ms,"project_init_ms":init_ms});
            if !before.hash.is_empty() {
                item["base_lockfile_hash"] = json!(before.hash)
            }
            if !before.fingerprint.is_empty() {
                item["base_dir_fingerprint"] = json!(before.fingerprint)
            }
            items.push(item);
            if !self.opts.json {
                println!(
                    "init {} -> {} (rsync={rsync_ms}ms, project_init={init_ms}ms)",
                    m.path, m.project
                )
            }
        }
        Config::persist(&self.opts.config, root, &updates)
            .with_context(|| format!("update config {}", self.opts.config.display()))?;
        if self.opts.json {
            pretty(json!({"repo_root":root,"items":optional_list(&items)}))
        }
        Ok(())
    }

    pub fn sync(&self, root: &Path, mounts: &[Mount]) -> Result<()> {
        let mut items = Vec::new();
        for mut m in mounts
            .iter()
            .filter(|m| self.opts.dir.is_empty() || self.opts.dir == m.path)
            .cloned()
        {
            let result = self
                .sync_locked(root, &mut m, None)
                .with_context(|| format!("sync {}", m.path))?;
            if let Some(item) = result {
                items.push(item)
            }
        }
        ensure!(
            self.opts.dir.is_empty() || !items.is_empty(),
            "no configured mount matching --dir {:?} in {}",
            self.opts.dir,
            root.display()
        );
        if self.opts.json {
            pretty(json!({"repo_root":root,"items":optional_list(&items)}))
        }
        Ok(())
    }

    pub fn refresh(&self, root: &Path, m: &mut Mount) -> Result<AutoSync> {
        let mut auto = AutoSync::default();
        if self.pending(root, m)?.is_some()
            || (m.automatic(&self.cfg) && Snapshot::read(root, m).reason.is_some())
        {
            self.sync_locked(root, m, Some(&mut auto))?;
        }
        Ok(auto)
    }

    // Manual sync and Orca setup share the same lock, including the metadata write.
    fn sync_locked(
        &self,
        root: &Path,
        m: &mut Mount,
        mut auto: Option<&mut AutoSync>,
    ) -> Result<Option<Value>> {
        let label = if auto.is_some() {
            "mount: waiting for in-progress auto_sync"
        } else {
            "sync: waiting for in-progress sync"
        };
        let (_guard, waited) = config::sync_lock(&self.opts.state, root, m, || {
            eprintln!("layerfs-cache {label} on {} ({})", m.path, m.project)
        })?;
        let cfg = Config::load(&self.opts.config)?;
        *m = cfg
            .repos
            .get(root)
            .and_then(|r| r.mounts.iter().find(|x| x.path == m.path))
            .context("mount removed from config")?
            .clone();
        let start = Instant::now();
        if let Some(mut p) = self.pending(root, m)? {
            self.finish_sync(root, m, &mut p)
                .context("recover pending sync")?;
            if p.record.phase == Phase::Published {
                if let Some(a) = auto {
                    a.synced = true;
                }
                if !self.opts.json {
                    eprintln!("recovered previous sync for {}", m.path)
                }
                return Ok(Some(
                    json!({"rel_path":m.path,"project":m.project,"recovered":true,"publish_outcome":p.outcome,"unchanged":p.outcome=="skipped_unchanged"}),
                ));
            }
        }
        let before = Snapshot::read(root, m);
        if let Some(a) = auto.as_mut() {
            a.waited = waited;
            if !m.automatic(&cfg) {
                return Ok(None);
            }
            let Some(reason) = before.reason else {
                if waited {
                    eprintln!("layerfs-cache mount: base for {} ({}) already refreshed by concurrent sync",m.path,m.project)
                }
                return Ok(None);
            };
            if let Some(p) = busy_lock(&root.join(&m.path)) {
                eprintln!("layerfs-cache mount: warning: skipping auto_sync for {}: busy cargo lock {}; mounting existing base",m.path,p.display());
                a.skipped = format!("cargo_lock_busy:{}", p.display());
                return Ok(None);
            }
            eprintln!(
                "layerfs-cache mount: auto_sync {} -> {} ({reason})",
                m.path, m.project
            );
        } else if !self.opts.force && before.reason.is_none() {
            if let Some(skip) = before.baseline {
                let mut report = json!({"rel_path":m.path,"project":m.project,"skipped":true,"skip_reason":skip,"unchanged":true,"publish_outcome":format!("skipped_{skip}"),"total_ms":start.elapsed().as_millis()});
                if !before.fingerprint.is_empty() {
                    report["base_dir_fingerprint"] = json!(before.fingerprint)
                }
                if !self.opts.json {
                    let lock = if skip == "lockfile_unchanged" {
                        format!("lockfile {} and ", m.lockfile)
                    } else {
                        String::new()
                    };
                    println!("sync {} -> {}: skipped ({lock}directory fingerprint unchanged; pass --force to resync)",m.path,m.project);
                }
                return Ok(Some(report));
            }
        }
        let result = match self.transfer(root, m, &before, start, auto.is_none() && !self.opts.json)
        {
            Ok(r) => r,
            Err(e) => {
                if let Some(mut p) = self.pending(root, m)? {
                    if matches!(p.record.phase, Phase::Publishing | Phase::Published) {
                        return Err(e).context("publication pending; retry sync");
                    }
                    if let Err(cleanup) = self.finish_sync(root, m, &mut p) {
                        return Err(e).context(format!("sync rollback pending: {cleanup:#}"));
                    }
                }
                if let Some(a) = auto {
                    if !cfg.fallback_on_error {
                        return Err(e).with_context(|| format!("auto_sync {}", m.path));
                    }
                    eprintln!("layerfs-cache mount: warning: auto_sync {} failed (fallback_on_error=true): {e:#}; mounting existing base",m.path);
                    a.skipped = format!("sync_error:{e:#}");
                    return Ok(None);
                } else {
                    return Err(e);
                }
            }
        };
        let mut p = self
            .pending(root, m)?
            .context("missing publication journal")?;
        self.finish_sync(root, m, &mut p)?;
        if let Some(a) = auto {
            a.synced = true;
            a.ms = start.elapsed().as_millis();
            eprintln!("layerfs-cache mount: auto_sync {} -> {} done in {}ms (unchanged={} publish_outcome={})",m.path,m.project,a.ms,result.unchanged,result.outcome)
        }
        Ok(Some(result.report))
    }

    fn pending(&self, root: &Path, m: &Mount) -> Result<Option<PendingSync>> {
        config::with_state(&self.opts.state, |st| {
            Ok((false, st.syncs.get(&root.join(&m.path)).cloned()))
        })
    }
    fn checkpoint(&self, root: &Path, p: &PendingSync) -> Result<()> {
        config::with_state(&self.opts.state, |st| {
            st.syncs.insert(root.join(&p.update.path), p.clone());
            Ok((true, ()))
        })
    }
    // A failed checkpoint can leave the on-disk intent without the new ID.
    // Use the in-memory receipt while it is still available.
    fn save_created(&self, root: &Path, p: &PendingSync) -> Result<()> {
        if let Err(write) = self.checkpoint(root, p) {
            if let Err(cleanup) = self.discard_sync(&p.record) {
                return Err(write).context(format!("save failed and cleanup pending for {} (branch id {}, workspace id {}): {cleanup:#}",p.record.workspace,p.record.branch_id,p.record.workspace_id));
            }
            return Err(write).context("save sync identity");
        }
        Ok(())
    }
    fn discard_sync(&self, r: &Record) -> Result<()> {
        if Host::read(self)?.present(r)? {
            ensure!(
                matches!(r.phase, Phase::Mounted | Phase::Mounting),
                "unexpected active sync workspace"
            );
            r.require_live(self)?;
            self.client.unmount(r, true, false)?;
        }
        r.cleanup_detached(self)
    }
    fn finish_sync(&self, root: &Path, m: &mut Mount, p: &mut PendingSync) -> Result<()> {
        let r = &p.record;
        let parent = r.mount_path.parent().context("missing sync directory")?;
        r.validate(parent)?;
        ensure!(
            r.branch.starts_with("sync-")
                && r.rel_path.starts_with("layerfs-cache-sync-")
                && r.directory.is_some()
                && r.project == m.project
                && p.update.project == m.project
                && p.update.path == m.path
                && p.update.lockfile == m.lockfile
                && p.config == crate::canonical(&self.opts.config)?,
            "pending sync identity changed"
        );
        r.check_home()?;
        if r.phase == Phase::Publishing {
            let source = p
                .source_commit
                .as_deref()
                .context("publication outcome unknown: missing source commit")?;
            let commit = self
                .client
                .verify_publish(&m.project, &r.branch, source)
                .context("publication outcome unknown; retaining sync journal and branch")?;
            p.published = Some(commit);
            p.outcome = "published".into();
            p.record.phase = Phase::Published;
            self.checkpoint(root, p)?;
        }
        let r = &p.record;
        if r.phase == Phase::Published {
            let main = self
                .client
                .branch(&m.project, "main")?
                .context("missing main")?;
            ensure!(
                Some(&main.commit) == p.published.as_ref(),
                "main changed after publication; retaining journal"
            );
        }
        self.discard_sync(r)?;
        if r.phase == Phase::Published {
            ensure!(
                self.client
                    .branch(&m.project, "main")?
                    .is_some_and(|b| Some(&b.commit) == p.published.as_ref()),
                "main changed during cleanup"
            );
            Config::persist(&self.opts.config, root, std::slice::from_ref(&p.update))
                .context("persist published sync")?;
            m.base_lockfile_hash
                .clone_from(&p.update.base_lockfile_hash);
            m.base_dir_fingerprint
                .clone_from(&p.update.base_dir_fingerprint);
            m.synced_at.clone_from(&p.update.synced_at);
        }
        config::with_state(&self.opts.state, |st| {
            st.syncs.remove(&root.join(&m.path));
            Ok((true, ()))
        })
    }
    fn transfer(
        &self,
        root: &Path,
        m: &Mount,
        before: &Snapshot,
        start: Instant,
        verbose: bool,
    ) -> Result<SyncResult> {
        let src = root.join(&m.path);
        fs::metadata(&src).with_context(|| format!("source dir {}", src.display()))?;
        let dir = tempfile::Builder::new()
            .prefix("layerfs-cache-sync-")
            .tempdir()?;
        let path = dir.path().canonicalize()?;
        let name = format!("sync-{}-{}", jiff::Timestamp::now().as_second(), nonce()?);
        let mut p = PendingSync {
            config: crate::canonical(&self.opts.config)?,
            update: m.clone(),
            published: None,
            source_commit: None,
            outcome: String::new(),
            record: Record {
                phase: Phase::Forking,
                home: identity::home()?,
                project: m.project.clone(),
                branch: name.clone(),
                workspace: format!("host:{name}"),
                mount_path: path.clone(),
                rel_path: path.file_name().unwrap().to_string_lossy().into_owned(),
                directory: Some(identity::directory(&path)?),
                ..Default::default()
            },
        };
        self.checkpoint(root, &p)?;
        // Never recursively delete a mountpoint, even on failed rollback.
        let _ = dir.keep();
        let (branch, fork) = self.client.fork(&m.project, &name).context("branch fork")?;
        p.record.branch_id = branch.id;
        p.record.phase = Phase::Mounting;
        self.save_created(root, &p)?;
        ensure!(
            identity::directory(&path)? == p.record.directory.unwrap()
                && !crate::sysmount::mounts()?.contains_key(&path)
                && empty(&path)?,
            "temporary directory changed"
        );
        let (ws, mount) = self
            .client
            .mount(m, &name, &path)
            .context("workspace mount")?;
        p.record.capture(ws)?;
        self.save_created(root, &p)?;
        p.record.bind(self)?;
        self.checkpoint(root, &p)?;
        let compare = &m.sync_compare;
        p.record.require_live(self)?;
        let copy = rsync(&src, &path, Some(compare)).context("rsync into sync workspace")?;
        let label = if before.hash.is_empty() {
            "no-lockfile"
        } else {
            &before.hash
        };
        p.record.require_live(self)?;
        let (commit, commit_ms) = self
            .client
            .commit(&p.record, label)
            .context("workspace commit")?;
        p.record.require_live(self)?;
        let unmount = self
            .client
            .unmount(&p.record, false, false)
            .context("workspace unmount")?;
        ensure!(
            !Host::read(self)?.present(&p.record)? && p.record.check_branch(self)?,
            "cannot verify detached sync branch"
        );
        let unchanged = commit.unchanged;
        before.apply(&mut p.update);
        let (outcome, publish) = if unchanged {
            p.published = Some(branch.commit);
            ("skipped_unchanged".to_string(), 0)
        } else {
            let id = commit.commit.as_ref().context("missing commit id")?;
            ensure!(
                self.client
                    .branch(&m.project, &name)?
                    .is_some_and(|b| b.id == p.record.branch_id && &b.commit == id),
                "sync branch changed"
            );
            p.source_commit = Some(id.clone());
            p.record.phase = Phase::Publishing;
            self.checkpoint(root, &p)?;
            let (v, ms) = self
                .client
                .publish(&m.project, &name)
                .context("branch publish")?;
            ensure!(
                v["branch"] == name && v["source_commit"] == *id,
                "publish response mismatch"
            );
            p.published = Some(
                v["commit"]
                    .as_str()
                    .context("missing published commit")?
                    .into(),
            );
            (
                v["outcome"]
                    .as_str()
                    .context("missing publish outcome")?
                    .into(),
                ms,
            )
        };
        p.record.phase = Phase::Published;
        p.outcome = outcome.clone();
        self.checkpoint(root, &p)?;
        let total = start.elapsed().as_millis();
        let mut report = json!({"rel_path":m.path,"project":m.project,"sync_compare":compare,"total_ms":total,"unchanged":unchanged});
        for (key, ms) in [
            ("fork_ms", fork),
            ("mount_ms", mount),
            ("rsync_ms", copy),
            ("commit_ms", commit_ms),
            ("unmount_ms", unmount),
            ("publish_ms", publish),
        ] {
            if ms != 0 {
                report[key] = json!(ms)
            }
        }
        if let Some(id) = commit.commit.filter(|s| !s.is_empty()) {
            report["commit"] = json!(id)
        }
        if !outcome.is_empty() {
            report["publish_outcome"] = json!(outcome)
        }
        if !before.fingerprint.is_empty() {
            report["base_dir_fingerprint"] = json!(before.fingerprint)
        }
        if verbose {
            println!("sync {} -> {}: total={total}ms (compare={compare} fork={fork}ms mount={mount}ms rsync={copy}ms commit={commit_ms}ms unmount={unmount}ms publish={publish}ms) unchanged={unchanged} publish_outcome={outcome}",m.path,m.project)
        }
        Ok(SyncResult {
            report,
            outcome,
            unchanged,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sanitized_copy_arguments() {
        assert_eq!(
            rsync_args(None).unwrap(),
            ["-a", "--no-specials", "--no-devices", "--chmod=ug-s,-t"]
        );
        for mode in ["size-only", "checksum"] {
            assert_eq!(
                rsync_args(Some(mode)).unwrap(),
                [
                    "-a",
                    "--delete",
                    &format!("--{mode}"),
                    "--no-times",
                    "--no-specials",
                    "--no-devices",
                    "--chmod=ug-s,-t"
                ]
            );
        }
        assert!(rsync_args(Some("mtime")).is_err());
    }
}
