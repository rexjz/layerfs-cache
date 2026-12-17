use crate::{
    config::{self, store, Phase},
    identity::Host,
    layerfs::Refusal,
    optional_list, pretty,
    unmount::orphan,
    App,
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    thread,
    time::{Duration, Instant},
};

fn issue(
    kind: &str,
    workspace: &str,
    path: &str,
    project: &str,
    branch: &str,
    details: String,
) -> Value {
    let mut v = json!({"kind":kind,"details":details});
    for (key, val) in [
        ("workspace", workspace),
        ("mount_path", path),
        ("project", project),
        ("branch", branch),
    ] {
        if !val.is_empty() {
            v[key] = json!(val)
        }
    }
    v
}

impl App {
    pub fn doctor(&self) -> Result<()> {
        let mut issues = vec![];
        let mut tracked = HashSet::new();
        match Host::read(self) {
            Err(e) => issues.push(issue("inspection_failed", "", "", "", "", format!("{e:#}"))),
            Ok(view) => {
                for wt in self.worktree_paths()? {
                    let _lock = self.worktree_lock(&wt)?;
                    let view = match Host::read(self) {
                        Ok(v) => v,
                        Err(e) => {
                            issues.push(issue(
                                "inspection_failed",
                                "",
                                "",
                                "",
                                "",
                                format!("{e:#}"),
                            ));
                            continue;
                        }
                    };
                    let mut records = self.records(&wt)?;
                    records.sort_by_key(|r| std::cmp::Reverse(r.mount_path.components().count()));
                    for r in records {
                        tracked.insert(r.workspace.clone());
                        let mut status = String::new();
                        let dead = view
                            .sandbox
                            .ended(store(&r.project, &self.cfg.default_store))
                            == Some(true);
                        let inspection = (|| -> Result<Option<(&str, String)>> {
                            r.validate(&wt)?;
                            let mounted = view.present(&r)?;
                            if mounted {
                                ensure!(r.check_branch(self)?, "missing branch");
                                status = self.client.doctor(&r.workspace)?;
                                ensure!(
                                    matches!(status.as_str(), "ok" | "healthy" | "unhealthy")
                                        || (dead && status == "not_checked"),
                                    "unverified doctor status {status}"
                                );
                            }
                            if r.phase != Phase::Mounted {
                                return Ok(Some((
                                    "interrupted_mount",
                                    format!("incomplete phase {:?}", r.phase),
                                )));
                            }
                            if let Some(reason) = orphan(&wt) {
                                return Ok(Some(("orphan_worktree", reason.into())));
                            }
                            if !mounted {
                                r.check_branch(self)?;
                                return Ok(Some((
                                    "stale_state",
                                    "workspace absent from host and mount table".into(),
                                )));
                            }
                            if dead || status == "unhealthy" {
                                return Ok(Some((
                                    "stale_mount",
                                    format!("daemon_ended={dead} workspace_doctor={status}"),
                                )));
                            }
                            ensure!(
                                matches!(status.as_str(), "ok" | "healthy"),
                                "workspace health unknown"
                            );
                            r.mount_path.metadata()?;
                            Ok(None)
                        })();
                        let (kind, details, fixable) = match inspection {
                            Ok(None) => continue,
                            Ok(Some((kind, d))) => (kind, d, true),
                            Err(e) => ("inspection_failed", format!("{e:#}"), false),
                        };
                        let mut problem = issue(
                            kind,
                            &r.workspace,
                            &r.mount_path.to_string_lossy(),
                            &r.project,
                            &r.branch,
                            details,
                        );
                        problem["worktree"] = json!(wt);
                        if !status.is_empty() {
                            problem["workspace_doctor_status"] = json!(status)
                        }
                        if dead {
                            problem["daemon_ended"] = json!(true)
                        }
                        if self.opts.fix && fixable {
                            match self
                                .unmount_one(&wt, &r, false)
                                .and_then(|_| self.forget(&wt, &r))
                            {
                                Ok(()) => problem["fixed"] = json!(true),
                                Err(e) => problem["fix_error"] = json!(format!("{e:#}")),
                            }
                        }
                        issues.push(problem);
                    }
                }
                for w in view.rows.iter().filter(|w| !tracked.contains(&w.workspace)) {
                    issues.push(issue(
                        "untracked_host_workspace",
                        &w.workspace,
                        &w.path,
                        &w.project,
                        &w.branch,
                        "absent from state.json".into(),
                    ));
                }
            }
        }
        config::with_state(&self.opts.state, |st| {
            for p in st.syncs.values() {
                let r = &p.record;
                issues.push(issue(
                    "pending_sync",
                    &r.workspace,
                    &r.mount_path.to_string_lossy(),
                    &r.project,
                    &r.branch,
                    format!("phase {:?}, retry sync for {}", r.phase, p.update.path),
                ));
            }
            Ok((false, ()))
        })?;
        if self.opts.json {
            pretty(
                json!({"ok":issues.iter().all(|v|v["fixed"]==true),"issues":optional_list(&issues)}),
            );
        } else if issues.is_empty() {
            println!("doctor: ok (no issues found)")
        } else {
            for v in issues {
                let field = |key: &str| v[key].as_str().unwrap_or_default();
                let status = if v["fixed"] == true {
                    "FIXED".into()
                } else if let Some(e) = v["fix_error"].as_str() {
                    format!("FIX_FAILED: {e}")
                } else {
                    "OPEN".into()
                };
                println!(
                    "[{status}] {} ws={} path={} — {}",
                    field("kind"),
                    field("workspace"),
                    field("mount_path"),
                    field("details")
                )
            }
        }
        Ok(())
    }

