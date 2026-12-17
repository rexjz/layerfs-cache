use crate::{
    config::{self, Mount, Phase, Record},
    empty,
    freshness::{file_hash, now},
    identity::{directory, home},
    optional_list,
    sync::{nonce, AutoSync},
    sysmount, App,
};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs, io,
    path::Path,
    process::{Command, Stdio},
    time::Instant,
};

struct Created {
    record: Record,
    fork: u128,
    mount: u128,
    auto: AutoSync,
}
impl Created {
    fn report(&self) -> Value {
        let r = &self.record;
        let mut v = json!({"rel_path":r.rel_path,"workspace":r.workspace,"branch":r.branch,"mount_path":r.mount_path,"fork_ms":self.fork,"mount_ms":self.mount});
        if self.auto.synced {
            v["auto_synced"] = json!(true)
        }
        if self.auto.ms > 0 {
            v["auto_sync_ms"] = json!(self.auto.ms)
        }
        if self.auto.waited {
            v["auto_sync_waited"] = json!(true)
        }
        if !self.auto.skipped.is_empty() {
            v["auto_sync_skipped_reason"] = json!(self.auto.skipped)
        }
        v
    }
}

fn guard(target: &Path) -> Result<Option<&'static str>> {
    let meta = match target.symlink_metadata() {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("stat {}", target.display())),
    };
    if !meta.is_dir() {
        eprintln!("layerfs-cache mount: warning: {} exists and is not a real directory (check worktree.sharedDirectories conflict), skipping",target.display());
        return Ok(Some("not_directory"));
    }
    if !empty(target)? {
        eprintln!(
            "layerfs-cache mount: warning: {} is non-empty, skipping",
            target.display()
        );
        return Ok(Some("non_empty"));
    }
    Ok(None)
}

impl App {
    pub fn mount(&self, root: &Path, wt: &Path, mut mounts: Vec<Mount>) -> Result<()> {
        if mounts.is_empty() {
            return Ok(());
        }
        mounts.sort_by_key(|m| Path::new(&m.path).components().count());
        let wt_lock = self.worktree_lock(wt)?;
        let existing = self.records(wt)?;
        let mut created = Vec::new();
        let mut skipped = Vec::new();
        let start = Instant::now();
        for m in &mut mounts {
            let target = wt.join(&m.path);
            let result = (|| -> Result<()> {
                if let Some(r) = existing.iter().find(|r| r.mount_path == target) {
                    r.validate(wt)?;
                    ensure!(r.project == m.project, "configured project changed");
                    if r.phase == Phase::Mounted {
                        r.require_live(self)?;
                        ensure!(
                            matches!(self.client.doctor(&r.workspace)?.as_str(), "ok" | "healthy"),
                            "unhealthy mount"
                        );
                        skipped.push(format!("{}:already_mounted", m.path));
                        return Ok(());
                    }
                    self.unmount_one(wt, r, false)?;
                    self.forget(wt, r)?;
                }
                ensure!(
                    !sysmount::mounts()?.contains_key(&target),
                    "untracked mount at {}",
                    target.display()
                );
                let skip = guard(&target)?;
                if let Some(reason) = skip {
                    skipped.push(format!("{}:{reason}", m.path));
                } else {
                    created.push(self.mount_one(root, wt, m)?)
                }
                Ok(())
            })();
            if let Err(e) = result {
                for c in created.iter().rev() {
                    self.rollback(root, wt, &c.record)
                }
                if self.cfg.fallback_on_error {
                    eprintln!("layerfs-cache mount: warning (fallback_on_error=true): {e:#}");
                    return Ok(());
                }
                return Err(e);
            }
        }
        drop(wt_lock);
        let warnings = drift(wt, &mounts);
        if self.opts.json {
            let mounted: Vec<_> = created.iter().map(Created::report).collect();
            let mut report = json!({"worktree_path":wt,"total_ms":start.elapsed().as_millis(),"mounted":optional_list(&mounted)});
            if !skipped.is_empty() {
                report["skipped"] = json!(skipped)
            }
            if !warnings.is_empty() {
                report["drift_warnings"] = json!(warnings)
            }
            if created.iter().any(|c| c.auto.synced) {
                report["auto_synced"] = json!(true)
            }
            let reasons: Vec<_> = created
                .iter()
                .filter(|c| !c.auto.skipped.is_empty())
                .map(|c| {
                    if created.len() == 1 {
                        c.auto.skipped.clone()
                    } else {
                        format!("{}:{}", c.record.rel_path, c.auto.skipped)
                    }
                })
                .collect();
            if !reasons.is_empty() {
                report["auto_sync_skipped_reason"] = json!(reasons.join("; "))
            }
            println!("{report}");
        }
        Ok(())
    }

