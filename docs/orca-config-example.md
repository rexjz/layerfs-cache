# Orca configuration example

This example gives each Orca worktree a copy-on-write Cargo `target` directory. The primary checkout stays on native disk, and worktree source files and `.git` are never mounted. See the [README](../README.md) for installation, requirements, commands, and recovery details.

Run everything on the machine where the worktrees and hooks execute. Linux requires FUSE and the matching LayerFS host daemon. These are Bash hooks for Linux/macOS, not Windows `.cmd` hooks. Only manage rebuildable artifacts: archive discards changes inside the mounted directory.

## 1. Choose one environment

Install `layerfs-cache`, `layerfs`, and its matching daemon first. This example assumes the cache binary is in `$HOME/.cargo/bin` and LayerFS is in `$HOME/.local/bin`; adjust those locations if needed. A Linux daemon belongs in the corresponding `bundle/linux-<arch>` layout described in the README.

Create the following **local, untracked** file at `$HOME/.config/layerfs-cache/app-env.sh`. The `app` namespace must be unique to this project; use that same namespace in every step below. Do not overwrite a namespace already used by live mounts.

```bash
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"
export LAYERFS_BIN="$HOME/.local/bin/layerfs"
export LAYERFS_CACHE_CONFIG="$HOME/.config/layerfs-cache/app.toml"
export LAYERFS_CACHE_STATE="$HOME/.local/state/layerfs-cache/app/state.json"
export LAYERFS_ROOT="$HOME/.local/share/layerfs-cache/app/layerfs"
export LAYERFS_CALLER="orca-cache-app"
# Set LAYERFS_BUILD here too if your LayerFS installation requires it.
```

Create its parent directory before saving the file, then load it in the terminal used for initialization:

```bash
mkdir -p "$HOME/.config/layerfs-cache"
# Save app-env.sh above, then:
. "$HOME/.config/layerfs-cache/app-env.sh"
mkdir -p "$(dirname "$LAYERFS_CACHE_STATE")" "$LAYERFS_ROOT"
command -v layerfs-cache
test -x "$LAYERFS_BIN"
layerfs-cache --version
```

Config, state, and `LAYERFS_ROOT` are three separate locations. The actual LayerFS home is `$LAYERFS_ROOT/home`. Setup, archive, initialization, sync, doctor, and gc must use this same environment. `LAYERFS_HOME` is not a substitute for `LAYERFS_ROOT`. Do not point a test at your normal root, and do not change these paths while mounts are active. The env file is sourced as shell code, so only load a file you trust.

## 2. Configure the primary checkout

In your primary checkout, run `pwd -P` and use that canonical absolute path in both TOML table names below. Replace `/absolute/path/to/app` before saving this as `$LAYERFS_CACHE_CONFIG`. TOML does not expand `$HOME`, `~`, or other shell expressions. Choose a unique LayerFS project name if several repositories share a root.

```toml
caller = "orca-cache-app"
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

The example deliberately exposes operational mount failures and leaves holder processes for you to stop. The built-in defaults for `fallback_on_error` and `stop_holders_on_unmount` are both `true`; setting the latter to `true` allows explicit Linux unmount to SIGTERM detected current-user holders and respawning worktree supervisors. It does not guarantee that every busy mount can be released.

Build the primary checkout's target directory before import. Stop other build processes while importing. Keep `target/` gitignored and do not track files inside it.

```bash
. "$HOME/.config/layerfs-cache/app-env.sh"
app_repo="/absolute/path/to/app" # Replace with the same canonical path as TOML.
(
  cd "$app_repo"
  cargo build --locked --target-dir target
)
layerfs-cache --json init "$app_repo"
layerfs-cache --json doctor
```

`init` requires a non-empty source directory and writes freshness metadata into the TOML. Keep that file writable; comments and formatting may change. Run initialization once for a new configured project, then use `sync` after subsequent changes. If your application normally sets `CARGO_TARGET_DIR` outside the checkout, align its build configuration with the `target` mount or choose the correct repository-relative mount path.

## 3. Add the complete Orca hooks

Save this `orca.yaml` at the application repository root. Merge it with existing hooks instead of removing unrelated setup steps. Commit shared YAML if your team should use it; the local environment and TOML above remain outside Git. A fresh worktree needs to contain the YAML at its selected revision.

```yaml
setupAgentStartupPolicy: wait-for-setup

