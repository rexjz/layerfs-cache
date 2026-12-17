use crate::config::Mount;
use anyhow::{ensure, Result};
use jiff::Timestamp;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, Metadata},
    io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
};

const CARGO_LOCK: &str = ".cargo-lock";
const LIMIT: usize = 2048;

pub fn file_hash(path: &Path) -> io::Result<String> {
    let mut hash = Sha256::new();
    io::copy(&mut File::open(path)?, &mut hash)?;
    Ok(format!("sha256:{:x}", hash.finalize()))
}

fn sorted(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut entries = fs::read_dir(dir)?
        .map(|e| e.map(|e| e.path()))
        .collect::<io::Result<Vec<_>>>()?;
    entries.sort_unstable();
    Ok(entries)
}

#[derive(Default)]
struct Fingerprint {
    hash: Sha256,
    latest: Option<i128>,
}

impl Fingerprint {
    fn observe(&mut self, meta: &Metadata) -> i128 {
        let ns = meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128;
        self.latest = self.latest.max(Some(ns));
        ns
    }

    // fp1 hashes raw Unix path bytes and tab-delimited lstat fields, in byte order.
    fn record(&mut self, rel: &Path, meta: &Metadata, with_time: bool) {
        let kind = if meta.is_symlink() {
            "symlink"
        } else if meta.is_dir() {
            "dir"
        } else if meta.is_file() {
            "file"
        } else {
            "other"
        };
        self.hash.update(rel.as_os_str().as_bytes());
        self.hash.update(format!("\t{kind}"));
        if with_time {
            let ns = self.observe(meta);
            self.hash.update(format!("\t{}\t{ns}", meta.len()));
        }
        self.hash.update(b"\n");
    }

    fn scan(dir: &Path) -> Result<(String, Option<i128>)> {
        ensure!(
            dir.symlink_metadata()?.is_dir(),
            "{} is not a directory",
            dir.display()
        );
        let entries = sorted(dir)?;
        let node = dir.ends_with("node_modules")
            || entries.iter().any(|p| {
                p.ends_with(".pnpm")
                    || p.ends_with(".modules.yaml")
                    || p.ends_with(".package-lock.json")
            });
        let mut fp = Self::default();
        for p in entries {
            if p.ends_with(CARGO_LOCK) {
                continue;
            }
            let Ok(meta) = p.symlink_metadata() else {
                continue;
            };
            let rel = p.strip_prefix(dir)?;
            // A profile's mtime changes when Cargo creates its lock. Only hash its children.
            fp.record(rel, &meta, node || !meta.is_dir());
            if !meta.is_dir() || (node && !rel.as_os_str().as_bytes().starts_with(b"@")) {
                continue;
            }
            let Ok(children) = sorted(&p) else { continue };
            if !node && children.is_empty() {
                fp.observe(&meta);
            }
            for (i, child) in children
                .iter()
                .filter(|p| !p.ends_with(CARGO_LOCK))
                .enumerate()
            {
                if i == LIMIT {
                    fp.hash.update(rel.as_os_str().as_bytes());
                    fp.hash
                        .update(format!("/__overflow__\t{}\n", children.len()));
                    break;
                }
                if let Ok(meta) = child.symlink_metadata() {
                    fp.record(child.strip_prefix(dir)?, &meta, true)
                }
            }
        }
        if node {
            for rel in [".pnpm/lock.yaml", ".pnpm/.modules.yaml"] {
                if let Ok(meta) = dir.join(rel).symlink_metadata() {
                    fp.record(Path::new(rel), &meta, true)
                }
            }
        }
        Ok((format!("fp1:{:x}", fp.hash.finalize()), fp.latest))
    }
}

pub struct Snapshot {
    pub hash: String,
    pub fingerprint: String,
    pub reason: Option<&'static str>,
    pub baseline: Option<&'static str>,
}

