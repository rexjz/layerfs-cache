mod args;
mod config;
mod freshness;
mod identity;
mod layerfs;
mod maintenance;
mod mount;
mod sync;
mod sysmount;
mod unmount;

use anyhow::{Context, Result};
use args::Options;
use config::Config;
use layerfs::Client;
use serde_json::Value;
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};

fn variable(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.is_empty())
}

fn canonical(path: &Path) -> Result<PathBuf> {
    let abs = std::path::absolute(path)?;
    if let Ok(path) = abs.canonicalize() {
        return Ok(path);
    }
    // archive and gc may be called after the final component was removed.
    if let (Some(parent), Some(name)) = (abs.parent(), abs.file_name()) {
        if let Ok(parent) = parent.canonicalize() {
            return Ok(parent.join(name));
        }
    }
    Ok(abs)
}

fn repo_root(wt: &Path) -> Result<PathBuf> {
    if let Some(p) = variable("ORCA_ROOT_PATH") {
        return canonical(Path::new(&p));
    }
    let git = Command::new("git")
        .arg("-C")
        .arg(wt)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output();
    if let Ok(out) = git {
        if out.status.success() {
            let common = PathBuf::from(std::str::from_utf8(&out.stdout)?.trim());
            return canonical(if common.ends_with(".git") {
                common.parent().unwrap_or(&common)
            } else {
                &common
            });
        }
    }
    Ok(wt.to_owned())
}

fn empty(path: &Path) -> io::Result<bool> {
    Ok(fs::read_dir(path)?.next().transpose()?.is_none())
}

fn as_str(p: &Path) -> Result<&str> {
    p.to_str().context("path is not valid UTF-8")
}

fn optional_list<T>(list: &[T]) -> Option<&[T]> {
    (!list.is_empty()).then_some(list)
}

fn pretty(v: Value) {
    println!("{}", serde_json::to_string_pretty(&v).unwrap())
}

struct App {
    opts: Options,
    cfg: Config,
    client: Client,
}

fn run(opts: Options) -> Result<()> {
    let cmd = opts.command.as_str();
    let path = canonical(&opts.path)?;
    let root = if cmd == "mount" {
        let repo = repo_root(&path)?;
        if repo == path {
            eprintln!(
                "layerfs-cache mount: skipping main repo root {}",
                repo.display()
            );
            return Ok(());
        }
        repo
    } else {
        path.clone()
    };
    let cfg = match Config::load(&opts.config) {
        Ok(cfg) => cfg,
        Err(e) if config::missing(&e) && matches!(cmd, "unmount" | "doctor" | "gc") => Config {
            stop_holders_on_unmount: false,
            ..Default::default()
        },
        Err(e) if cmd == "mount" && config::missing(&e) => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("load config {}", opts.config.display())),
    };
    let app = App {
        client: Client::new(&cfg.caller),
        cfg,
        opts,
    };
    match app.opts.command.as_str() {
        "init" | "sync" | "mount" => {
            let Some(repo) = app.cfg.repos.get(&root) else {
                if app.opts.command == "mount" {
                    return Ok(());
                }
                anyhow::bail!(
                    "repo {:?} not configured in {}",
                    root,
                    app.opts.config.display()
                )
            };
            match app.opts.command.as_str() {
                "init" => app.init(&root, &repo.mounts),
                "sync" => app.sync(&root, &repo.mounts),
                _ => app.mount(&root, &path, repo.mounts.clone()),
            }
        }
        "unmount" => app.unmount(&path),
        "doctor" => app.doctor(),
        "gc" => app.gc(),
        _ => unreachable!(),
    }
}

fn main() -> ExitCode {
    let opts = match args::parse() {
        Ok(Some(opts)) => opts,
        Ok(None) => return ExitCode::SUCCESS,
        Err(()) => return 2.into(),
    };
    let cmd = opts.command.clone();
    if let Err(err) = run(opts) {
        eprintln!("layerfs-cache {cmd}: {err:#}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
