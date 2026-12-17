//! Linux FUSE busy recovery. Only SIGTERM same-UID processes, never the
//! invoking process or its ancestors. Recheck start times against PID reuse.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

type Pid = i32;
struct Process {
    pid: Pid,
    parent: Pid,
    group: Pid,
    start: u64,
}
struct Holder {
    process: Process,
    reasons: BTreeSet<String>,
}
pub struct Holders(BTreeMap<Pid, Holder>);

fn process(pid: Pid) -> Option<Process> {
    let bytes = fs::read(format!("/proc/{pid}/stat")).ok()?;
    let stat = String::from_utf8_lossy(&bytes);
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    if fields.next()? == "Z" {
        return None;
    }
    Some(Process {
        pid,
        parent: fields.next()?.parse().ok()?,
        group: fields.next()?.parse().ok()?,
        start: fields.nth(16)?.parse().ok()?, // field 22 after reading field 5
    })
}

fn ancestors() -> (BTreeSet<Pid>, BTreeSet<Pid>) {
    let mut pids = BTreeSet::new();
    let mut groups = BTreeSet::new();
    let mut pid = std::process::id() as Pid;
    while pid > 1 && pids.insert(pid) {
        let Some(p) = process(pid) else { break };
        groups.insert(p.group);
        pid = p.parent;
    }
    (pids, groups)
}

fn eligible(pid: Pid, exclude: &BTreeSet<Pid>) -> bool {
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    pid > 1
        && !exclude.contains(&pid)
        && fs::metadata(format!("/proc/{pid}")).is_ok_and(|m| m.uid() == uid)
        && fs::read_link("/proc/self/ns/mnt").is_ok_and(|ours| {
            fs::read_link(format!("/proc/{pid}/ns/mnt")).is_ok_and(|other| other == ours)
        })
}

fn matches(path: &str, target: &Path) -> bool {
    Path::new(path.strip_suffix(" (deleted)").unwrap_or(path)).starts_with(target)
}

fn reasons(dir: &Path, target: &Path) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    let mut link = |kind: &str, p: PathBuf| {
        if let Ok(path) = fs::read_link(p) {
            let name = path.to_string_lossy();
            if matches(&name, target) {
                set.insert(format!("{kind}:{name}"));
            }
        }
    };
    link("cwd", dir.join("cwd"));
    link("exe", dir.join("exe"));
    if let Ok(entries) = fs::read_dir(dir.join("fd")) {
        for entry in entries.flatten() {
            link("fd", entry.path());
        }
    }
    if let Ok(maps) = fs::read(dir.join("maps")) {
        for line in String::from_utf8_lossy(&maps).lines() {
            if let Some(i) = line.find('/') {
                let file = &line[i..];
                if matches(file, target) {
                    set.insert(format!("mmap:{file}"));
                }
            }
        }
    }
    set
}

fn processes(exclude: &BTreeSet<Pid>) -> impl Iterator<Item = Process> + '_ {
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(move |e| {
            let pid = e.file_name().to_str()?.parse().ok()?;
            if !eligible(pid, exclude) {
                return None;
            }
            process(pid)
        })
}

pub fn find(target: &Path) -> Holders {
    let (exclude, _) = ancestors();
    let mut holders = BTreeMap::new();
    for p in processes(&exclude) {
        let dir = PathBuf::from(format!("/proc/{}", p.pid));
        let reasons = reasons(&dir, target);
        if !reasons.is_empty() {
            holders.insert(
                p.pid,
                Holder {
                    process: p,
                    reasons,
                },
            );
        }
    }
    Holders(holders)
}

impl Holders {
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn diagnostics(&self) -> String {
        let mut out = String::new();
        for (pid, h) in &self.0 {
            let cmd = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            let cmd = String::from_utf8_lossy(&cmd)
                .trim_end_matches('\0')
                .replace('\0', " ");
            let reasons = h.reasons.iter().cloned().collect::<Vec<_>>().join(" ");
            out.push_str(&format!(
                "\n  holder pid={pid} cmd={cmd:?} reasons=[{reasons}]"
            ));
        }
        out
    }

    pub fn has_new(&self, prev: &Self) -> bool {
        self.0.keys().any(|pid| !prev.0.contains_key(pid))
    }

    pub fn add_supervisors(&mut self, prev: &Self, wt: &Path) {
        let (exclude, groups) = ancestors();
        let mut parents = BTreeMap::new();
        for (pid, h) in &self.0 {
            // Only the direct parent observed supervising both generations.
            // Process group membership alone cannot identify a holder.
            let parent = h.process.parent;
            if prev.0.contains_key(pid)
                || !eligible(parent, &exclude)
                || !prev.0.values().any(|old| old.process.parent == parent)
            {
                continue;
            }
            let Some(p) = process(parent) else { continue };
            let Ok(cwd) = fs::read_link(format!("/proc/{parent}/cwd")) else {
                continue;
            };
            if cwd.starts_with(wt)
                && p.group > 1
                && !groups.contains(&p.group)
                && p.group == h.process.group
            {
                parents.insert(
                    p.pid,
                    Holder {
                        process: p,
                        reasons: BTreeSet::from([format!(
                            "respawning-supervisor:{}",
                            cwd.display()
                        )]),
                    },
                );
            }
        }
        self.0.extend(parents);
    }

    pub fn stop(&self, target: &Path) {
        let (exclude, _) = ancestors();
        let alive = |h: &Holder| process(h.process.pid).is_some_and(|p| p.start == h.process.start);
        let mut targets: Vec<_> = self.0.values().collect();
        targets.sort_by_key(|h| {
            !h.reasons
                .iter()
                .any(|s| s.starts_with("respawning-supervisor:"))
        });
        for h in targets {
            let pid = h.process.pid;
            let supervisor = h
                .reasons
                .iter()
                .any(|s| s.starts_with("respawning-supervisor:"));
            if eligible(pid, &exclude)
                && alive(h)
                && (supervisor || !reasons(Path::new(&format!("/proc/{pid}")), target).is_empty())
            {
                // SAFETY: positive PID > 1, checked above, no borrowed pointers.
                unsafe {
                    libc::kill(pid, libc::SIGTERM);
                }
            }
        }
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(2) && self.0.values().any(alive) {
            thread::sleep(Duration::from_millis(50))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_boundaries_and_ancestors() {
        let p = Path::new("/tmp/nm");
        assert!(matches("/tmp/nm", p));
        assert!(matches("/tmp/nm/addon (deleted)", p));
        assert!(!matches("/tmp/nm-other", p));
        let (exclude, _) = ancestors();
        assert!(!eligible(1, &exclude));
        assert!(!eligible(std::process::id() as Pid, &exclude));
        assert!(exclude.contains(&process(std::process::id() as Pid).unwrap().parent));
    }
}