impl Snapshot {
    pub fn read(root: &Path, m: &Mount) -> Self {
        let hash = if m.lockfile.is_empty() {
            String::new()
        } else {
            file_hash(&root.join(&m.lockfile)).unwrap_or_default()
        };
        let (fingerprint, latest) = Fingerprint::scan(&root.join(&m.path)).unwrap_or_default();
        let lock = !hash.is_empty() && !m.base_lockfile_hash.is_empty();
        let dir = !fingerprint.is_empty() && !m.base_dir_fingerprint.is_empty();
        let reason = if lock && hash != m.base_lockfile_hash {
            Some("lockfile_changed")
        } else if dir && fingerprint != m.base_dir_fingerprint {
            Some("dir_fingerprint_changed")
        } else if !dir && newer(latest, &m.synced_at) {
            Some("dir_newer_than_synced_at")
        } else {
            None
        };
        let baseline = if lock {
            Some("lockfile_unchanged")
        } else if dir {
            Some("dir_unchanged")
        } else {
            None
        };
        Self {
            hash,
            fingerprint,
            reason,
            baseline,
        }
    }

    pub fn apply(&self, m: &mut Mount) {
        if !self.hash.is_empty() {
            m.base_lockfile_hash.clone_from(&self.hash)
        }
        if !self.fingerprint.is_empty() {
            m.base_dir_fingerprint.clone_from(&self.fingerprint)
        }
        m.synced_at = now();
    }
}

pub fn now() -> String {
    format!("{:.0}", Timestamp::now())
}

fn newer(latest: Option<i128>, synced: &str) -> bool {
    let (Some(ns), Ok(ts)) = (latest, synced.parse::<Timestamp>()) else {
        return false;
    };
    if ts.subsec_nanosecond() == 0 {
        ns.div_euclid(1_000_000_000) > ts.as_second() as i128
    } else {
        ns > ts.as_nanosecond()
    }
}

pub fn busy_lock(dir: &Path) -> Option<PathBuf> {
    let profiles = sorted(dir).unwrap_or_default();
    std::iter::once(dir)
        .chain(
            profiles
                .iter()
                .filter(|p| p.symlink_metadata().is_ok_and(|m| m.is_dir()))
                .map(PathBuf::as_path),
        )
        .map(|p| p.join(CARGO_LOCK))
        .find(|p| {
            p.symlink_metadata().is_ok_and(|m| m.is_file())
                && File::open(p)
                    .is_ok_and(|f| matches!(f.try_lock(), Err(fs::TryLockError::WouldBlock)))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dual_staleness_cargo_and_synced_at() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        let target = root.join("target");
        let mut m = Mount {
            path: "target".into(),
            lockfile: "Cargo.lock".into(),
            ..Default::default()
        };
        fs::create_dir_all(target.join("debug")).unwrap();
        fs::write(root.join("Cargo.lock"), "v1").unwrap();
        let initial = Snapshot::read(root, &m);
        assert_eq!(
            initial.fingerprint,
            format!("fp1:{:x}", Sha256::digest(b"debug\tdir\n"))
        );
        initial.apply(&mut m);
        let lock = target.join("debug/.cargo-lock");
        let f = File::create(&lock).unwrap();
        f.lock().unwrap();
        assert_eq!(busy_lock(&target), Some(lock));
        assert_eq!(Snapshot::read(root, &m).reason, None);
        drop(f);
        assert_eq!(busy_lock(&target), None);
        fs::create_dir(target.join("release")).unwrap();
        assert_eq!(
            Snapshot::read(root, &m).reason,
            Some("dir_fingerprint_changed")
        );
        m.base_dir_fingerprint.clear();
        m.synced_at = "2000-01-01T00:00:00Z".into();
        assert_eq!(
            Snapshot::read(root, &m).reason,
            Some("dir_newer_than_synced_at")
        );
        fs::write(root.join("Cargo.lock"), "v2").unwrap();
        assert_eq!(Snapshot::read(root, &m).reason, Some("lockfile_changed"));
        assert!(!newer(Some(99), "1970-01-01T00:00:00Z"));
        assert!(newer(Some(99), "1970-01-01T00:00:00.000000001Z"));
    }
    #[test]
    fn pnpm_metadata_and_scope() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        fs::create_dir_all(root.join(".pnpm/pkg")).unwrap();
        fs::create_dir(root.join("@org")).unwrap();
        let read = || Fingerprint::scan(root).unwrap().0;
        let first = read();
        fs::write(root.join(".pnpm/pkg/data"), "deep").unwrap();
        assert_eq!(first, read());
        fs::write(root.join(".pnpm/lock.yaml"), "v1").unwrap();
        let second = read();
        fs::write(root.join(".pnpm/lock.yaml"), "version 2").unwrap();
        assert_ne!(second, read());
        let third = read();
        fs::write(root.join("@org/app"), "v").unwrap();
        assert_ne!(third, read());
    }
}