    fn mount_one(&self, root: &Path, wt: &Path, m: &mut Mount) -> Result<Created> {
        let target = wt.join(&m.path);
        let home = home()?;
        let auto = self.refresh(root, m)?;
        let wt_hash = format!("{:x}", Sha256::digest(wt.as_os_str().as_encoded_bytes()));
        let dir_hash = format!("{:x}", Sha256::digest(m.path.as_bytes()));
        let name = format!("wt-{}-{}-{}", &wt_hash[..8], &dir_hash[..4], nonce()?);
        let parent = target.parent().context("missing parent")?;
        config::check_parents(wt, parent)?;
        fs::create_dir_all(parent)?;
        let created_dir = match fs::create_dir(&target) {
            Ok(()) => true,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                ensure!(
                    guard(&target)?.is_none(),
                    "mountpoint changed: {}",
                    target.display()
                );
                false
            }
            Err(e) => return Err(e).with_context(|| format!("mkdir {}", target.display())),
        };
        let mut record = Record {
            phase: Phase::Forking,
            home,
            rel_path: m.path.clone(),
            mount_path: target.clone(),
            project: m.project.clone(),
            branch: name.clone(),
            workspace: format!("host:{name}"),
            mounted_at: now(),
            directory: created_dir.then(|| directory(&target)).transpose()?,
            ..Default::default()
        };
        record.validate(wt)?;
        if let Err(e) = self.save(root, wt, &record) {
            if record.directory.is_some()
                && directory(&target).ok() == record.directory
                && !sysmount::mounts()?.contains_key(&target)
            {
                fs::remove_dir(&target)?;
            }
            return Err(e);
        }
        let result = (|| -> Result<Created> {
            let (branch, fork) = self.client.fork(&m.project, &name).context("branch fork")?;
            record.branch_id = branch.id;
            record.phase = Phase::Mounting;
            self.save(root, wt, &record)?;
            ensure!(
                !sysmount::mounts()?.contains_key(&target)
                    && guard(&target)?.is_none()
                    && record
                        .directory
                        .is_none_or(|id| directory(&target).ok() == Some(id)),
                "mountpoint changed"
            );
            let (ws, mount) = self
                .client
                .mount(m, &name, &target)
                .context("workspace mount")?;
            record.capture(ws)?;
            self.save(root, wt, &record)?;
            record.bind(self)?;
            self.save(root, wt, &record)?;
            Ok(Created {
                record: record.clone(),
                fork,
                mount,
                auto,
            })
        })();
        if result.is_err() {
            self.rollback(root, wt, &record)
        }
        result
    }
    fn save(&self, root: &Path, wt: &Path, r: &Record) -> Result<()> {
        config::with_state(&self.opts.state, |st| {
            let tree = st.worktrees.entry(wt.into()).or_default();
            ensure!(
                tree.repo_root.as_os_str().is_empty() || tree.repo_root == root,
                "worktree repository changed"
            );
            tree.repo_root = root.into();
            if let Some(old) = tree
                .mounts
                .iter_mut()
                .find(|old| old.mount_path == r.mount_path)
            {
                ensure!(old.workspace == r.workspace, "mount record changed");
                *old = r.clone();
            } else {
                tree.mounts.push(r.clone())
            }
            Ok((true, ()))
        })
        .context("update state.json")
    }
    fn rollback(&self, root: &Path, wt: &Path, r: &Record) {
        let mut pending = r.clone();
        pending.phase = Phase::Cleanup;
        if let Err(e) = self.save(root, wt, &pending) {
            eprintln!("failed to record pending rollback: {e:#}");
        }
        if let Err(e) = self
            .unmount_one(wt, r, false)
            .and_then(|_| self.forget(wt, r))
        {
            eprintln!(
                "layerfs-cache rollback {} incomplete (workspace id {}, branch id {}): {e:#}",
                r.workspace, r.workspace_id, r.branch_id
            );
        }
    }
}

fn drift(wt: &Path, mounts: &[Mount]) -> Vec<String> {
    let mut warnings = Vec::new();
    let mut ran = HashSet::new();
    for m in mounts {
        if m.lockfile.is_empty()
            || m.base_lockfile_hash.is_empty()
            || m.on_lockfile_drift == "ignore"
        {
            continue;
        }
        let Ok(hash) = file_hash(&wt.join(&m.lockfile)) else {
            continue;
        };
        if hash == m.base_lockfile_hash {
            continue;
        }
        let msg = format!(
            "lockfile drift on {} ({}): base={} current={hash}",
            m.path, m.lockfile, m.base_lockfile_hash
        );
        if m.on_lockfile_drift == "auto_update" {
            let cmd = &m.update_cmd;
            if !cmd.is_empty() && ran.insert(cmd) {
                eprintln!("layerfs-cache mount: {msg}; running update_cmd: {cmd}");
                let res = Command::new("/bin/bash")
                    .args(["-lc", cmd])
                    .current_dir(wt)
                    .stdin(Stdio::null())
                    .stdout(io::stderr())
                    .status();
                match res {
                    Ok(s) if s.success() => (),
                    Ok(s) => eprintln!("layerfs-cache mount: warning: update_cmd failed: {s}"),
                    Err(e) => eprintln!("layerfs-cache mount: warning: update_cmd failed: {e}"),
                }
            }
        } else {
            eprintln!("layerfs-cache mount: warning: {msg}")
        }
        warnings.push(msg);
    }
    warnings
}
