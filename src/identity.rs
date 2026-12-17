use crate::{
    config::{self, Phase, Record},
    layerfs::{Mounted, Sandbox, Workspace},
    sysmount, App,
};
use anyhow::{ensure, Context, Result};
use std::{
    collections::{HashMap, HashSet},
    env, fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

pub fn home() -> Result<PathBuf> {
    let root = env::var_os("LAYERFS_ROOT")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or(PathBuf::from(env::var_os("HOME").unwrap_or_default()).join(".layerfs"));
    ensure!(root.is_absolute(), "LayerFS root must be absolute");
    let home = match root.join("layerfs.json").symlink_metadata() {
        Ok(_) => root,
        Err(e) if e.kind() == io::ErrorKind::NotFound => root.join("home"),
        Err(e) => return Err(e.into()),
    };
    home.canonicalize().context("resolve LayerFS home")
}

pub fn directory(path: &Path) -> Result<(u64, u64)> {
    let m = path.symlink_metadata()?;
    ensure!(m.is_dir(), "invalid mount directory {}", path.display());
    Ok((m.dev(), m.ino()))
}

// A shorter value could be interpreted as a workspace name by LayerFS.
fn valid_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub struct Host {
    pub sandbox: Sandbox,
    pub rows: Vec<Workspace>,
    mounts: sysmount::Mounts,
}
impl Host {
    pub fn read(app: &App) -> Result<Self> {
        // The calls do not share a snapshot. Retry only membership races,
        // never failed queries, malformed pages or conflicting IDs.
        let mut retries = 3;
        loop {
            let mut rows = app.client.list()?;
            let sandbox = app.client.sandbox()?;
            if Self::reconcile(&mut rows, &sandbox)? {
                return Ok(Self {
                    rows,
                    sandbox,
                    mounts: sysmount::mounts()?,
                });
            }
            ensure!(
                retries > 0,
                "incomplete host inventory: workspace list and sandbox disagree"
            );
            retries -= 1;
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
    }

    // Normalize older list responses once. A stopped daemon can have durable
    // list rows but no live sandbox entries, so only the list can prove the ID.
    fn reconcile(rows: &mut [Workspace], sandbox: &Sandbox) -> Result<bool> {
        let mut by_name = HashMap::new();
        for i in &sandbox.workspaces {
            ensure!(
                by_name.insert(&i.workspace, i).is_none(),
                "duplicate sandbox workspace"
            );
        }
        let mut complete = true;
        let mut ids = HashSet::new();
        for w in rows {
            if let Some(i) = by_name.remove(&w.workspace) {
                ensure!(
                    i.path == Path::new(&w.path)
                        && i.branch == w.branch
                        && i.project.as_ref().is_none_or(|p| p == &w.project)
                        && w.id.as_ref().is_none_or(|id| id == &i.id)
                        && i.mounted_at
                            .as_ref()
                            .is_none_or(|t| w.mounted_at.as_ref() == Some(t)),
                    "inconsistent workspace identity for {}",
                    w.workspace
                );
                w.id.get_or_insert_with(|| i.id.clone());
            } else if sandbox.ended(config::store(&w.project, "")) != Some(true) {
                complete = false;
                continue;
            }
            let id = w.id.as_deref().with_context(|| {
                format!(
                    "daemon ended and workspace list lacks instance id for {}; cannot verify ownership",
                    w.workspace
                )
            })?;
            ensure!(
                valid_id(id) && ids.insert(id),
                "invalid or duplicate workspace id for {}",
                w.workspace
            );
        }
        Ok(complete && by_name.is_empty())
    }

    // Both the absence and presence cases require a complete, consistent inventory.
    pub fn present(&self, r: &Record) -> Result<bool> {
        r.check_home()?;
        let os = self.mounts.get(&r.mount_path);
        if r.phase == Phase::Mounted {
            ensure!(
                valid_id(&r.workspace_id) && !r.branch_id.is_empty() && r.source.is_some(),
                "incomplete mount identity for {}",
                r.workspace
            );
        }
        let row = self.rows.iter().find(|w| w.workspace == r.workspace);
        ensure!(
            !self.rows.iter().any(|w| w.workspace != r.workspace
                && (Path::new(&w.path) == r.mount_path
                    || (w.project == r.project && w.branch == r.branch))),
            "another workspace uses recorded path or branch"
        );
        let Some(w) = row else {
            ensure!(
                os.is_none(),
                "unidentified OS mount at {}",
                r.mount_path.display()
            );
            return Ok(false);
        };
        ensure!(
            w.id.as_ref() == Some(&r.workspace_id)
                && w.project == r.project
                && w.branch == r.branch
                && Path::new(&w.path) == r.mount_path
                && r.caller
                    .as_ref()
                    .is_none_or(|c| Some(c) == w.caller.as_ref())
                && r.listed_at
                    .as_ref()
                    .is_none_or(|t| Some(t) == w.mounted_at.as_ref()),
            "workspace identity mismatch for {}",
            r.workspace
        );
        let source = os.context("missing OS mount")?;
        ensure!(
            Some(source) == r.source.as_ref()
                && ((cfg!(target_os = "linux")
                    && source.kind == "fuse"
                    && source.source == "layerfs")
                    || (cfg!(target_os = "macos")
                        && source.kind == "nfs"
                        && source.source.starts_with("127.0.0.1:"))),
            "OS mount identity mismatch"
        );
        Ok(true)
    }
}

impl Record {
    // Names are for display and doctor. Never retry a failed mutation by name:
    // another mount may already have reused it after our inventory check.
    pub fn instance_handle(&self) -> Result<String> {
        ensure!(
            valid_id(&self.workspace_id),
            "invalid workspace id for {}",
            self.workspace
        );
        Ok(format!("host:{}", self.workspace_id))
    }

    pub fn check_home(&self) -> Result<()> {
        ensure!(
            self.home == home()?,
            "unverified or changed LayerFS home for {}",
            self.workspace
        );
        Ok(())
    }
    pub fn capture(&mut self, ws: Mounted) -> Result<()> {
        ensure!(
            ws.workspace == self.workspace
                && ws.branch == self.branch
                && ws.path == self.mount_path
                && valid_id(&ws.id)
                && ws.project.as_ref().is_none_or(|p| p == &self.project),
            "unexpected mount response"
        );
        self.workspace_id = ws.id;
        self.source = sysmount::mounts()?.get(&self.mount_path).cloned();
        Ok(())
    }
    pub fn bind(&mut self, app: &App) -> Result<()> {
        let host = Host::read(app)?;
        let w = host
            .rows
            .iter()
            .find(|w| w.workspace == self.workspace)
            .context("mount missing from workspace list")?;
        self.caller.clone_from(&w.caller);
        self.listed_at.clone_from(&w.mounted_at);

        ensure!(host.present(self)?, "new workspace absent");
        ensure!(self.check_branch(app)?, "mounted branch missing");
        self.phase = Phase::Mounted;
        Ok(())
    }
    pub fn check_branch(&self, app: &App) -> Result<bool> {
        self.check_home()?;
        let Some(b) = app.client.branch(&self.project, &self.branch)? else {
            return Ok(false);
        };
        ensure!(
            !self.branch_id.is_empty() && b.id == self.branch_id,
            "unverified branch instance {}",
            self.branch
        );
        Ok(true)
    }
    pub fn require_live(&self, app: &App) -> Result<()> {
        ensure!(
            self.check_branch(app)? && Host::read(app)?.present(self)?,
            "workspace {} no longer mounted",
            self.workspace
        );
        Ok(())
    }
    pub fn cleanup_detached(&self, app: &App) -> Result<()> {
        ensure!(!Host::read(app)?.present(self)?, "workspace still mounted");
        if let Some(original) = self.directory {
            match directory(&self.mount_path) {
                Ok(id) => ensure!(id == original, "mount directory replaced"),
                Err(e) if config::missing(&e) => (),
                Err(e) => return Err(e),
            }
        }
        if self.check_branch(app)? {
            app.client
                .remove(&self.project, &self.branch)
                .context("branch remove")?;
        }
        if let Some(original) = self.directory {
            match directory(&self.mount_path) {
                Ok(id) => {
                    ensure!(
                        id == original && !sysmount::mounts()?.contains_key(&self.mount_path),
                        "mount directory changed"
                    );
                    fs::remove_dir(&self.mount_path)?;
                }
                Err(e) if config::missing(&e) => (),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}
