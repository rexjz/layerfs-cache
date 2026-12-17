use crate::{pretty, variable};
use std::{env, iter::Peekable, path::PathBuf, time::Duration};

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Default)]
pub struct Options {
    pub command: String,
    pub path: PathBuf,
    pub config: PathBuf,
    pub state: PathBuf,
    pub json: bool,
    pub dir: String,
    pub force: bool,
    pub fix: bool,
    pub compact: bool,
    pub store: String,
    pub timeout: Duration,
    version: bool,
}

struct Flag(&'static str, &'static str, &'static str, &'static str);
const FLAGS: &[Flag] = &[
    Flag(
        "gc",
        "compact",
        "",
        "compact store after waiting for host daemon idle exit",
    ),
    Flag("*", "config", " string", "path to config.toml"),
    Flag(
        "sync",
        "dir",
        " string",
        "sync only a specific relative path",
    ),
    Flag(
        "doctor",
        "fix",
        "",
        "safely clean up stale/orphaned mounts and state entries",
    ),
    Flag(
        "sync",
        "force",
        "",
        "force sync even when lockfile hash is unchanged",
    ),
    Flag("*", "json", "", "emit structured JSON output"),
    Flag("*", "state", " string", "path to state.json"),
    Flag(
        "gc",
        "store",
        " string",
        "store name to compact (defaults to config default_store)",
    ),
    Flag(
        "gc",
        "timeout",
        " duration",
        "max time to wait for 60s daemon idle grace before compacting (default 1m15s)",
    ),
    Flag("", "version", "", ""),
    Flag("", "v", "", ""),
];

fn flags(cmd: &str) -> impl Iterator<Item = &'static Flag> + '_ {
    FLAGS.iter().filter(move |f| f.0 == "*" || f.0 == cmd)
}

fn usage(cmd: &str) {
    if cmd.is_empty() {
        eprint!(include_str!("usage.txt"), VERSION);
        return;
    }
    eprintln!("Usage of {cmd}:");
    for Flag(_, key, kind, help) in flags(cmd) {
        eprintln!("  -{key}{kind}\n    \t{help}")
    }
}

// Keep the original flag grammar, including -long, boolean assignments,
// and ending option parsing at the first positional argument in each scope.
fn parse_flags(
    opts: &mut Options,
    args: &mut Peekable<impl Iterator<Item = String>>,
) -> Result<bool, String> {
    while args.peek().is_some_and(|a| a.starts_with('-') && a != "-") {
        let arg = args.next().unwrap();
        if arg == "--" {
            break;
        }
        let flag = arg.strip_prefix("--").unwrap_or(&arg[1..]);
        if flag.starts_with(['-', '=']) {
            return Err(format!("bad flag syntax: {arg}"));
        }
        let (name, value) = flag
            .split_once('=')
            .map_or((flag, None), |(n, v)| (n, Some(v)));
        if matches!(name, "h" | "help") {
            return Ok(false);
        }
        let Some(def) = flags(&opts.command).find(|f| f.1 == name) else {
            return Err(format!("flag provided but not defined: -{name}"));
        };
        if def.2.is_empty() {
            let val = match value.unwrap_or("true") {
                "1" | "t" | "T" | "true" | "TRUE" | "True" => true,
                "0" | "f" | "F" | "false" | "FALSE" | "False" => false,
                v => {
                    return Err(format!(
                        "invalid boolean value {v:?} for -{name}: parse error"
                    ))
                }
            };
            match name {
                "v" | "version" => opts.version = val,
                "json" => opts.json = val,
                "force" => opts.force = val,
                "fix" => opts.fix = val,
                "compact" => opts.compact = val,
                _ => unreachable!(),
            }
        } else {
            let val = value
                .map(String::from)
                .or_else(|| args.next())
                .ok_or_else(|| format!("flag needs an argument: -{name}"))?;
            match name {
                "config" => opts.config = val.into(),
                "state" => opts.state = val.into(),
                "store" => opts.store = val,
                "dir" => opts.dir = val,
                "timeout" => {
                    opts.timeout = timeout(&val).ok_or_else(|| {
                        format!("invalid value {val:?} for flag -timeout: parse error")
                    })?
                }
                _ => unreachable!(),
            }
        }
    }
    Ok(true)
}

fn timeout(val: &str) -> Option<Duration> {
    let unsigned = val.strip_prefix(['+', '-']).unwrap_or(val);
    if unsigned != "0"
        && (!unsigned.ends_with(['s', 'm', 'h'])
            || unsigned.contains(|c: char| !c.is_ascii_digit() && !".numshµμ".contains(c)))
    {
        return None;
    }
    let d = humantime::parse_duration(&unsigned.replace('μ', "µ")).ok()?;
    if d.as_nanos() > i64::MAX as u128 {
        return None;
    }
    Some(if val.starts_with('-') {
        Duration::ZERO
    } else {
        d
    })
}

pub fn parse() -> Result<Option<Options>, ()> {
    let mut opts = Options {
        timeout: Duration::from_secs(75),
        ..Default::default()
    };
    let mut args = env::args().skip(1).peekable();
    loop {
        match parse_flags(&mut opts, &mut args) {
            Ok(true) => (),
            Ok(false) => {
                usage(&opts.command);
                return Ok(None);
            }
            Err(e) => {
                eprintln!("{e}");
                usage(&opts.command);
                if !opts.command.is_empty() {
                    eprintln!("layerfs-cache {}: {e}", opts.command)
                }
                return Err(());
            }
        }
        if !opts.command.is_empty() {
            break;
        }
        opts.command = if opts.version {
            "version".into()
        } else {
            args.next().ok_or_else(|| usage(""))?
        };
        match opts.command.as_str() {
            "help" | "-h" | "--help" => {
                usage("");
                return Ok(None);
            }
            "version" => {
                if opts.json {
                    pretty(serde_json::json!({"version":VERSION}))
                } else {
                    println!("layerfs-cache {VERSION}")
                }
                return Ok(None);
            }
            "mount" | "unmount" if variable("LAYERFS_CACHE_DISABLE").as_deref() == Some("1") => {
                return Ok(None)
            }
            "init" | "mount" | "unmount" | "sync" | "doctor" | "gc" => (),
            cmd => {
                eprintln!("layerfs-cache: unknown command {cmd:?}");
                usage("");
                return Err(());
            }
        }
    }
    let home = PathBuf::from(variable("HOME").unwrap_or_default());
    if opts.config.as_os_str().is_empty() {
        opts.config = variable("LAYERFS_CACHE_CONFIG").map_or_else(
            || home.join(".config/layerfs-cache/config.toml"),
            PathBuf::from,
        );
    }
    if opts.state.as_os_str().is_empty() {
        opts.state = variable("LAYERFS_CACHE_STATE").map_or_else(
            || home.join(".local/state/layerfs-cache/state.json"),
            PathBuf::from,
        );
    }
    let wt = matches!(opts.command.as_str(), "mount" | "unmount");
    opts.path = args
        .next()
        .or_else(|| {
            if wt {
                variable("ORCA_WORKTREE_PATH")
            } else {
                None
            }
        })
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| ".".into())
        .into();
    Ok(Some(opts))
}
