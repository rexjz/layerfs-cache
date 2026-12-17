use crate::{
    as_str,
    config::{Mount, Record},
    variable,
};
use anyhow::{bail, ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::Value;
use std::{
    fmt,
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};

#[derive(Debug)]
pub struct Refusal {
    pub code: String,
    message: String,
    phase: String,
    detail: String,
    args: String,
}

impl Refusal {
    fn parse(stderr: &str, args: &[&str]) -> Self {
        let line = stderr
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| l.starts_with('{'));
        let json = line.and_then(|l| serde_json::from_str::<Value>(l).ok());
        let invalid = if line.is_some() {
            "ParseError"
        } else {
            "Unknown"
        };
        let payload = json.unwrap_or_default();
        Self {
            code: payload["error"].as_str().unwrap_or(invalid).into(),
            message: payload["message"].as_str().unwrap_or(stderr).into(),
            phase: payload["detail"]["phase"]
                .as_str()
                .unwrap_or_default()
                .into(),
            detail: payload["detail"]["code"]
                .as_str()
                .unwrap_or_default()
                .into(),
            args: args.join(" "),
        }
    }

    pub fn busy(&self) -> bool {
        self.code == "Busy" && self.phase == "unmount:kernel"
    }
    pub fn retryable(&self) -> bool {
        matches!(self.code.as_str(), "InUse" | "Conflict")
    }

    fn hint(&self, os: &str) -> String {
        let machine = if os == "macos" {
            "macos-host"
        } else {
            "linux-host"
        };
        let arch = std::env::consts::ARCH;
        match self.code.as_str(){
            "Capacity"=>format!("\nhint: host daemon workspace quota reached (default K=16). Unmount idle worktrees, wait ~60s for the host daemon to exit (check `layerfs sandbox get host --json --detail`), then expand capacity:\n  layerfs machine update {machine} --workspaces 64"),
            "Unavailable" if os=="linux" && self.message.contains("no LayerFS daemon at")=>format!("\nhint: on Linux, LayerFS 2.0 expects `layerfs-daemon` at <build_root>/bundle/linux-{arch}/layerfs-daemon (beside bin/ or release/), or under $LAYERFS_BUILD/bundle/linux-{arch}/layerfs-daemon"),
            _=>String::new()
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "layerfs {} refused ({}", self.args, self.code)?;
        if !self.phase.is_empty() {
            write!(f, ", phase={}", self.phase)?
        }
        if !self.detail.is_empty() {
            write!(f, ", code={}", self.detail)?
        }
        write!(f, "): {}", self.message)
    }
}
impl std::error::Error for Refusal {}

fn actionable(err: anyhow::Error) -> anyhow::Error {
    if let Some(r) = err.downcast_ref::<Refusal>() {
        let hint = r.hint(std::env::consts::OS);
        if !hint.is_empty() {
            return anyhow::anyhow!("{err}{hint}");
        }
    }
    err
}

#[derive(Deserialize)]
pub struct Mounted {
    pub workspace: String,
    pub path: PathBuf,
    pub id: String,
    pub branch: String,
    pub project: Option<String>,
}
#[derive(Deserialize)]
pub struct Workspace {
    pub workspace: String,
    pub branch: String,
    pub project: String,
    pub path: String,
    pub id: Option<String>,
    pub caller: Option<String>,
    pub mounted_at: Option<String>,
    pub sandbox: String,
}
#[derive(Deserialize)]
struct List {
    items: Vec<Workspace>,
    next_cursor: Value,
    not_listed: Vec<Value>,
}
#[derive(Deserialize)]
struct Daemon {
    store: String,
    ended: bool,
}
#[derive(Deserialize)]
pub struct Instance {
    pub workspace: String,
    pub branch: String,
    pub path: PathBuf,
    pub id: String,
    pub project: Option<String>,
    pub mounted_at: Option<String>,
}
#[derive(Deserialize)]
pub struct Sandbox {
    sandbox: String,
    daemons: Vec<Daemon>,
    pub workspaces: Vec<Instance>,
}
#[derive(Deserialize)]
pub struct Branch {
    pub id: String,
    pub branch: String,
    pub commit: String,
}
impl Sandbox {
    pub fn ended(&self, store: &str) -> Option<bool> {
        self.daemons
            .iter()
            .find(|d| d.store == store)
            .map(|d| d.ended)
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Commit {
    pub commit: Option<String>,
    pub unchanged: bool,
}
#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Compact {
    pub outcome: String,
    pub freed_bytes: i64,
    pub dead_bytes: i64,
}

pub struct Client {
    bin: String,
    caller: String,
}

impl Client {
    pub fn new(caller: &str) -> Self {
        Self {
            bin: variable("LAYERFS_BIN").unwrap_or_else(|| "layerfs".into()),
            caller: variable("LAYERFS_CALLER").unwrap_or_else(|| {
                if caller.is_empty() {
                    "orca-cache"
                } else {
                    caller
                }
                .into()
            }),
        }
    }

