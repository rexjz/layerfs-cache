use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::{symlink, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Output},
};

// The stub speaks the LayerFS process protocol. It never mounts or signals anything.
const STUB: &str = r#"#!/bin/sh
set -eu
echo "$* | $LAYERFS_ROOT | $LAYERFS_CALLER" >> "$HOME/log"
case "$*" in *' --json --detail') ;; *) exit 4;; esac
refuse() { echo '{"done":0}' >&2; echo "$1" >&2; exit 125; }
case "$1 $2" in
'workspace mount')
    if [ "$3" = "deps/bad" ]; then refuse '{"error":"Capacity","message":"limit"}'; fi
    printf '{"workspace":"host:%s","branch":"%s","id":"instance","path":"%s"}\n' "$4" "$4" "$7";;
'branch fork')
    echo "$4" > "$HOME/forked"
    printf '{"branch":"%s","commit":"base"}' "$4";;
'branch get')
    if [ "$4" = main ]; then echo '{"branch":"main","commit":"published","id":"main-id"}'; exit; fi
    if [ -f "$HOME/forked" ]; then printf '{"branch":"%s","commit":"base","id":"branch-id"}' "$4"
    else refuse '{"error":"NotFound","detail":{"code":"NoSuchBranch"}}'; fi;;
'branch remove')
    if [ -f "$HOME/block-remove" ]; then exit 5; fi
    rm -f "$HOME/forked"; echo '{}';;
'workspace list')
    case "$5" in --cursor) cat "$HOME/page-$6";; *) cat "$HOME/workspaces";; esac;;
'sandbox get')
    if [ -f "$HOME/idle" ]; then rm "$HOME/idle"; echo '{"sandbox":"host","workspaces":[],"daemons":[{"store":"deps","ended":false}]}'; else cat "$HOME/sandbox"; fi;;
'store compact')
    if [ -f "$HOME/conflict" ]; then rm "$HOME/conflict"; refuse '{"error":"Conflict"}'; fi
    echo '{"outcome":"unchanged","dead_bytes":0}';;
*) echo '{}';;
esac
"#;

struct Cli {
    dir: tempfile::TempDir,
    repo: PathBuf,
    wt: PathBuf,
    config: PathBuf,
    state: PathBuf,
}
impl Cli {
    fn new() -> Self {
        let dir = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        let home = dir.path().canonicalize().unwrap();
        let repo = home.join("repo");
        let wt = home.join("wt space");
        fs::create_dir_all(repo.join("target")).unwrap();
        fs::create_dir_all(wt.join(".git")).unwrap();
        let bin = home.join("stub");
        fs::write(&bin, STUB).unwrap();
        fs::set_permissions(bin, fs::Permissions::from_mode(0o755)).unwrap();
        fs::create_dir_all(home.join("isolated/home")).unwrap();
        fs::write(
            home.join("workspaces"),
            r#"{"items":[],"next_cursor":null,"not_listed":[]}"#,
        )
        .unwrap();
        fs::write(
            home.join("sandbox"),
            r#"{"sandbox":"host","workspaces":[],"daemons":[]}"#,
        )
        .unwrap();
        let config = home.join("config.json");
        let state = home.join("state.json");
        Self {
            dir,
            repo,
            wt,
            config,
            state,
        }
    }
    fn config(&self, mounts: Value, fallback: bool) {
        fs::write(&self.config,json!({"caller":"test","fallback_on_error":fallback,"repos":{self.repo.to_str().unwrap():{"mounts":mounts}}}).to_string()).unwrap();
    }
    fn cmd(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_layerfs-cache"));
        let dir = self.dir.path();
        cmd.env_clear()
            .current_dir(dir)
            .env("HOME", dir)
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("TMPDIR", dir)
            .env("LAYERFS_BIN", dir.join("stub"))
            .env("LAYERFS_ROOT", dir.join("isolated"))
            .env("LAYERFS_CACHE_CONFIG", &self.config)
            .env("LAYERFS_CACHE_STATE", &self.state)
            .env("ORCA_ROOT_PATH", &self.repo)
            .env("ORCA_WORKTREE_PATH", &self.wt);
        cmd
    }
    fn log(&self) -> String {
        fs::read_to_string(self.dir.path().join("log")).unwrap_or_default()
    }
}

