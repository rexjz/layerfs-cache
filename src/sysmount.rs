use anyhow::Result;
use std::{collections::BTreeMap, path::PathBuf};

#[cfg(target_os = "linux")]
pub mod holders;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Source {
    pub kind: String,
    pub source: String,
    pub instance: String,
}
pub type Mounts = BTreeMap<PathBuf, Source>;

#[cfg(any(target_os = "linux", test))]
fn unescape(raw: &str) -> PathBuf {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};
    let mut out = Vec::new();
    let mut bytes = raw.as_bytes();
    while let Some((&b, tail)) = bytes.split_first() {
        if b == b'\\' && tail.len() >= 3 {
            if let Some(n) = std::str::from_utf8(&tail[..3])
                .ok()
                .and_then(|s| u8::from_str_radix(s, 8).ok())
            {
                out.push(n);
                bytes = &tail[3..];
                continue;
            }
        }
        out.push(b);
        bytes = tail;
    }
    OsString::from_vec(out).into()
}

#[cfg(any(target_os = "linux", test))]
fn linux(data: &str) -> Mounts {
    data.lines()
        .filter_map(|line| {
            let (left, right) = line.split_once(" - ")?;
            let mp = unescape(left.split_whitespace().nth(4)?);
            let mut fields = right.split_whitespace();
            Some((
                mp,
                Source {
                    kind: fields.next()?.into(),
                    source: fields.next()?.into(),
                    instance: left
                        .split_whitespace()
                        .take(4)
                        .enumerate()
                        .filter(|(i, _)| *i != 1)
                        .map(|(_, s)| s)
                        .collect::<Vec<_>>()
                        .join(" "),
                },
            ))
        })
        .fold(Mounts::new(), |mut table, (p, src)| {
            table
                .entry(p)
                .and_modify(|s| s.kind = "stacked".into())
                .or_insert(src);
            table
        })
}

#[cfg(any(target_os = "macos", test))]
fn darwin(data: &str) -> Mounts {
    data.lines()
        .filter_map(|line| {
            let (src, rest) = line.trim().strip_suffix(')')?.split_once(" on ")?;
            let (mp, options) = rest.rsplit_once(" (")?;
            Some((
                mp.into(),
                Source {
                    kind: options.split(',').next()?.trim().into(),
                    source: src.into(),
                    instance: String::new(),
                },
            ))
        })
        .fold(Mounts::new(), |mut table, (p, src)| {
            table
                .entry(p)
                .and_modify(|s| s.kind = "stacked".into())
                .or_insert(src);
            table
        })
}

#[cfg(target_os = "linux")]
pub fn mounts() -> Result<Mounts> {
    Ok(linux(&String::from_utf8_lossy(&std::fs::read(
        "/proc/self/mountinfo",
    )?)))
}
#[cfg(target_os = "macos")]
pub fn mounts() -> Result<Mounts> {
    let out = std::process::Command::new("mount").output()?;
    anyhow::ensure!(out.status.success(), "mount failed: {}", out.status);
    Ok(darwin(&String::from_utf8_lossy(&out.stdout)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    #[test]
    fn mount_tables() {
        let mounts = linux(
            "bad record\n6579 30 0:133 / /tmp/my\\040app/nm rw shared:1100 - fuse layerfs rw",
        );
        assert_eq!(
            mounts[Path::new("/tmp/my app/nm")],
            Source {
                kind: "fuse".into(),
                source: "layerfs".into(),
                instance: "6579 0:133 /".into()
            }
        );
        let mounts = darwin("127.0.0.1:/export/wt on /Users/dev/my app/nm (nfs, nodev, nosuid)");
        assert_eq!(
            mounts[Path::new("/Users/dev/my app/nm")],
            Source {
                kind: "nfs".into(),
                source: "127.0.0.1:/export/wt".into(),
                instance: String::new()
            }
        );
    }
}