    fn run(&self, args: &[&str]) -> Result<(Vec<u8>, u128)> {
        let mut cmd = Command::new(&self.bin);
        cmd.args(args)
            .args(["--json", "--detail"])
            .env("LAYERFS_CALLER", &self.caller);
        // LayerFS owns LAYERFS_ROOT and LAYERFS_BUILD. Inherit them unchanged.
        let start = Instant::now();
        let output = cmd
            .output()
            .with_context(|| format!("exec layerfs {}", args.join(" ")))?;
        let ms = start.elapsed().as_millis();
        if output.status.success() {
            return Ok((output.stdout, ms));
        }
        let err = String::from_utf8_lossy(&output.stderr);
        let code = output.status.code().unwrap_or(-1);
        if code == 125 {
            return Err(Refusal::parse(err.trim(), args).into());
        }
        bail!("layerfs {} exited {code}: {}", args.join(" "), err.trim())
    }

    fn query<T: DeserializeOwned>(&self, args: &[&str]) -> Result<(T, u128)> {
        let (data, ms) = self.run(args)?;
        let response = serde_json::from_slice(&data)
            .with_context(|| format!("parse {} response", args[..2].join(" ")))?;
        Ok((response, ms))
    }

    pub fn home(&self) -> Result<()> {
        self.run(&["home", "init"]).context("ensure home")?;
        Ok(())
    }
    pub fn ensure_store(&self, name: &str) -> Result<()> {
        match self.run(&["store", "get", name]) {
            Err(e)
                if e.downcast_ref::<Refusal>()
                    .is_some_and(|r| r.code == "NotFound") =>
            {
                self.run(&["store", "create", name])
            }
            res => res,
        }
        .with_context(|| format!("ensure store {name:?}"))?;
        Ok(())
    }
    pub fn init(&self, project: &str, dir: &Path) -> Result<u128> {
        Ok(self
            .run(&["project", "init", project, as_str(dir)?])
            .map_err(actionable)?
            .1)
    }
    pub fn fork(&self, project: &str, name: &str) -> Result<(Branch, u128)> {
        let (v, ms) = self
            .query::<Value>(&["branch", "fork", project, name, "main"])
            .map_err(actionable)?;
        let b = self
            .branch(project, name)?
            .context("forked branch missing")?;
        ensure!(
            v["branch"] == name && v["commit"] == b.commit,
            "fork response mismatch"
        );
        Ok((b, ms))
    }
    pub fn branch(&self, project: &str, name: &str) -> Result<Option<Branch>> {
        match self.query::<Branch>(&["branch", "get", project, name]) {
            Ok((b, _)) => {
                ensure!(
                    b.branch == name && !b.id.is_empty() && !b.commit.is_empty(),
                    "invalid branch identity"
                );
                Ok(Some(b))
            }
            Err(e)
                if e.downcast_ref::<Refusal>()
                    .is_some_and(|r| r.code == "NotFound" && r.detail == "NoSuchBranch") =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
    pub fn remove(&self, project: &str, name: &str) -> Result<()> {
        self.run(&["branch", "remove", project, name])?;
        Ok(())
    }
    pub fn verify_publish(&self, project: &str, name: &str, source: &str) -> Result<String> {
        let main = self.branch(project, "main")?.context("missing main")?;
        let (commit, _) = self.query::<Value>(&["commit", "get", project, &main.commit])?;
        ensure!(
            commit["commit"] == main.commit
                && commit["branch"] == "main"
                && commit["via"] == "publish"
                && commit["source_branch"] == name
                && commit["source_commit"] == source,
            "main does not prove publication of {name} at {source}"
        );
        Ok(main.commit)
    }
    pub fn publish(&self, project: &str, name: &str) -> Result<(Value, u128)> {
        self.query(&["branch", "publish", project, name])
    }
    pub fn mount(&self, m: &Mount, name: &str, path: &Path) -> Result<(Mounted, u128)> {
        let mut args = vec![
            "workspace",
            "mount",
            &m.project,
            name,
            "--host",
            "--path",
            as_str(path)?,
            "--name",
            name,
        ];
        if m.writeback && cfg!(target_os = "linux") {
            args.push("--writeback")
        }
        self.query(&args).map_err(actionable)
    }
    pub fn unmount(&self, record: &Record, discard: bool, force: bool) -> Result<u128> {
        let handle = record.instance_handle()?;
        let mut args = vec!["workspace", "unmount", &handle];
        if discard {
            args.push("--discard")
        }
        if force && cfg!(target_os = "macos") {
            args.push("--force")
        }
        Ok(self.run(&args)?.1)
    }
    pub fn commit(&self, record: &Record, label: &str) -> Result<(Commit, u128)> {
        self.query(&[
            "workspace",
            "commit",
            &record.instance_handle()?,
            "-m",
            &format!("sync {label}"),
        ])
    }
    pub fn list(&self) -> Result<Vec<Workspace>> {
        let mut rows = vec![];
        let mut cursors = std::collections::HashSet::new();
        let mut names = std::collections::HashSet::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut args = vec!["workspace", "list", "--sandbox", "host"];
            if let Some(c) = &cursor {
                args.extend(["--cursor", c]);
            }
            let page = self
                .query::<List>(&args)
                .context("incomplete host workspace list")?
                .0;
            ensure!(
                page.not_listed.is_empty(),
                "incomplete workspace list: not_listed={:?}",
                page.not_listed
            );
            ensure!(
                cursor.is_none() || !page.items.is_empty(),
                "empty continuation page"
            );
            for w in page.items {
                ensure!(
                    w.sandbox == "host"
                        && w.workspace.starts_with("host:")
                        && w.workspace.len() > 5
                        && names.insert(w.workspace.clone())
                        && w.project
                            .split_once('/')
                            .is_some_and(|(s, p)| !s.is_empty() && !p.is_empty())
                        && !w.branch.is_empty()
                        && Path::new(&w.path).is_absolute(),
                    "invalid or duplicate host workspace {}",
                    w.workspace
                );
                rows.push(w);
            }
            match page.next_cursor {
                Value::Null => return Ok(rows),
                Value::String(c)
                    if !c.trim().is_empty() && !rows.is_empty() && cursors.insert(c.clone()) =>
                {
                    cursor = Some(c)
                }
                _ => bail!("invalid or repeated workspace list cursor"),
            }
        }
    }
    pub fn sandbox(&self) -> Result<Sandbox> {
        let s = self.query::<Sandbox>(&["sandbox", "get", "host"])?.0;
        ensure!(s.sandbox == "host", "unexpected sandbox");
        Ok(s)
    }
    pub fn doctor(&self, ws: &str) -> Result<String> {
        let (v, _) = self.query::<Value>(&["workspace", "doctor", ws])?;
        Ok(v["status"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("missing workspace doctor status")?
            .into())
    }
    pub fn compact(&self, store: &str) -> Result<Compact> {
        Ok(self.query(&["store", "compact", store])?.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refusal_codes_and_hints() {
        let parse = |s| Refusal::parse(s, &["workspace", "unmount"]);
        assert!(parse(r#"{"error":"Busy","detail":{"phase":"unmount:kernel"}}"#).busy());
        assert!(!parse(r#"{"error":"Busy","detail":{"phase":"mount:ending"}}"#).busy());
        assert!(parse("{\"done\":0}\n{\"error\":\"Conflict\"}").retryable());
        assert!(parse(r#"{"error":"InUse"}"#).retryable());
        let cap = parse(r#"{"error":"Capacity"}"#);
        for platform in ["linux", "macos"] {
            assert!(cap
                .hint(platform)
                .contains(&format!("{platform}-host --workspaces 64")))
        }
        assert!(
            parse(r#"{"error":"Unavailable","message":"no LayerFS daemon at /bin"}"#)
                .hint("linux")
                .contains("LAYERFS_BUILD")
        );
        assert_eq!(parse("not json").code, "Unknown");
        assert_eq!(parse("{bad").code, "ParseError");
    }
}
