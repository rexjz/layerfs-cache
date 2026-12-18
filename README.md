# layerfs-cache

Copy-on-write dependency directories for Git worktrees, powered by LayerFS host mounts. Keep source files and `.git` on the native filesystem while each worktree gets its own writable view of a shared dependency snapshot.

`layerfs-cache` imports a primary checkout's `target`, `node_modules`, or another disposable build directory into LayerFS, forks it for each worktree, and cleans up the mount when the worktree is archived. It can refresh the base without unmounting existing worktrees. Orca setup and archive hooks are one integration; the CLI also works with ordinary Git worktrees.

**[Orca configuration example](docs/orca-config-example.md)** includes complete hooks, matching TOML, initialization, verification, and troubleshooting.

## Requirements

- Rust 1.89 or newer and Cargo to build this tool.
- Git, Bash, and rsync 3.x on the host that runs the hooks. Python 3 is needed for the examples and opt-in lifecycle tests.
- A compatible LayerFS 2.0 CLI and matching host daemon, installed separately. This repository does not bundle LayerFS. See the [LayerFS project](https://github.com/Ephemeral-AI-Lab/layerfs).
- Linux: working FUSE access (`/dev/fuse`) and `fusermount3`. LayerFS expects its daemon at `<prefix>/bundle/linux-<arch>/layerfs-daemon` when the CLI is in `<prefix>/bin` or `<prefix>/release`, or under `$LAYERFS_BUILD/bundle/linux-<arch>/`. Merely placing both binaries in `bin` is insufficient.
- macOS: LayerFS host support uses loopback NFSv3; install `layerfs` and `layerfs-daemon` together. `writeback` is ignored there. The opt-in integration suite is Linux-only; macOS has not received equivalent end-to-end validation here.

Use trusted configuration and disposable dependency/build data. Worktree writes are discarded on unmount, not merged into the base. Do not put source files, credentials, or the Git directory inside a managed mount.

## Download a release

From [GitHub Releases](https://github.com/rexjz/layerfs-cache/releases), download `SHA256SUMS` and one `layerfs-cache-vX.Y.Z-<target>.tar.gz` from the same release. The archive contains only the CLI. Install LayerFS, its daemon, and the other [runtime requirements](#requirements) separately.

| Host | x86_64 | ARM64 |
| --- | --- | --- |
| Linux (glibc) | `x86_64-unknown-linux-gnu` | `aarch64-unknown-linux-gnu` |
| macOS | `x86_64-apple-darwin` | `aarch64-apple-darwin` |

In a fresh directory containing both downloads, adjust the example tag and target, then verify before extracting. Run this in Bash with `shasum` installed.

```bash
set -eo pipefail
tag=v1.0.0
target=aarch64-apple-darwin
archive="layerfs-cache-$tag-$target.tar.gz"
awk -v file="$archive" '$2 == file' SHA256SUMS | shasum -a 256 -c -
tar -xzf "$archive"
./layerfs-cache --version
mkdir -p "$HOME/.local/bin"
install -m 755 layerfs-cache "$HOME/.local/bin/layerfs-cache"
```

Add `$HOME/.local/bin` to the PATH used by your shell and hooks.

## Publishing a release

After committing matching versions in `Cargo.toml` and `Cargo.lock`, tag the intended commit with a new stable version and push just that tag. For example, for version `1.0.0`:

```bash
git tag -a v1.0.0 -m "Release v1.0.0"
git push origin refs/tags/v1.0.0
```

The [Release workflow](https://github.com/rexjz/layerfs-cache/actions/workflows/release.yml) accepts only new `vX.Y.Z` tags matching the package version. Branch pushes and prerelease tags do not publish. Each native runner tests and builds with `--locked`. Once all four succeed, the workflow publishes the archives and `SHA256SUMS` together on GitHub. If an upload fails, inspect any remaining draft before retrying. The workflow refuses to overwrite existing releases or drafts.

## Install from this repository

```bash
git clone https://github.com/rexjz/layerfs-cache.git
cd layerfs-cache
cargo install --locked --path .
export PATH="$HOME/.cargo/bin:$PATH"
layerfs-cache --version
```

Make both `layerfs-cache` and `layerfs` available in the hook process's PATH, or set `LAYERFS_BIN` to the absolute LayerFS CLI path. Installing this tool does not install LayerFS or configure an Orca project. The package is not published to crates.io.

## Try it in a temporary repository

After installing the prerequisites, run this Bash example. It creates its own config, state, LayerFS root, and Git repository; it does not use your existing LayerFS home. The small `target` directory stands in for an already-built Cargo target directory.

```bash
set -eu
demo="$(mktemp -d "${TMPDIR:-/tmp}/layerfs-cache-demo.XXXXXXXX")"
export LAYERFS_ROOT="$demo/layerfs"
export LAYERFS_CACHE_CONFIG="$demo/config.toml"
export LAYERFS_CACHE_STATE="$demo/state.json"
export LAYERFS_CALLER="cache-demo"
unset ORCA_ROOT_PATH ORCA_WORKTREE_PATH LAYERFS_CACHE_DISABLE

git init -q -b main "$demo/repo"
printf 'target/\n' > "$demo/repo/.gitignore"
printf 'native source\n' > "$demo/repo/source.txt"
mkdir -p "$demo/repo/target/debug"
printf 'base artifact\n' > "$demo/repo/target/debug/example.txt"
git -C "$demo/repo" add .gitignore source.txt
git -C "$demo/repo" -c user.name=Demo -c user.email=demo@example.invalid \
  commit -qm 'Create demo'

python3 -c 'import json, pathlib, sys; repo, config = sys.argv[1:]; pathlib.Path(config).write_text("fallback_on_error = false\nstop_holders_on_unmount = false\n[[repos." + json.dumps(str(pathlib.Path(repo).resolve())) + ".mounts]]\npath = \"target\"\nproject = \"deps/demo-target\"\nsync_compare = \"checksum\"\n")' \
  "$demo/repo" "$LAYERFS_CACHE_CONFIG"

layerfs-cache --json init "$demo/repo"
git -C "$demo/repo" worktree add -q -b demo "$demo/worktree"
layerfs-cache --json mount "$demo/worktree"
cat "$demo/worktree/target/debug/example.txt"
printf 'worktree change\n' > "$demo/worktree/target/debug/example.txt"
test "$(cat "$demo/repo/target/debug/example.txt")" = 'base artifact'
layerfs-cache --json doctor

layerfs-cache unmount "$demo/worktree"
git -C "$demo/repo" worktree remove "$demo/worktree"
layerfs-cache --json doctor
printf 'Demo data retained at %s\n' "$demo"
```

The first read should print `base artifact`, the native copy should stay unchanged, and both doctor reports should have `ok: true`. Keep the temporary directory if any command fails: inspect it before retrying cleanup. Do not recursively remove a directory while a mount or daemon still uses it. A LayerFS host daemon may remain alive for its idle grace period after the last unmount.

## Configuration

The default config is `~/.config/layerfs-cache/config.toml`; the default state is `~/.local/state/layerfs-cache/state.json`. `--config` and `--state` override `LAYERFS_CACHE_CONFIG` and `LAYERFS_CACHE_STATE`. A config filename ending in `.json` selects JSON with the same fields. Paths in TOML are literal: shell variables and `~` are not expanded.

Use the canonical absolute primary checkout path as the repository key. Mount paths must be relative directories inside the worktree. Replace `/absolute/path/to/app` below and build that checkout first:

```toml
caller = "orca-cache"
default_store = "deps"
fallback_on_error = false
stop_holders_on_unmount = false
auto_sync = "on-stale"

[repos."/absolute/path/to/app"]
slug = "app"

[[repos."/absolute/path/to/app".mounts]]
path = "target"
project = "deps/app-target"
lockfile = "Cargo.lock"
on_lockfile_drift = "warn"
sync_compare = "checksum"
writeback = true
```

Run `init` after the source directory exists and is non-empty. The tool writes `base_lockfile_hash`, `base_dir_fingerprint`, and `synced_at` back to the config, so it must be writable; comments and formatting may change. Use `sync` for subsequent refreshes.

| Setting | Behavior |
| --- | --- |
| `auto_sync` | `on-stale` by default; `off` disables automatic base refresh. Can be overridden per mount. |
| `fallback_on_error` | Defaults to `true`: mount errors can produce a warning and exit 0, or a refresh error can reuse the previous base. The examples use `false` to expose operational failures. |
| `stop_holders_on_unmount` | Defaults to `true`: explicit Linux unmount may send SIGTERM to current-user processes holding the mount, including detected respawning worktree supervisors. Examples use `false` so you stop those processes yourself. |
| `on_lockfile_drift` | `warn` (default), `ignore`, or `auto_update`. `auto_update` runs `update_cmd` through `/bin/bash -lc` in the worktree; only use trusted commands. |
| `sync_compare` | `size-only` (default) is faster but can miss same-size content changes; `checksum` compares contents when sync runs. |
| `writeback` | Enables LayerFS writeback on Linux when true; ignored on macOS. It does not publish worktree edits back to the base. |

`LAYERFS_ROOT` selects a LayerFS root whose home is `<root>/home`; it is separate from the cache config and state. Keep all three paths consistent across `init`, hooks, maintenance, and recovery. `LAYERFS_CALLER` overrides the config's `caller` (default `orca-cache`). `LAYERFS_BUILD` is inherited by LayerFS for daemon discovery. `LAYERFS_CACHE_DISABLE=1` skips mount **and unmount**; it does not detach existing mounts.

## Commands

Flags must precede positional paths. Use `layerfs-cache --help` or `layerfs-cache <command> --help` for flags.

| Command | Purpose |
| --- | --- |
| `init /path/to/repo` | Initialize storage and import sanitized dependency directories into LayerFS main. |
| `mount /path/to/worktree` | Refresh a stale base when enabled, fork it, and mount the configured directories. |
| `unmount /path/to/worktree` | Discard worktree overlays, remove owned branches, and remove empty mountpoints the tool created and still identifies. |
| `sync /path/to/repo` | Incrementally refresh base snapshots; existing worktrees keep their mounted snapshots. |
| `sync --dir target --force /path/to/repo` | Bypass the freshness check for one directory; does not force unmount. |
| `doctor --json` | Reconcile state, LayerFS inventory and host health, and OS mounts. Inspect `ok` and `issues`, even on exit 0. |
| `doctor --fix` | Attempt conservative cleanup of provably owned stale/orphaned resources. |
| `gc` | Clean up provably owned orphan resources. |
| `gc --compact --store deps --timeout 75s` | Also wait for host idleness and compact the selected store; live workspaces can prevent this. |
| `version` | Print the package version. |

Without a path, `mount` and `unmount` use `ORCA_WORKTREE_PATH` or the current directory; `init` and `sync` use the current directory. `mount` identifies the primary checkout using `ORCA_ROOT_PATH` or Git's common directory. Run `init` and `sync` against the primary checkout explicitly. Mounting the primary checkout is deliberately skipped.

Exit codes: **0** for success or a deliberate skip, **1** for an operational error, **2** for invalid arguments. Missing mount config, an unconfigured repository, a symlink target, or a non-empty target can be skipped even with `fallback_on_error = false`; a successful setup exit alone does not prove a mount exists. Check the mount JSON and `doctor`.

## Freshness and limits

Automatic refresh compares the primary checkout's lockfile hash and a shallow directory fingerprint (depth 1–2), with a timestamp fallback for older metadata. It is a heuristic, not a recursive content audit. Changes deep in a dependency tree can be missed. Use `sync --dir target --force` with `sync_compare = "checksum"` when a full comparison is needed.

Cooperating processes serialize refreshes per repository and directory. A busy shallow `.cargo-lock` makes automatic refresh skip copying and reuse the current base. This guard does not cover every build tool or every writer; stop writers before initial import or an explicit sync. JSON mount reports expose `auto_synced`, timing, waits, and skip reasons when applicable.

Imports omit special/device files and strip setuid, setgid, and sticky bits. Hardlink identity is not preserved by the rsync staging copy. This is a build-cache workflow, not a general filesystem backup. Compiler paths, toolchain versions, platform differences, and package-manager behavior can still trigger rebuilding; cache reuse and performance are workload-dependent.

## Ownership and safe recovery

State version 2 records the canonical LayerFS home, branch and workspace instance IDs, mount path, OS mount source, and available caller/timestamp information. Workspace commit and unmount mutations target `host:<workspace-id>` using the 64-character lowercase hexadecimal ID from the mount receipt. A failed mutation is not retried by name. Keep the state file; do not switch LayerFS roots or downgrade the cache binary while mounts are active.

The CLI reads every page of the host workspace inventory across callers. LayerFS builds with the workspace-list ID change in [upstream PR #1281](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1281) can retain IDs after daemon exit. On older builds, the live sandbox may supply a missing ID; if neither source can prove identity, automatic cleanup refuses it. Failed probes, incomplete inventories, duplicate IDs, changed sources, and legacy records can also require manual reconciliation. Compaction requires complete inventory.

1. Stop builds/watchers and retry `unmount` in the original environment. Linux unmount never adds `--force`; it may fail while a holder remains. On macOS the implementation can internally retry a busy unmount with LayerFS's force option; this is not a Linux recovery procedure.
2. Inspect `doctor --json`, then use `doctor --fix` only with the same config, state, caller, and LayerFS root. Only explicit `unmount` can signal Linux holders. Do not delete state to bypass an identity refusal.
3. Retry interrupted setup with `mount`, or clean it up with `unmount`. A retry retains and verifies the recorded resource identity.
4. Retry interrupted synchronization with `sync --dir <path> /path/to/repo`. The journal is checked before freshness. A completed publish is reconciled using the saved commit and, when needed, commit provenance; `recovered: true` reports recovery. Run sync again for newer changes. If main moved or ownership cannot be proved, preserve the journal and inspect the recorded home, branch, and workspace before any manual action.

Locks coordinate cache processes, not unrelated LayerFS clients or arbitrary filesystem changes. Avoid changing mount paths or branches externally during cleanup. When upgrading LayerFS, install a matching CLI/daemon pair and release affected mounts normally before replacing a running host daemon. A `Busy` result is a reason to inspect and wait, not to force-detach active worktrees.

## Development and tests

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked --release
```

The default suite runs 8 unit tests and 9 CLI tests with a stub LayerFS executable. Fourteen real Linux lifecycle tests are opt-in:

```bash
LAYERFS_BIN="$(command -v layerfs)" \
  cargo test --locked --test orca_lifecycle -- --ignored --test-threads=1
```

These require the matching daemon, FUSE, Python 3, rsync, Git, and a working Rust toolchain. They create separate temporary HOME, LayerFS root, config, state, repositories, and worktrees. Coverage includes copy-on-write isolation, live-base refresh, Cargo execution/rebuilds, busy holders, daemon crash recovery, interrupted operations, and workspace replacement races. They reproduce Orca's Git preparation and Bash hook sequence rather than driving the Orca UI. Failed cleanup retains its isolated fixture for inspection; never recursively delete one until its mounts and processes are gone.

No license has been selected for this repository.