    pub fn gc(&self) -> Result<()> {
        let count = self.cleanup(None).context("orphan cleanup failed")?.len();
        let mut report = json!({"cleaned_orphans":count});
        let mut text = format!("gc: cleaned {count} orphaned mount(s)");
        if self.opts.compact {
            let name = if self.opts.store.is_empty() {
                store("", &self.cfg.default_store)
            } else {
                &self.opts.store
            };
            let compact = self.compact(name)?;
            let outcome = compact.outcome;
            let freed = compact.freed_bytes;
            let dead = compact.dead_bytes;
            report["store"] = json!(name);
            if !outcome.is_empty() {
                report["compact_outcome"] = json!(outcome)
            }
            if freed != 0 {
                report["freed_bytes"] = json!(freed)
            }
            if dead != 0 {
                report["dead_bytes"] = json!(dead)
            }
            text.push_str(&format!("\ngc: store compact {name} -> outcome={outcome} freed_bytes={freed} dead_bytes={dead}"));
            if outcome == "unchanged" && dead == 0 {
                let note="dead_bytes=0 (no compaction needed; retired branch names remain reserved until real dead commits trigger compaction)";
                report["note"] = json!(note);
                text.push_str(&format!("\ngc: note: {note}"));
            }
        }
        if self.opts.json {
            pretty(report)
        } else {
            println!("{text}")
        }
        Ok(())
    }

    fn compact(&self, name: &str) -> Result<crate::layerfs::Compact> {
        let start = Instant::now();
        let timeout = self.opts.timeout;
        loop {
            let host = Host::read(self).context("cannot verify store before compaction")?;
            let active: Vec<_> = host
                .rows
                .iter()
                .filter(|w| store(&w.project, name) == name)
                .map(|w| w.workspace.as_str())
                .collect();
            ensure!(active.is_empty(),"store {name:?} still has {} active host workspace(s): [{}]; unmount them before --compact",active.len(),active.join(" "));
            if host.sandbox.ended(name) == Some(false) {
                if start.elapsed() >= timeout {
                    bail!("timed out waiting for host daemon of store {name:?} to exit idle grace period")
                }
                eprintln!("gc: store {name:?} host daemon still in idle grace window; waiting...");
            } else {
                match self.client.compact(name) {
                    Ok(r) => return Ok(r),
                    Err(e) => {
                        if let Some(r) = e
                            .downcast_ref::<Refusal>()
                            .filter(|r| r.retryable() && start.elapsed() < timeout)
                        {
                            eprintln!("gc: store {name:?} returned {} during daemon idle grace window; retrying...",r.code)
                        } else {
                            return Err(e).with_context(|| format!("store compact {name}"));
                        }
                    }
                }
            }
            thread::sleep(Duration::from_secs(2).min(timeout.saturating_sub(start.elapsed())))
        }
    }
}
