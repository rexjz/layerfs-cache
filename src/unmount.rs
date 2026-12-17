use crate::{
    config::{self, Record},
    identity::Host,
    layerfs::Refusal,
    optional_list, App,
};
use anyhow::{ensure, Context, Result};
use std::{cmp::Reverse, io, path::Path};

pub fn orphan(wt: &Path) -> Option<&'static str> {
    if wt
        .metadata()
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
    {
        Some("worktree directory missing")
    } else if wt
        .join(".git")
        .symlink_metadata()
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
    {
        Some("worktree .git marker missing (partial/external removal)")
    } else {
        None
    }
}

impl App {
    pub fn unmount(&self, wt: &Path) -> Result<()> {
        let unmounted = self.cleanup(Some(wt))?;
        if self.opts.json {
            println!(
                "{}",
                serde_json::json!({"worktree_path":wt,"unmounted":optional_list(&unmounted)})
            )
        }
        Ok(())
    }

    // Successful removals must be persisted even if a sibling mount was busy.
    pub fn cleanup(&self, target: Option<&Path>) -> Result<Vec<String>> {
        let mut unmounted = Vec::new();
        let mut error = None;
        let paths = match target {
            Some(t) => vec![t.to_owned()],
            None => self.worktree_paths()?,
        };
        for path in paths {
            let _guard = self.worktree_lock(&path)?;
            if target.is_none() && orphan(&path).is_none() {
                continue;
            }
            let mut records = self.records(&path)?;
            records.sort_by_key(|r| Reverse(Path::new(&r.rel_path).components().count()));
            for r in records {
                match self.unmount_one(&path, &r, target.is_some()) {
                    Ok(()) => {
                        self.forget(&path, &r)?;
                        unmounted.push(r.rel_path);
                    }
                    Err(e) => {
                        error.get_or_insert(e);
                    }
                }
            }
        }
        if let Some(e) = error {
            return Err(e);
        }
        Ok(unmounted)
    }

    pub fn worktree_paths(&self) -> Result<Vec<std::path::PathBuf>> {
        config::with_state(&self.opts.state, |st| {
            Ok((false, st.worktrees.keys().cloned().collect()))
        })
    }
    pub fn worktree_lock(&self, wt: &Path) -> Result<std::fs::File> {
        config::lock(&config::keyed_lock(
            &self.opts.state,
            "worktree",
            wt.as_os_str().as_encoded_bytes(),
        ))
    }
    pub fn records(&self, wt: &Path) -> Result<Vec<Record>> {
        config::with_state(&self.opts.state, |st| {
            Ok((
                false,
                st.worktrees
                    .get(wt)
                    .map(|t| t.mounts.clone())
                    .unwrap_or_default(),
            ))
        })
    }
    pub fn forget(&self, wt: &Path, r: &Record) -> Result<()> {
        config::with_state(&self.opts.state, |st| {
            if let Some(tree) = st.worktrees.get_mut(wt) {
                tree.mounts
                    .retain(|old| old.workspace != r.workspace || old.mount_path != r.mount_path);
                if tree.mounts.is_empty() {
                    st.worktrees.remove(wt);
                }
            }
            Ok((true, ()))
        })
    }
    pub fn unmount_one(&self, wt: &Path, r: &Record, explicit: bool) -> Result<()> {
        r.validate(wt)?;
        if !Host::read(self)?.present(r)? {
            return r.cleanup_detached(self);
        }
        ensure!(r.check_branch(self)?, "missing branch");
        let result = self.discard(r);
        let result = match result {
            Err(e) if explicit && kernel_busy(&e) => {
                #[cfg(target_os = "macos")]
                {
                    r.require_live(self)?;
                    self.client.unmount(r, true, true).map(|_| ())
                }
                #[cfg(target_os = "linux")]
                {
                    self.recover(wt, r, e)
                }
            }
            other => other,
        };
        result.with_context(|| format!("unmount {}", r.workspace))?;
        r.cleanup_detached(self)
    }
    fn discard(&self, r: &Record) -> Result<()> {
        r.require_live(self)?;
        self.client.unmount(r, true, false).map(|_| ())
    }
    #[cfg(target_os = "linux")]
    fn check_stop(&self, r: &Record) -> Result<()> {
        r.require_live(self)?;
        ensure!(
            !crate::sysmount::mounts()?
                .keys()
                .any(|p| p != &r.mount_path && p.starts_with(&r.mount_path)),
            "nested mount prevents safe holder recovery"
        );
        Ok(())
    }
    #[cfg(target_os = "linux")]
    fn recover(&self, wt: &Path, r: &Record, mut error: anyhow::Error) -> Result<()> {
        use crate::sysmount::holders::find;
        let mp = &r.mount_path;
        let first = find(mp);
        if self.cfg.stop_holders_on_unmount && first.len() > 0 {
            self.check_stop(r)?;
            eprintln!("layerfs-cache unmount: {} is Busy (unmount:kernel); sending SIGTERM to {} holder(s){}",mp.display(),first.len(),first.diagnostics());
            first.stop(mp);
            let Err(e) = self.discard(r) else {
                return Ok(());
            };
            error = e;
            if kernel_busy(&error) {
                let mut next = find(mp);
                if next.has_new(&first) {
                    next.add_supervisors(&first, wt);
                    eprintln!("layerfs-cache unmount: detected respawning holder(s) on {}; sending SIGTERM to worktree supervisor(s){}",mp.display(),next.diagnostics());
                    self.check_stop(r)?;
                    next.stop(mp);
                    let Err(e) = self.discard(r) else {
                        return Ok(());
                    };
                    error = e;
                }
            }
        }
        anyhow::bail!(
            "mount {} ({}) still busy after unmount attempt: {error:#}{}",
            mp.display(),
            r.workspace,
            find(mp).diagnostics()
        )
    }
}

fn kernel_busy(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Refusal>().is_some_and(Refusal::busy)
}