fn run(cmd: &mut Command, code: i32) -> Output {
    let out = cmd.output().unwrap();
    assert_eq!(out.status.code(), Some(code), "{cmd:?} {out:?}");
    out
}
fn report(cmd: &mut Command) -> Value {
    let out = run(cmd, 0);
    serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"))
}

#[test]
fn flags_defaults_and_hooks() {
    let c = Cli::new();
    assert_eq!(
        report(c.cmd().args(["--json", "-v"]))["version"],
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(
        run(c.cmd().arg("version"), 0).stdout,
        concat!("layerfs-cache ", env!("CARGO_PKG_VERSION"), "\n").as_bytes()
    );
    for args in [
        &[][..],
        &["unknown"],
        &["mount", "--fix"],
        &["gc", "--timeout=10"],
        &["sync", "--dir"],
    ] {
        run(c.cmd().args(args), 2);
    }
    for cmd in ["init", "mount", "unmount", "sync", "doctor", "gc"] {
        assert!(!run(c.cmd().args([cmd, "--help"]), 0).stderr.is_empty());
    }
    run(c.cmd().arg("init"), 1);
    for cmd in ["mount", "unmount"] {
        run(
            c.cmd()
                .env("LAYERFS_CACHE_DISABLE", "1")
                .args([cmd, "--bad"]),
            0,
        );
    }
    run(c.cmd().arg("mount"), 0);
    c.config(json!([{"path":"target","project":"deps/test"}]), false);
    let main = run(c.cmd().arg("mount").arg(&c.repo), 0);
    assert!(String::from_utf8_lossy(&main.stderr).contains("skipping main repo root"));
    assert!(c.log().is_empty());
    let home = c.dir.path().canonicalize().unwrap();
    let default = home.join(".config/layerfs-cache/config.toml");
    fs::create_dir_all(default.parent().unwrap()).unwrap();
    fs::write(
        &default,
        format!(
            "[[repos.'{}'.mounts]]\npath='target'\nproject='deps/test'",
            c.repo.display()
        ),
    )
    .unwrap();
    fs::create_dir(c.wt.join("target")).unwrap();
    fs::write(c.wt.join("target/source"), "safe").unwrap();
    let result = report(
        c.cmd()
            .env_remove("LAYERFS_CACHE_CONFIG")
            .env_remove("LAYERFS_CACHE_STATE")
            .args(["mount", "-json"]),
    );
    assert_eq!(result["skipped"][0], "target:non_empty");
    assert!(home.join(".local/state/layerfs-cache/state.lock").exists());
}

#[test]
fn skip_nonempty_and_symlink_without_touching_source() {
    let c = Cli::new();
    c.config(
        json!([{"path":"target","project":"deps/t"},{"path":"node_modules","project":"deps/n"}]),
        false,
    );
    fs::create_dir(c.wt.join("target")).unwrap();
    fs::write(c.wt.join("target/source"), "keep").unwrap();
    symlink(&c.repo, c.wt.join("node_modules")).unwrap();
    let result = report(c.cmd().args(["mount", "--json"]));
    assert_eq!(
        result["skipped"],
        json!(["target:non_empty", "node_modules:not_directory"])
    );
    assert!(result["mounted"].is_null());
    assert!(c.log().is_empty());
    c.config(
        json!([{"path":"node_modules/nested","project":"deps/n"}]),
        false,
    );
    run(c.cmd().arg("mount"), 1);
    assert!(!c.repo.join("nested").exists());
    assert_eq!(
        fs::read_to_string(c.wt.join("target/source")).unwrap(),
        "keep"
    );
}

#[test]
fn rollback_fallback_writeback_and_env_precedence() {
    let c = Cli::new();
    for fallback in [false, true] {
        c.config(
            json!([{"path":"target","project":"deps/bad","writeback":true}]),
            fallback,
        );
        let out = run(
            c.cmd()
                .env("LAYERFS_ROOT", c.dir.path().join("isolated"))
                .env("LAYERFS_CALLER", "override")
                .arg("mount"),
            if fallback { 0 } else { 1 },
        );
        assert!(String::from_utf8_lossy(&out.stderr).contains("--workspaces 64"));
        assert!(
            state(&c)["worktrees"].as_object().unwrap().is_empty() && !c.wt.join("target").exists()
        );
        let log = c.log();
        assert!(!log.contains("workspace unmount") && log.contains("branch remove deps/bad"));
        assert_eq!(log.contains("--writeback"), cfg!(target_os = "linux"));
        assert!(log.contains("isolated | override"));
    }
}

fn state(c: &Cli) -> Value {
    serde_json::from_slice(&fs::read(&c.state).unwrap()).unwrap()
}
fn write(path: impl AsRef<Path>, v: Value) {
    fs::write(path, v.to_string()).unwrap()
}

#[test]
fn interrupted_rollback_retries_and_preserves_existing_directory() {
    let c = Cli::new();
    c.config(json!([{"path":"target","project":"deps/bad"}]), false);
    fs::create_dir(c.wt.join("target")).unwrap();
    let marker = c.dir.path().join("block-remove");
    fs::write(&marker, "").unwrap();
    run(c.cmd().arg("mount"), 1);
    let key = c.wt.to_str().unwrap();
    assert_eq!(state(&c)["worktrees"][key]["mounts"][0]["phase"], "cleanup");
    fs::remove_file(marker).unwrap();
    run(c.cmd().arg("unmount"), 0);
    assert!(state(&c)["worktrees"][key].is_null());
    assert!(c.wt.join("target").is_dir());
    assert_eq!(c.log().matches("branch remove").count(), 2);
}

#[test]
fn partial_unmount_retains_unverifiable_records() {
    let c = Cli::new();
    let key = c.wt.to_str().unwrap();
    let old = json!({"rel_path":"target","mount_path":c.wt.join("target"),"project":"deps/t","branch":"wt-old","workspace":"host:wt-old"});
    let gone = json!({"rel_path":"nested/nm","mount_path":c.wt.join("nested/nm"),"home":c.dir.path().join("isolated/home"),"project":"deps/t","branch":"wt-gone","branch_id":"id","workspace":"host:wt-gone","workspace_id":"a".repeat(64),"source":{"kind":"fuse","source":"layerfs","instance":"old"}});
    write(&c.state, json!({"worktrees":{key:{"mounts":[old,gone]}}}));
    run(c.cmd().arg("unmount"), 1);
    assert_eq!(
        state(&c)["worktrees"][key]["mounts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        report(c.cmd().args(["doctor", "--fix", "--json"]))["ok"],
        false
    );
    assert!(!c.log().contains("workspace unmount") && !c.log().contains("branch remove"));
}

#[test]
fn gc_grace_and_conflict_retry() {
    let c = Cli::new();
    for name in ["idle", "conflict"] {
        fs::write(c.dir.path().join(name), "").unwrap();
    }
    let result = report(c.cmd().args([
        "--json",
        "gc",
        "--compact",
        "--store=deps",
        "--timeout=1m15s",
    ]));
    assert_eq!(result["compact_outcome"], "unchanged");
    assert_eq!(c.log().matches("store compact").count(), 2);
    assert_eq!(c.log().matches("sandbox get").count(), 3);
}

fn row(i: usize) -> Value {
    json!({"sandbox":"host","workspace":format!("host:wt-{i}"),"project":if i==100{"deps/t"}else{"other/t"},"branch":format!("wt-{i}"),"path":format!("/tmp/path-{i}"),"id":format!("{i:064x}")})
}

#[test]
fn inventory_requires_unambiguous_instance_ids() {
    let c = Cli::new();
    let dir = c.dir.path();
    let doctor = |items: Value, live: Value| {
        write(
            dir.join("workspaces"),
            json!({"items":items,"next_cursor":null,"not_listed":[]}),
        );
        write(
            dir.join("sandbox"),
            json!({"sandbox":"host","workspaces":live,"daemons":[{"store":"other","ended":live.as_array().unwrap().is_empty()}]}),
        );
        report(c.cmd().args(["doctor", "--fix", "--json"]))["issues"][0]["kind"].clone()
    };
    let mut old = row(1);
    old["id"] = Value::Null;
    assert_eq!(
        doctor(json!([old]), json!([row(1)])),
        "untracked_host_workspace"
    );
    assert_eq!(doctor(json!([old]), json!([])), "inspection_failed");
    assert_eq!(
        doctor(json!([row(1)]), json!([])),
        "untracked_host_workspace"
    );
    for invalid in ["", "wt-1", &"A".repeat(64), &"0".repeat(63)] {
        old["id"] = json!(invalid);
        assert_eq!(doctor(json!([old]), json!([old])), "inspection_failed");
    }
    let mut duplicate = row(2);
    duplicate["id"] = row(1)["id"].clone();
    assert_eq!(
        doctor(json!([row(1), duplicate]), json!([])),
        "inspection_failed"
    );
    assert!(!c.log().contains("workspace unmount"));
}

#[test]
fn paged_inventory_checks_every_store_and_requires_complete_pages() {
    let c = Cli::new();
    let dir = c.dir.path();
    let mut all = (0..=100).map(row).collect::<Vec<_>>();
    let first = json!({"items":&all[..100],"next_cursor":"more","not_listed":[]});
    write(dir.join("workspaces"), first);
    write(
        dir.join("sandbox"),
        json!({"sandbox":"host","workspaces":all,"daemons":[]}),
    );
    let page = dir.join("page-more");
    write(
        &page,
        json!({"items":[row(100)],"next_cursor":null,"not_listed":[]}),
    );
    let doctor = || report(c.cmd().args(["doctor", "--fix", "--json"]));
    let compact = || run(c.cmd().args(["gc", "--compact", "--timeout=0s"]), 1);
    assert_eq!(doctor()["issues"].as_array().unwrap().len(), 101);
    assert!(String::from_utf8_lossy(&compact().stderr).contains("host:wt-100"));
    assert!(c
        .log()
        .contains("workspace list --sandbox host --cursor more"));
    fs::remove_file(&page).unwrap();
    for bad in [
        None,
        Some(json!({})),
        Some(json!({"items":[],"next_cursor":null,"not_listed":[]})),
        Some(json!({"items":[row(100)],"next_cursor":"more","not_listed":[]})),
        Some(json!({"items":[row(100)],"next_cursor":null,"not_listed":[{"sandbox":"host"}]})),
        Some(json!({"items":[row(100)],"not_listed":[]})),
        Some(json!({"items":[row(100)],"next_cursor":2,"not_listed":[]})),
    ] {
        if let Some(v) = bad {
            write(&page, v)
        }
        assert_eq!(doctor()["issues"][0]["kind"], "inspection_failed");
        compact();
    }
    all[100]["id"] = json!("f".repeat(64));
    write(
        &page,
        json!({"items":[all[100]],"next_cursor":null,"not_listed":[]}),
    );
    assert_eq!(doctor()["issues"][0]["kind"], "inspection_failed");
    compact();
    assert!(!c.log().contains("store compact") && !c.log().contains("workspace unmount"));
}

#[test]
fn published_recovery_retries_only_cleanup_and_metadata() {
    let c = Cli::new();
    c.config(json!([{"project":"deps/t","path":"target"}]), false);
    let d = c.dir.path();
    let key = c.repo.join("target");
    let marker = d.join("block-remove");
    fs::write(&marker, "").unwrap();
    fs::write(d.join("forked"), "sync-test").unwrap();
    let mut pending = json!({"config":c.config,"published":"published","outcome":"published","update":{"path":"target","project":"deps/t","base_dir_fingerprint":"original"},"record":{"phase":"publishing","home":d.join("isolated/home"),"project":"deps/t","branch":"sync-test","branch_id":"branch-id","workspace":"host:sync-test","directory":[1,2],"mount_path":d.join("layerfs-cache-sync-test"),"rel_path":"layerfs-cache-sync-test"}});
    let install = |p: &Value| write(&c.state, json!({"syncs":{key.to_str().unwrap():p}}));
    let sync = || {
        let mut cmd = c.cmd();
        cmd.args(["sync", "--json", "--force"]).arg(&c.repo);
        cmd
    };
    install(&pending);
    run(&mut sync(), 1);
    assert!(!c.log().contains("branch remove"));
    pending["record"]["phase"] = json!("published");
    install(&pending);
    run(&mut sync(), 1);
    fs::remove_file(marker).unwrap();
    let lock = d.join("config.json.lock");
    fs::create_dir(&lock).unwrap();
    run(&mut sync(), 1);
    assert!(!d.join("forked").exists());
    fs::remove_dir(lock).unwrap();
    assert_eq!(report(&mut sync())["items"][0]["recovered"], true);
    assert!(state(&c)["syncs"].as_object().unwrap().is_empty());
    assert!(fs::read_to_string(&c.config).unwrap().contains("original"));
    assert!(!c.log().contains("branch publish") && !c.log().contains("branch fork"));
}