scripts:
  setup: |
    set -eu
    . "$HOME/.config/layerfs-cache/app-env.sh"
    : "${ORCA_ROOT_PATH:?Orca must provide the primary checkout path}"
    : "${ORCA_WORKTREE_PATH:?Orca must provide the worktree path}"
    test -r "$LAYERFS_CACHE_CONFIG"
    layerfs-cache --json mount "$ORCA_WORKTREE_PATH"
  archive: |
    set -eu
    . "$HOME/.config/layerfs-cache/app-env.sh"
    : "${ORCA_WORKTREE_PATH:?Orca must provide the worktree path}"
    layerfs-cache unmount "$ORCA_WORKTREE_PATH"
```

The setup hook runs after Git prepares the worktree. `ORCA_ROOT_PATH` identifies the primary checkout; `ORCA_WORKTREE_PATH` identifies the new worktree. Archive runs before normal removal when hooks are enabled. Keep unmount errors visible so you can resolve them before removing the worktree.

`wait-for-setup` orders agent startup after successful setup; it does not enable a disabled setup hook. In Orca's project/repository settings, ensure setup is enabled and the command source selects **orca.yaml only**. A local hook can otherwise take precedence. Do not choose **Run both** if it would invoke the same mount/unmount twice. Hook trust/approval and skipping policies remain Orca settings; these are not bypassed by YAML.

Successful setup still does not prove a mount exists. The cache CLI deliberately skips the primary checkout, unconfigured repositories, symlink targets, and non-empty targets. Inspect its JSON (`mounted` or `skipped`), then verify the actual mount as below. A missing config is normally also a silent mount skip; `test -r` makes it visible in this setup script.

## Alternative: project-local hook settings

If this is a personal integration, leave `orca.yaml` unchanged. In Orca's settings for this repository/project, paste the complete contents of the YAML `setup` block into the local setup script and the complete `archive` block into the local archive script, without YAML indentation or `setup:`/`archive:` keys. Select **Local only** for the command source, enable setup, and set agent startup to **wait-for-setup** (the UI may label it as waiting for setup).

Use the same `app-env.sh` and TOML. Local settings avoid asking teammates to create your environment file. They do not follow a clone to another machine. Command-source settings control scripts; they do not disable shared directories. See the [Orca configuration reference](https://github.com/stablyai/orca/blob/main/docs/site/content/docs/model/orca-yaml.mdx) for current selection rules and platform details.

## 4. Verify before relying on it

Create one disposable worktree through Orca with setup enabled. After setup completes, use its actual path in this terminal check:

```bash
. "$HOME/.config/layerfs-cache/app-env.sh"
app_worktree="/absolute/path/to/new-worktree" # Replace with the actual worktree.
layerfs-cache --json doctor
git -C "$app_worktree" status --short
# Linux: confirm that target itself is a mountpoint.
mountpoint "$app_worktree/target"
```

Expect `ok: true`, no identity issues, and a mount at the configured target. `doctor` alone cannot prove that an entirely untracked expected mount was created. On macOS inspect `mount` for the exact path instead of using the Linux `mountpoint` command.

To verify copy-on-write behavior, create a uniquely named disposable file in the worktree's `target` and confirm it does not appear in the primary checkout or a second worktree. Run the application's build/tests there. Absolute compiler paths and toolchain differences can still cause rebuilding.

Stop worktree builds, dev servers, and watchers before archiving it through Orca. Then rerun `doctor` in the same environment and confirm the mount is gone. Source changes remain ordinary Git changes subject to Orca's normal removal safeguards; changes inside the cache mount are discarded.

For a terminal-only lifecycle check, use `git worktree add` in a disposable test repository, set `ORCA_ROOT_PATH` and `ORCA_WORKTREE_PATH` to the primary and worktree paths, and run the exact setup and archive script bodies through Bash. This verifies hook behavior but does not exercise Orca's UI or trust settings. The repository's opt-in Linux tests exercise this sequence with isolated fixtures.

## Updating the base

Build or update dependencies in the primary checkout, then refresh in the same environment:

```bash
. "$HOME/.config/layerfs-cache/app-env.sh"
layerfs-cache sync --dir target --force "/absolute/path/to/app"
```

`--force` here bypasses freshness detection; it never requests forced unmount. Existing worktrees retain their current snapshots and overlays. A newly mounted worktree sees the refreshed base. Automatic `on-stale` refresh uses lockfile hashes and shallow directory metadata, so it can miss deep changes. A busy Cargo lock can make it reuse the old base. Use explicit checksum sync with writers stopped when you need a full comparison.

For Node, install dependencies in the primary checkout, replace `path` with `node_modules`, `project` with a unique value such as `deps/app-node-modules`, and `lockfile` with the real lockfile name (`pnpm-lock.yaml`, for example). Keep `on_lockfile_drift = "warn"` initially. Optional `auto_update` plus `update_cmd = "pnpm install --prefer-offline"` executes a trusted shell command in the worktree and can require network access. Ensure any symlink targets outside `node_modules` exist separately; importing a cache is not a hermetic dependency installation.

## Shared-directory conflicts

Remove every LayerFS-managed path from Orca's **local shared-directory settings** and from `worktree.sharedDirectories` in YAML. Do not also copy it using `worktree.include` or `.worktreeinclude`. An empty YAML list is not a way to clear independent local settings.

Orca sharing may create a symlink, while include rules may populate the target before setup. The cache tool skips a symlink or non-empty directory instead of overwriting it. Inspect `ls -ld` and the mount table, preserve any needed data, correct the sharing/include configuration, and retry in a fresh worktree. Unrelated included files such as `.env.local` can remain in your private workflow, but never place credentials in the shared cache snapshot.

## Troubleshooting and recovery

| Symptom | Check or next step |
| --- | --- |
| `layerfs-cache` or `layerfs` not found | Check PATH and `LAYERFS_BIN` inside the hook environment, not only an interactive terminal. |
| `Unavailable` / missing daemon | Check the matching CLI/daemon and Linux bundle layout or `LAYERFS_BUILD`. |
| Setup succeeds but target is not mounted | Read `mounted`/`skipped`; check canonical repository key, `ORCA_ROOT_PATH`, `LAYERFS_CACHE_DISABLE`, sharing rules, and whether setup actually ran. |
| `source dir` is missing or empty | Build/install dependencies in the primary checkout before `init`; align `CARGO_TARGET_DIR` if used. |
| `Busy` during archive | Stop holders/watchers, move your shell's working directory outside the mount, and retry ordinary `unmount`; use no Linux force or lazy detach. |
| Workspace identity mismatch, missing ID, or failed inspection | Keep config/state/root unchanged; inspect `doctor --json`. Do not delete state, switch roots, or remove a workspace by name to silence it. |
| Older LayerFS cannot recover a crashed mount | Use a compatible build with workspace-list instance IDs; preserve receipts until identity can be reconciled. See README recovery details. |
| `Capacity` at mount time | Release idle workspaces normally; inspect host capacity. A LayerFS capacity change may need the host to become idle before taking effect. |
| Sync interrupted after publication | Retry the same `sync`; check `recovered: true`, then sync again for newer data. Preserve the journal if provenance cannot be proved. |
| Compaction times out | Other workspaces or the host idle grace period can block it. Check `doctor`, wait for normal idleness, then retry `gc --compact`. |

For maintenance, source `app-env.sh` first and run `layerfs-cache --json doctor`. `doctor --fix` and `gc` only clean up resources whose ownership they can prove. The [README recovery procedure](../README.md#ownership-and-safe-recovery) explains the limits. `LAYERFS_CACHE_DISABLE=1` bypasses both hooks; it is not cleanup. Unset it before unmounting existing managed worktrees.
