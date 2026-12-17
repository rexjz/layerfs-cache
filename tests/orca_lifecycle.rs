//! Opt-in tests using Git worktrees, an isolated LayerFS host and real FUSE mounts.
#![cfg(target_os = "linux")]
use serde_json::Value;
use std::{
    env, fs,
    os::unix::{
        fs::{symlink, PermissionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::Duration,
};

struct Fixture {
    dir: PathBuf,
    repo: PathBuf,
    layerfs: PathBuf,
}

fn success(cmd: &mut Command) -> Output {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{cmd:?}\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn json(cmd: &mut Command) -> Value {
    let out = success(cmd);
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"))
}

impl Fixture {
    fn command(&self, bin: &str) -> Command {
        let mut cmd = Command::new(bin);
        let path = env::join_paths(
            std::iter::once(self.dir.clone())
                .chain(env::split_paths(&env::var_os("PATH").unwrap())),
        )
        .unwrap();
        cmd.env_clear()
            .current_dir(&self.repo)
            .env("PATH", path)
            .env("HOME", &self.dir)
            .env("TMPDIR", &self.dir)
            .env("LAYERFS_BIN", &self.layerfs)
            .env("LAYERFS_ROOT", self.dir.join("isolated"))
            .env("LAYERFS_CACHE_CONFIG", self.dir.join("config.toml"))
            .env("LAYERFS_CACHE_STATE", self.dir.join("state.json"))
            .env("LAYERFS_CALLER", "cache-test")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        cmd
    }
    fn cli(&self) -> Command {
        let mut cmd = self.command("layerfs-cache");
        cmd.arg("--json");
        cmd
    }
    fn git(&self, dir: &Path, args: &[&str]) -> Output {
        success(self.command("git").current_dir(dir).args(args))
    }
    fn new() -> Self {
        let layerfs = fs::canonicalize(env::var("LAYERFS_BIN").expect("set LAYERFS_BIN")).unwrap();
        // Avoid recursive cleanup through a mount, even if an assertion fails.
        let dir = tempfile::Builder::new()
            .prefix("cache-e2e-")
            .tempdir_in("/tmp")
            .unwrap()
            .keep();
        let repo = dir.join("repo");
        let f = Self { dir, repo, layerfs };
        symlink(
            env!("CARGO_BIN_EXE_layerfs-cache"),
            f.dir.join("layerfs-cache"),
        )
        .unwrap();
        fs::create_dir_all(f.repo.join("target/debug")).unwrap();
        fs::write(f.repo.join("target/debug/tool"), "original").unwrap();
        fs::write(f.repo.join("Cargo.lock"), "v1").unwrap();
        fs::write(f.repo.join(".gitignore"), "target/\n.env.local\n").unwrap();
        fs::write(f.repo.join(".env.local"), "local").unwrap();
        fs::write(f.repo.join("source"), "native").unwrap();
        f.git(&f.repo, &["init", "-q", "-b", "main"]);
        f.git(&f.repo, &["add", "."]);
        f.git(
            &f.repo,
            &[
                "-c",
                "user.email=test@example.org",
                "-c",
                "user.name=Test",
                "commit",
                "-qm",
                "initial",
            ],
        );
        fs::write(
            f.dir.join("config.toml"),
            format!(
                r#"
fallback_on_error=false
[[repos."{}".mounts]]
path="target"
project="deps/fixture"
lockfile="Cargo.lock"
writeback=true
sync_compare="checksum"
"#,
                f.repo.display()
            ),
        )
        .unwrap();
        f
    }
    fn init(&self) {
        let item = &json(self.cli().arg("init"))["items"][0];
        assert!(item["base_dir_fingerprint"]
            .as_str()
            .unwrap()
            .starts_with("fp1:"));
        assert!(item["base_lockfile_hash"]
            .as_str()
            .unwrap()
            .starts_with("sha256:"));
    }
    fn prepare(&self, name: &str) -> PathBuf {
        let prep = format!(".orca-preparing/{name}");
        let wt = self.dir.join(name);
        let path = wt.to_str().unwrap();
        let staging = self.dir.join(prep);
        let from = staging.to_str().unwrap();
        self.git(
            &self.repo,
            &[
                "worktree",
                "add",
                "--detach",
                "--no-checkout",
                "--lock",
                "--reason",
                "orca-preparing",
                from,
                "HEAD",
            ],
        );
        self.git(&staging, &["reset", "--hard", "HEAD"]);
        self.git(&self.repo, &["worktree", "move", "-f", "-f", from, path]);
        self.git(
            &wt,
            &["checkout", "--no-track", "-b", name, "HEAD^{commit}"],
        );
        self.git(&self.repo, &["worktree", "unlock", path]);
        fs::copy(self.repo.join(".env.local"), wt.join(".env.local")).unwrap();
        wt
    }
    fn hook(&self, wt: &Path, action: &str) -> Command {
        let mut cmd = self.command("/bin/bash");
        cmd.current_dir(wt)
            .process_group(0)
            .env("ORCA_ROOT_PATH", &self.repo)
            .env("ORCA_WORKTREE_PATH", wt)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GCM_INTERACTIVE", "never")
            .args([
                "-c",
                &format!(r#"layerfs-cache {action} "$ORCA_WORKTREE_PATH""#),
            ]);
        cmd
    }
    fn proxy(&self, script: &str) -> PathBuf {
        let proxy = self.dir.join("proxy");
        fs::write(&proxy,format!("#!/bin/sh\nset -eu\nreal='{}'\necho \"$*\" >> \"$HOME/calls\"\n{script}\nexec \"$real\" \"$@\"\n",self.layerfs.display())).unwrap();
        fs::set_permissions(&proxy, fs::Permissions::from_mode(0o755)).unwrap();
        proxy
    }
    fn mounts(&self) -> Vec<PathBuf> {
        fs::read_to_string("/proc/self/mountinfo")
            .unwrap()
            .lines()
            .filter_map(|l| l.split_whitespace().nth(4))
            .map(PathBuf::from)
            .filter(|p| p.starts_with(&self.dir))
            .collect()
    }
    // Host workers have no root in argv. Require the fixture's store PID
    // record, executable and log descriptor to agree before signaling.
    fn workers(&self) -> Vec<i32> {
        let home = self.dir.join("isolated/home");
        fs::read_dir(home.join("store/deps/open"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let pid = entry.file_name().to_str()?.parse::<i32>().ok()?;
                let proc = PathBuf::from(format!("/proc/{pid}"));
                (pid > 1
                    && proc.join("exe").read_link().ok()? == self.layerfs
                    && proc.join("fd/1").read_link().ok()? == home.join("log/worker.log"))
                .then_some(pid)
            })
            .collect()
    }

    fn daemons(&self) -> Vec<i32> {
        // Only the daemon with --config under this fixture's unique root.
        fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter_map(|e| {
                let pid = e.file_name().to_str()?.parse::<i32>().ok()?;
                let comm = fs::read_to_string(e.path().join("comm")).ok()?;
                if pid <= 1 || comm.trim() != "layerfs-daemon" {
                    return None;
                }
                let bytes = fs::read(e.path().join("cmdline")).ok()?;
                let args = std::str::from_utf8(&bytes)
                    .ok()?
                    .split('\0')
                    .collect::<Vec<_>>();
                if !Path::new(args.first()?).ends_with("layerfs-daemon") {
                    return None;
                }
                args.windows(2)
                    .any(|a| {
                        a[0] == "--config" && Path::new(a[1]).starts_with(self.dir.join("isolated"))
                    })
                    .then_some(pid)
            })
            .collect()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        if let Ok(out) = self
            .command(self.layerfs.to_str().unwrap())
            .args([
                "workspace",
                "list",
                "--sandbox",
                "host",
                "--json",
                "--detail",
            ])
            .output()
        {
            if let Ok(data) = serde_json::from_slice::<Value>(&out.stdout) {
                for item in data["items"].as_array().into_iter().flatten() {
                    if let Some(ws) = item["workspace"].as_str() {
                        let _ = self
                            .command(self.layerfs.to_str().unwrap())
                            .args([
                                "workspace",
                                "unmount",
                                ws,
                                "--discard",
                                "--json",
                                "--detail",
                            ])
                            .output();
                    }
                }
            }
        }
        for pid in self.daemons() {
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
        for _ in 0..20 {
            if self.daemons().is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        for pid in self.workers() {
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
        for _ in 0..20 {
            if self.workers().is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        if self.mounts().is_empty() && self.daemons().is_empty() && self.workers().is_empty() {
            let _ = fs::remove_dir_all(&self.dir);
        } else {
            eprintln!("Retained isolated fixture at {}", self.dir.display());
        }
    }
}

#[test]
#[ignore = "requires LayerFS and FUSE"]
fn prepared_worktrees_cow_dirty_abort_and_removal() {
    let f = Fixture::new();
    f.init();
    let a = f.prepare("first");
    let b = f.prepare("second");
    for wt in [&a, &b] {
        success(&mut f.hook(wt, "mount"));
    }
    assert!(f.mounts().contains(&a.join("target")));
    assert!(!f.mounts().contains(&a));
    assert_eq!(fs::read_to_string(a.join(".env.local")).unwrap(), "local");
    assert_eq!(
        json(f.cli().arg("mount").arg(&a))["skipped"][0],
        "target:already_mounted"
    );
    fs::write(a.join("target/debug/tool"), "isolated").unwrap();
    assert_eq!(
        fs::read_to_string(b.join("target/debug/tool")).unwrap(),
        "original"
    );
    assert_eq!(json(f.cli().arg("doctor"))["ok"], true);
    assert!(!f
        .cli()
        .args(["gc", "--compact", "--timeout=0s"])
        .output()
        .unwrap()
        .status
        .success());
    success(&mut f.hook(&b, "unmount"));
    assert!(f
        .git(&b, &["status", "--porcelain", "--untracked-files=all"])
        .stdout
        .is_empty());
    f.git(&f.repo, &["worktree", "remove", b.to_str().unwrap()]);
    fs::write(a.join("source"), "changed").unwrap();
    fs::write(a.join("notes"), "wip").unwrap();
    success(&mut f.hook(&a, "unmount"));
    assert!(!f.git(&a, &["status", "--porcelain"]).stdout.is_empty());
    success(&mut f.hook(&a, "mount"));
    for (name, text) in [
        ("source", "changed"),
        ("notes", "wip"),
        ("target/debug/tool", "original"),
    ] {
        assert_eq!(fs::read_to_string(a.join(name)).unwrap(), text);
    }
    success(&mut f.hook(&a, "unmount"));
    f.git(
        &f.repo,
        &["worktree", "remove", "--force", a.to_str().unwrap()],
    );
    assert!(f.mounts().is_empty());
}

#[test]
#[ignore = "requires LayerFS and FUSE"]
fn sync_while_mounted_noop_and_drift() {
    let f = Fixture::new();
    f.init();
    let old = f.prepare("old");
    success(&mut f.hook(&old, "mount"));
    fs::write(f.repo.join("target/debug/tool"), "modified").unwrap();
    fs::write(f.repo.join("Cargo.lock"), "v2").unwrap();
    let proxy = f.proxy(
        r#"if [ "$1 $2" = "workspace mount" ]; then
 "$real" "$@" > "$HOME/sync-mount"
 cat "$HOME/sync-mount"
 exit
 fi"#,
    );
    assert_eq!(
        json(
            f.cli()
                .env("LAYERFS_BIN", proxy)
                .args(["sync", "--dir", "target"])
        )["items"][0]["publish_outcome"],
        "published"
    );
    let mounted: Value =
        serde_json::from_slice(&fs::read(f.dir.join("sync-mount")).unwrap()).unwrap();
    let id = mounted["id"].as_str().unwrap();
    let log = fs::read_to_string(f.dir.join("calls")).unwrap();
    for op in ["commit", "unmount"] {
        assert!(log.contains(&format!("workspace {op} host:{id} ")), "{log}");
    }
    assert_eq!(json(f.cli().arg("sync"))["items"][0]["skipped"], true);
    assert_eq!(
        json(f.cli().args(["sync", "--force"]))["items"][0]["publish_outcome"],
        "skipped_unchanged"
    );
    let new = f.prepare("new");
    let result = json(f.cli().arg("mount").arg(&new));
    assert_eq!(result["drift_warnings"].as_array().unwrap().len(), 1);
    assert_eq!(
        fs::read_to_string(old.join("target/debug/tool")).unwrap(),
        "original"
    );
    assert_eq!(
        fs::read_to_string(new.join("target/debug/tool")).unwrap(),
        "modified"
    );
}

#[test]
#[ignore = "requires LayerFS and FUSE"]
fn busy_cargo_then_concurrent_auto_sync_and_profile_change() {
    let f = Fixture::new();
    f.init();
    let lock = fs::File::create(f.repo.join("target/debug/.cargo-lock")).unwrap();
    lock.lock().unwrap();
    fs::create_dir(f.repo.join("target/release")).unwrap();
    fs::write(f.repo.join("target/release/tool"), "release").unwrap();
    fs::write(f.repo.join("Cargo.lock"), "v2").unwrap();
    let busy = f.prepare("busy");
    let out = json(f.cli().arg("mount").arg(&busy));
    assert!(out["auto_sync_skipped_reason"]
        .as_str()
        .unwrap()
        .contains("cargo_lock_busy:"));
    assert!(!busy.join("target/release").exists());
    drop(lock);
    let wts = ["one", "two", "three"].map(|name| f.prepare(name));
    let results = thread::scope(|s| {
        let f = &f;
        let handles = wts
            .each_ref()
            .map(|wt| s.spawn(move || json(f.cli().arg("mount").arg(wt))));
        handles.map(|h| h.join().unwrap())
    });
    assert_eq!(
        results.iter().filter(|v| v["auto_synced"] == true).count(),
        1
    );
    assert!(results
        .iter()
        .any(|v| v["mounted"][0]["auto_sync_waited"] == true));
    for wt in wts {
        assert_eq!(
            fs::read_to_string(wt.join("target/release/tool")).unwrap(),
            "release"
        )
    }
    fs::create_dir(f.repo.join("target/fast-rel")).unwrap();
    fs::write(f.repo.join("target/fast-rel/tool"), "fast").unwrap();
    let next = f.prepare("next");
    assert_eq!(json(f.cli().arg("mount").arg(&next))["auto_synced"], true);
    assert!(next.join("target/fast-rel/tool").exists());
}

#[test]
#[ignore = "requires LayerFS and FUSE"]
fn isolated_daemon_crash_doctor_fix_and_orphan_gc() {
    let f = Fixture::new();
    f.init();
    let wt = f.prepare("crash");
    success(&mut f.hook(&wt, "mount"));
    let state: Value =
        serde_json::from_slice(&fs::read(f.dir.join("state.json")).unwrap()).unwrap();
    let id = state["worktrees"][wt.to_str().unwrap()]["mounts"][0]["workspace_id"]
        .as_str()
        .unwrap();
    let listed_id = || {
        json(f.command(f.layerfs.to_str().unwrap()).args([
            "workspace",
            "list",
            "--sandbox",
            "host",
            "--json",
            "--detail",
        ]))["items"][0]["id"]
            .clone()
    };
    let list_has_ids = !listed_id().is_null();
    fs::write(wt.join("source"), "survives").unwrap();
    let pids = f.daemons();
    assert_eq!(pids.len(), 1);
    assert_eq!(unsafe { libc::kill(pids[0], libc::SIGKILL) }, 0);
    thread::sleep(Duration::from_millis(350));
    let issue = &json(f.cli().arg("doctor"))["issues"][0];
    let mut fix = f.cli();
    if !list_has_ids {
        assert_eq!(issue["kind"], "inspection_failed", "{issue}");
        assert!(
            issue["details"]
                .as_str()
                .unwrap()
                .contains("lacks instance id"),
            "{issue}"
        );
        assert_eq!(json(f.cli().args(["doctor", "--fix"]))["ok"], false);
        assert!(f.mounts().contains(&wt.join("target")));
        // Simulate a newer list response for this single isolated workspace.
        let proxy = f.proxy(
            r#"if [ "$1 $2" = "workspace list" ]; then
 "$real" "$@" | sed "s/\"workspace\":/\"id\":\"$INSTANCE\",\"workspace\":/"
 exit
 fi"#,
        );
        fix.env("LAYERFS_BIN", proxy).env("INSTANCE", id);
    } else {
        assert_eq!(listed_id(), id, "a crashed daemon must retain the list ID");
        assert_eq!(issue["kind"], "stale_mount", "{issue}");
        assert_eq!(issue["daemon_ended"], true);
        assert_eq!(issue["workspace_doctor_status"], "not_checked");
    }
    let fixed = json(fix.args(["doctor", "--fix"]));
    assert_eq!(fixed["ok"], true, "{fixed}");
    assert!(f.mounts().is_empty());
    success(&mut f.hook(&wt, "mount"));
    assert_eq!(fs::read_to_string(wt.join("source")).unwrap(), "survives");
    assert!(wt.join("target/debug/tool").is_file());
    fs::remove_file(wt.join(".git")).unwrap();
    assert_eq!(
        json(f.cli().arg("doctor"))["issues"][0]["kind"],
        "orphan_worktree"
    );
    assert_eq!(json(f.cli().arg("gc"))["cleaned_orphans"], 1);
    assert!(f.mounts().is_empty());
}

struct Holder(Child);
impl Drop for Holder {
    fn drop(&mut self) {
        if self.0.try_wait().unwrap().is_none() {
            unsafe {
                libc::kill(-(self.0.id() as i32), libc::SIGKILL);
            }
            let _ = self.0.wait();
        }
    }
}

#[test]
#[ignore = "requires LayerFS, FUSE and python3"]
fn archive_gate_for_holders_and_watchers() {
    let f = Fixture::new();
    f.init();
    let wt = f.prepare("holders");
    for script in [
        "cd target && exec sleep 30",
        "exec 9<target/debug/tool; exec sleep 30",
        "exec python3 -c 'import mmap, time; f=open(\"target/debug/tool\"); m=mmap.mmap(f.fileno(),0,access=mmap.ACCESS_READ); f.close(); time.sleep(30)'",
        "while true; do (cd target && exec sleep 30); done",
        "trap '' TERM; cd target; exec sleep 30",
    ]{
        success(&mut f.hook(&wt,"mount"));
        let child=Holder(f.command("/bin/bash").current_dir(&wt).process_group(0).args(["-c",script]).stderr(Stdio::null()).spawn().unwrap());
        thread::sleep(Duration::from_millis(250));
        let out=f.hook(&wt,"unmount").output().unwrap();
        let log=String::from_utf8_lossy(&out.stderr);
        assert!(log.contains("holder pid="),"{script} {log}");
        if script.starts_with("trap"){
            assert!(!out.status.success());
            drop(child);
            success(&mut f.hook(&wt,"unmount"));
        }else{
            assert!(out.status.success(),"{log}");
            if script.starts_with("while"){assert!(log.contains("respawning"),"{log}")}
        }
        assert!(f.mounts().is_empty());
    }
}

#[test]
#[ignore = "requires LayerFS, FUSE and a Rust toolchain"]
fn cargo_runs_cached_artifacts_and_rebuilds_only_in_the_writing_worktree() {
    let f = Fixture::new();
    let repo = &f.repo;
    fs::create_dir(repo.join("src")).unwrap();
    fs::remove_file(repo.join("Cargo.lock")).unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/main.rs"),
        r#"fn main(){println!("initial")}"#,
    )
    .unwrap();
    let build = |dir: &Path| {
        let mut cmd = f.command(env!("CARGO"));
        // Keep rustup toolchain discovery independent of the fixture's empty HOME.
        if let Some(home) = env::var_os("RUSTUP_HOME") {
            cmd.env("RUSTUP_HOME", home);
        }
        if let Some(toolchain) = env::var_os("RUSTUP_TOOLCHAIN") {
            cmd.env("RUSTUP_TOOLCHAIN", toolchain);
        }
        success(
            cmd.current_dir(dir)
                .args(["build", "--offline", "--release"]),
        );
    };
    build(repo);
    f.git(repo, &["add", "src", "Cargo.toml", "Cargo.lock"]);
    f.git(
        repo,
        &[
            "-c",
            "user.email=test@example.org",
            "-c",
            "user.name=Test",
            "commit",
            "-qm",
            "fixture",
        ],
    );
    f.init();
    let a = f.prepare("cargo-a");
    let b = f.prepare("cargo-b");
    let output =
        |dir: &Path| success(f.command("./target/release/fixture").current_dir(dir)).stdout;
    for wt in [&a, &b] {
        success(&mut f.hook(wt, "mount"));
        assert_eq!(output(wt), b"initial\n");
    }
    fs::write(
        a.join("src/main.rs"),
        r#"fn main(){println!("changed in A")}"#,
    )
    .unwrap();
    build(&a);
    assert_eq!(output(&a), b"changed in A\n");
    assert_eq!(output(&b), b"initial\n");
    assert_eq!(output(repo), b"initial\n");
}

#[test]
#[ignore = "requires LayerFS and FUSE"]
fn replacement_between_check_and_unmount_survives() {
    let f = Fixture::new();
    f.init();
    let wt = f.prepare("race");
    success(&mut f.hook(&wt, "mount"));
    let file = f.dir.join("state.json");
    let original = fs::read(&file).unwrap();
    let state: Value = serde_json::from_slice(&original).unwrap();
    let record = &state["worktrees"][wt.to_str().unwrap()]["mounts"][0];
    let id = record["workspace_id"].as_str().unwrap();
    // Replace the mount after the last inventory check, inside the CLI boundary.
    let proxy = f.proxy(r#"if [ "$1 $2" = "workspace unmount" ] && [ ! -e "$HOME/replaced" ]; then
 "$real" workspace unmount "host:$BRANCH" --discard --json --detail >/dev/null
 "$real" workspace mount deps/fixture "$BRANCH" --host --path "$PWD/target" --name "$BRANCH" --json --detail > "$HOME/replaced"
 echo foreign > "$PWD/target/marker"
 fi"#);
    let out = f
        .hook(&wt, "unmount")
        .env("LAYERFS_BIN", proxy)
        .env("BRANCH", record["branch"].as_str().unwrap())
        .output()
        .unwrap();
    assert!(!out.status.success());
    let log = fs::read_to_string(f.dir.join("calls")).unwrap();
    assert!(
        log.contains(&format!("workspace unmount host:{id} --discard")),
        "{log}"
    );
    assert_eq!(log.matches("workspace unmount ").count(), 1);
    assert!(!log.contains("branch remove"));
    assert_eq!(fs::read(file).unwrap(), original);
    assert_eq!(
        fs::read_to_string(wt.join("target/marker")).unwrap(),
        "foreign\n"
    );
}

#[test]
#[ignore = "requires LayerFS and FUSE"]
fn same_name_remount_is_foreign_even_with_identical_path_and_caller() {
    let f = Fixture::new();
    f.init();
    let wt = f.prepare("foreign");
    success(&mut f.hook(&wt, "mount"));
    let file = f.dir.join("state.json");
    let original = fs::read(&file).unwrap();
    let state: Value = serde_json::from_slice(&original).unwrap();
    let record = &state["worktrees"][wt.to_str().unwrap()]["mounts"][0];
    let name = record["branch"].as_str().unwrap();
    let real = || f.command(f.layerfs.to_str().unwrap());
    success(real().args([
        "workspace",
        "unmount",
        record["workspace"].as_str().unwrap(),
        "--discard",
        "--json",
        "--detail",
    ]));
    let path = wt.join("target");
    let new = json(real().args([
        "workspace",
        "mount",
        "deps/fixture",
        name,
        "--host",
        "--path",
        path.to_str().unwrap(),
        "--name",
        name,
        "--json",
        "--detail",
    ]));
    assert_ne!(new["id"], record["workspace_id"]);
    fs::write(path.join("marker"), "foreign").unwrap();
    assert!(!f.hook(&wt, "mount").status().unwrap().success());
    assert!(!f.hook(&wt, "unmount").status().unwrap().success());
    fs::remove_file(wt.join(".git")).unwrap();
    assert_eq!(json(f.cli().args(["doctor", "--fix"]))["ok"], false);
    assert!(!f.cli().arg("gc").status().unwrap().success());
    assert_eq!(fs::read(file).unwrap(), original);
    assert_eq!(fs::read_to_string(path.join("marker")).unwrap(), "foreign");
}

#[test]
#[ignore = "requires LayerFS and FUSE"]
fn retry_after_real_publish_does_not_publish_twice() {
    let f = Fixture::new();
    f.init();
    fs::write(f.repo.join("target/debug/tool"), "changed").unwrap();
    let proxy = f.proxy(r#"if [ "$1 $2" = "branch remove" ]; then exit 6; fi"#);
    assert!(!f
        .cli()
        .env("LAYERFS_BIN", &proxy)
        .args(["sync", "--force"])
        .output()
        .unwrap()
        .status
        .success());
    let lock = f.dir.join("config.lock");
    fs::remove_file(&lock).unwrap();
    fs::create_dir(&lock).unwrap();
    let proxy = f.proxy("");
    assert!(!f
        .cli()
        .env("LAYERFS_BIN", &proxy)
        .args(["sync", "--force"])
        .output()
        .unwrap()
        .status
        .success());
    fs::remove_dir(lock).unwrap();
    let report = json(f.cli().env("LAYERFS_BIN", proxy).args(["sync", "--force"]));
    assert_eq!(report["items"][0]["recovered"], true);
    assert_eq!(
        fs::read_to_string(f.dir.join("calls"))
            .unwrap()
            .matches("branch publish")
            .count(),
        1
    );
    assert_eq!(json(f.cli().arg("sync"))["items"][0]["skipped"], true);
}

#[test]
#[ignore = "requires LayerFS and FUSE"]
fn state_write_failure_after_mount_rolls_back_only_our_instance() {
    let f = Fixture::new();
    f.init();
    let wt = f.prepare("interrupted");
    let proxy = f.proxy(
        r#"if [ "$1 $2" = "workspace mount" ]; then
 "$real" "$@"
 mv "$LAYERFS_CACHE_STATE" "$HOME/saved"
 mkdir "$LAYERFS_CACHE_STATE"
 exit
 fi"#,
    );
    assert!(!f
        .hook(&wt, "mount")
        .env("LAYERFS_BIN", proxy)
        .output()
        .unwrap()
        .status
        .success());
    assert!(f.mounts().is_empty());
    let state = f.dir.join("state.json");
    fs::remove_dir(&state).unwrap();
    fs::rename(f.dir.join("saved"), &state).unwrap();
    success(&mut f.hook(&wt, "mount"));
    success(&mut f.hook(&wt, "unmount"));
    assert!(f.mounts().is_empty());
}

#[test]
#[ignore = "requires LayerFS and FUSE"]
fn lost_publish_response_recovers_from_main_provenance() {
    let f = Fixture::new();
    f.init();
    fs::write(f.repo.join("target/debug/tool"), "changed").unwrap();
    let proxy = f.proxy(
        r#"if [ "$1 $2" = "branch publish" ]; then
 "$real" "$@" >/dev/null
 exit 5
 fi"#,
    );
    assert!(!f
        .cli()
        .env("LAYERFS_BIN", &proxy)
        .args(["sync", "--force"])
        .output()
        .unwrap()
        .status
        .success());
    let report = json(f.cli().env("LAYERFS_BIN", proxy).args(["sync", "--force"]));
    assert_eq!(report["items"][0]["recovered"], true);
    let calls = fs::read_to_string(f.dir.join("calls")).unwrap();
    assert!(calls.contains("commit get"));
    assert_eq!(calls.matches("branch publish").count(), 1);
}

#[test]
#[ignore = "requires LayerFS and FUSE"]
fn auto_sync_fallback_and_deduplicated_drift() {
    let f = Fixture::new();
    f.init();
    let wt = f.prepare("drift");
    success(&mut f.hook(&wt, "mount"));
    success(&mut f.hook(&wt, "unmount"));
    fs::write(f.repo.join("Cargo.lock"), "changed").unwrap();
    fs::write(wt.join("Cargo.lock"), "drift").unwrap();
    let cfg = f.dir.join("config.toml");
    let mut config: toml::Value = toml::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
    let mounts = config["repos"][f.repo.to_str().unwrap()]["mounts"]
        .as_array_mut()
        .unwrap();
    mounts[0]["on_lockfile_drift"] = toml::Value::String("auto_update".into());
    mounts[0].as_table_mut().unwrap().insert(
        "update_cmd".into(),
        toml::Value::String("echo updated >> marker".into()),
    );
    let mut other = mounts[0].clone();
    other["path"] = toml::Value::String("second".into());
    other
        .as_table_mut()
        .unwrap()
        .insert("auto_sync".into(), toml::Value::String("off".into()));
    mounts.push(other);
    config["fallback_on_error"] = toml::Value::Boolean(true);
    fs::write(&cfg, toml::to_string(&config).unwrap()).unwrap();
    let proxy =
        f.proxy(r#"if [ "$1 $2" = "branch fork" ]; then case "$4" in sync-*) exit 5;; esac; fi"#);
    let result = json(f.cli().env("LAYERFS_BIN", proxy).arg("mount").arg(&wt));
    assert!(result["auto_sync_skipped_reason"]
        .as_str()
        .unwrap()
        .contains("sync_error"));
    assert_eq!(result["drift_warnings"].as_array().unwrap().len(), 2);
    assert_eq!(fs::read_to_string(wt.join("marker")).unwrap(), "updated\n");
}

#[test]
#[ignore = "requires LayerFS and FUSE"]
fn changed_home_source_branch_or_failed_probe_blocks_cleanup() {
    let f = Fixture::new();
    f.init();
    let wt = f.prepare("proof");
    success(&mut f.hook(&wt, "mount"));
    let file = f.dir.join("state.json");
    let original = fs::read(&file).unwrap();
    let path = wt.join("target");
    fs::remove_file(wt.join(".git")).unwrap();
    let proxy = f.proxy("");
    let check = || {
        assert!(!f
            .hook(&wt, "unmount")
            .env("LAYERFS_BIN", &proxy)
            .output()
            .unwrap()
            .status
            .success());
        assert!(!f
            .cli()
            .env("LAYERFS_BIN", &proxy)
            .arg("gc")
            .output()
            .unwrap()
            .status
            .success());
        assert_eq!(
            json(f.cli().env("LAYERFS_BIN", &proxy).args(["doctor", "--fix"]))["ok"],
            false
        );
        assert!(f.mounts().contains(&path));
    };
    for field in [
        "home",
        "branch_id",
        "project",
        "caller",
        "workspace_id",
        "source",
    ] {
        let mut state: Value = serde_json::from_slice(&original).unwrap();
        let r = &mut state["worktrees"][wt.to_str().unwrap()]["mounts"][0];
        if field == "source" {
            r[field]["instance"] = "another".into()
        } else {
            r[field] = "another".into()
        }
        fs::write(&file, state.to_string()).unwrap();
        check();
    }
    fs::write(&file, &original).unwrap();
    f.proxy(r#"if [ "$1 $2" = "sandbox get" ]; then exit 1; fi"#);
    check();
    f.proxy(r#"if [ "$1 $2" = "workspace doctor" ]; then exit 1; fi"#);
    assert_eq!(
        json(f.cli().env("LAYERFS_BIN", &proxy).args(["doctor", "--fix"]))["ok"],
        false
    );
    let log = fs::read_to_string(f.dir.join("calls")).unwrap();
    assert!(!log.contains("workspace unmount") && !log.contains("branch remove"));
    assert_eq!(fs::read(&file).unwrap(), original);
    fs::rename(&file, f.dir.join("hidden")).unwrap();
    assert!(!f.hook(&wt, "mount").output().unwrap().status.success());
    assert!(f.mounts().contains(&path));
    fs::rename(f.dir.join("hidden"), &file).unwrap();
    success(&mut f.hook(&wt, "unmount"));
}

#[test]
#[ignore = "requires LayerFS and FUSE"]
fn interrupted_setup_keeps_receipt_until_verified_retry() {
    let f = Fixture::new();
    f.init();
    let wt = f.prepare("retry");
    let proxy = f.proxy(r#"if [ "$1 $2" = "workspace list" ]; then exit 5; fi"#);
    assert!(!f
        .hook(&wt, "mount")
        .env("LAYERFS_BIN", proxy)
        .output()
        .unwrap()
        .status
        .success());
    let state: Value =
        serde_json::from_slice(&fs::read(f.dir.join("state.json")).unwrap()).unwrap();
    let r = &state["worktrees"][wt.to_str().unwrap()]["mounts"][0];
    assert_eq!(r["phase"], "cleanup");
    assert!(!r["workspace_id"].as_str().unwrap().is_empty());
    assert!(f.mounts().contains(&wt.join("target")));
    success(&mut f.hook(&wt, "mount"));
    assert_eq!(json(f.cli().arg("doctor"))["ok"], true);
    success(&mut f.hook(&wt, "unmount"));
}
