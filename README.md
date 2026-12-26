# Infinite Forest

Git worktrees for people and coding agents. Give a task its own checkout, find
it from any Git client, and keep the work when a session finishes.

The `inforest` CLI creates ordinary linked worktrees. Your editor, agent host
and other tools can see them through `git worktree list`. It works offline
without a service, editor plugin or agent host.

## Install

On macOS or Linux, use Git 2.37 or newer. With Homebrew:

```sh
brew install ch55secake/tap/inforest
```

Alternatively, download the `darwin` or `linux` archive for your CPU
(`arm64` or `amd64`) from [GitHub Releases](https://github.com/ch55secake/infinite-forest/releases).
Verify it against `checksums.txt`, extract `inforest` and put it on your `PATH`.

To build from this source checkout with stable Rust:

```sh
cargo install --locked --path .
inforest --help
```

With Nix, `nix develop` provides the build tools. Run `nix develop -c make check`
for formatting, Clippy and the integration tests.

## Give a task a checkout

Run from the main checkout or any linked worktree. Use `-C /path/to/repo`
to select one explicitly.

```sh
inforest list
path=$(inforest acquire feature/test --session agent-a)
git -C "$path" status
git worktree list
```

`acquire` prints the absolute path on stdout and `inforest release <assignment>`
on stderr. Work in that path. When the writer has stopped, run the
printed command from any checkout of the same repository.

- An existing local branch keeps its tip. A new branch starts at the calling
  checkout's `HEAD` unless you specify a revision with `--base`.
- New checkouts go under `~/.forest/worktrees`. Set `FOREST_WORKTREE_ROOT` or
  pass `--root "/path/with spaces"` to choose a directory outside the
  repository's checkouts. Discovery and reuse follow Git, regardless of root.
- Use a unique session ID per writer (`--session` or `FOREST_SESSION`).
  Retry with the same branch, session and base to recover the assignment.
  A competing writer needs a separate branch or must wait for release.
- Release keeps the registration, branch, edits, untracked and ignored files.
  A later acquisition can reuse that checkout **with its local changes**.
  Check `git status` before starting. A previous assignment ID cannot release
  the new one.

Coordination is advisory. `inforest` serializes writers through a lock in the
common Git directory and stores the assignment in the linked worktree's Git
administrative directory. Other Git clients can still edit or switch branches.
`inforest` lists external checkouts but never adopts them automatically. It refuses
to acquire locked or missing checkouts. If the branch or checkout identity
changes, inspect the live Git registration before retrying.

## Keep checkouts ready

Prepare worktrees before a burst of assignments. Run from a full checkout:

```sh
inforest prewarm --count 2
inforest list
path=$(inforest acquire feature/next --session agent-b)
```

`prewarm` tops up the pool to the requested count (default two) at `HEAD`.
Use `--base origin/main` to prepare another revision. Add `--watch` to keep
the command running in the foreground and refill every five seconds. Stop
with Ctrl-C. `--json --watch` prints one object per change.

The pool consists of ordinary detached Git worktrees. A full `acquire`
automatically takes a clean slot under the same `--root` at the exact starting
commit. If none matches, it creates a checkout as usual. `--sparse`,
`--no-copy-on-write` and incoming handoffs bypass the pool. Use `acquire --warm`
to clone Cargo caches at assignment time.

The limit is eight slots per repository and root, including skipped slots.
Locked, edited or out-of-date slots are left alone. Inspect skipped paths
with Git; remove an unused clean slot with `git worktree remove <path>`.
Once assigned, a checkout stays with its branch on release.

## Start small

Linked worktrees already share Git history. New checkouts also use
**copy-on-write** automatically on APFS and Linux filesystems that support
reflinks, such as Btrfs and reflink-enabled XFS. Keep `--root` on the same
volume as the repository. `inforest` looks for the registered checkout with
the most matching files, preferring the caller on ties. Matching tracked
files share disk blocks until edited. Each checkout is independently writable.

Git writes files that can't be shared. Local edits and untracked files stay
in their original checkout. Build output requires `--warm`. Use `--no-copy-on-write`
to have Git write every file. Reusing a checkout keeps its existing files.

Combine this with `--sparse` to skip entire directories. Git applies the
selection **before** writing any tracked files and uses a sparse index:

```sh
export FOREST_SESSION=docs-42
path=$(inforest acquire docs/update --sparse docs)
git -C "$path" status
inforest list
inforest storage docs/update
```

- `--sparse` alone starts with just root files. Discover directories with
  `git -C "$path" ls-tree -d --name-only HEAD`.
- Repeat the flag for more directories, e.g. `--sparse src --sparse "web app"`.
  Paths are relative to the repository root. Git's cone mode also includes
  files directly in each parent directory, including the root.
- Omit the flag for Git's normal checkout behavior. Git can inherit the
  calling worktree's sparse selection. `list` shows the live selection.

Use the assignment ID printed on stderr to grow the checkout in place:

```sh
assignment=dc6de437-a372-45f6-bbdb-4bd3ba916def  # replace with your ID
inforest expand "$assignment" src tests
inforest expand "$assignment" --all
inforest release "$assignment"
```

`expand` checks for local data in excluded tracked directories first, since
Git can remove ignored files when reapplying sparse rules. Inspect any path
it reports. Release and reuse preserve the selection. If an existing checkout
excludes a requested directory, acquire it without `--sparse`, then expand it.

## Review without a checkout

Read committed content directly from Git. Local edits do not affect the result.

```sh
inforest review origin/main                       # list files
inforest review origin/main --file src/main.rs    # UTF-8 contents
inforest review HEAD --base origin/main           # diff between commits
```

## Reuse dependencies and Cargo caches

Run `eval "$(inforest cache)"` in a POSIX shell to use per-machine Cargo,
pnpm, npm, uv and pip stores across checkouts. Existing cache paths take
precedence. Defaults are `~/.cargo` and subdirectories of `~/.forest/cache`
(`FOREST_CACHE_ROOT`). Each checkout keeps its own build and install directories.
Use `inforest --json cache` to get the environment as a map.

To start from a trusted local Cargo build, run this **from the built checkout**:

```sh
inforest acquire feature/next --session agent-b --warm
```

For clean full checkouts at the same commit with a tracked `Cargo.lock`,
ignored `target/` and matching `rustc -vV`, `--warm` clones compiler outputs,
fingerprints and incremental data under `target/debug`. This can include
executable code. Cargo checks freshness on the next build. The command
reports a cold checkout if the cache is busy, unavailable or incompatible.
Builds on a remote builder can supply a cache on that machine only.

## See what takes up space

`inforest storage` scans all registered worktrees. Pass a branch name to scan
just one. The report counts files and symlinks on disk, excluding Git metadata
and nested repositories. It separates tracked and untracked files, estimated
Cargo caches and artifacts, and other ignored files. It never removes files.

`--json` reports `files`, `logical_bytes`, `allocated_bytes` and `private_bytes`
per category. The private count excludes shared file data on APFS and supported
Linux filesystems. It is `null` when the filesystem can't establish it.
Hard links count once per checkout and once across the combined `total`.
Allocated blocks may be shared by copy-on-write clones, so they don't tell
you how much space deleting a file would free. Unavailable checkouts have
`usage: null` and an `error`. See the [measurement details](docs/design.md#storage-report).

For repeated scans, use `inforest storage --incremental` or
`inforest optimize --preview --incremental`. These commands reuse private-byte
estimates for unchanged files for up to 60 seconds. `reused_files` shows how
many estimates came from the cache. File lists, Git classifications, allocated
sizes, free space and Cargo locks are always checked live.

Editing another clone can change a file's private bytes without changing its
metadata. Use `inforest storage --refresh` to replace the cached estimates
immediately. Plain `storage` and `optimize` bypass the cache.

## Monitor machines and move a task

Each repository can have its own SSH destinations and storage limits. On
each machine put its settings in `infinite-forest-hosts.json` under the
directory printed by `git rev-parse --path-format=absolute --git-common-dir`.
All settings are optional. Use SSH aliases, absolute remote paths and the
same `inforest` version on each host's noninteractive `PATH`.

```json
{
  "budget_gib": 100,
  "min_free_gib": 25,
  "hosts": {
    "aegis": {"repository": "/home/me/project", "root": "/home/me/tasks"}
  }
}
```

```sh
inforest list --all-hosts
inforest storage --all-hosts
inforest optimize --preview --all-hosts
inforest optimize --preview --min-free-gib 30 --budget-gib 80
```

`storage` flags volumes over the allocated workspace budget or below the
free-space limit. `optimize` ranks idle, managed Cargo caches for review.
It never deletes files. Unreachable machines report an error alongside the
other results. Limits apply per volume on each machine.

Stop editing before handing off an assigned branch:

```sh
inforest move feature/test --host aegis --assignment "$assignment"
```

The destination needs a clone with shared history and a free branch name.
This sends local commits, staged and unstaged changes, and **all nonignored
untracked files** via SSH. Ignored caches stay local. Clean sparse checkouts
keep their selection; expand modified ones first. Resolve conflicts, submodules
or special index entries before moving. Git filters apply as on checkout.

Use the returned path and assignment on the destination. The original files
stay in place. The local assignment ends after verification. If the connection
drops, retry the identical command before editing either copy.

## JSON for scripts

```sh
inforest --json acquire feature/test --session agent-a
```

```json
{
  "path": "/home/me/.forest/worktrees/feature_test-52a7b903c82c",
  "branch": "feature/test",
  "head": "f2c26ce937723a59328d88789e3a7cc18c27a2ad",
  "assignment": "dc6de437-a372-45f6-bbdb-4bd3ba916def",
  "created": true,
  "cloned": {"files": 42, "logical_bytes": 1048576, "source": "/home/me/project"},
  "checkout": {"mode": "full"}
}
```

`created` describes the checkout, not the branch. `cloned` counts files and
their logical size cloned during this call, not physical space saved. Both
counts are zero on reuse or when no files could be shared. On new and pooled
checkouts, `--warm` adds `warm.cloned` with separate cache counts or
`warm.cold` with the reason.
A pool hit reports `prewarmed: true` and `created: false`. `prewarm` returns
the revision, requested and created counts, and `ready` and `unavailable`
paths. `list` marks pool members with `pooled: true`.

`inforest --json list` returns
`worktrees` with `path`, `branch` (short local name or `null`), `head`,
`primary`, `bare`, `locked`, `missing`, `prunable`, `managed`, `session` and
`checkout`. A sparse checkout reports e.g. `{"mode":"sparse","directories":["docs"]}`.
Custom patterns report `{"mode":"patterns"}`; unavailable selections are `null`.
`inforest --json release <assignment>` returns `path` and `branch`. Operation
failures exit nonzero and write `{"error":"…"}` to stderr.

## MCP over stdio

Configure your agent to launch one `inforest` process per repository. For
clients using `mcpServers`:

```json
{
  "mcpServers": {
    "inforest": {
      "command": "inforest",
      "args": ["-C", "/absolute/path/to/repo", "mcp"]
    }
  }
}
```

1. Call `inspect` with `{}` to see the same inventory as `list`.
2. Call `acquire` with `{"branch":"feature/test","session":"agent-a","sparse":["src"]}`.
   Use `"sparse":[]` for root files only or omit `sparse` for Git's default.
   Optionally supply `base` or disable cloning with `"no_copy_on_write":true`.
   Save `structuredContent.assignment` and use
   `structuredContent.path` as the agent's working directory.
3. Call `expand` with `{"assignment":"<saved ID>","directories":["tests"]}`
   to add directories, or replace `directories` with `"all":true` for everything.
4. Call `storage` with `{"branch":"feature/test"}` to measure the checkout.
5. Call `release` with `{"assignment":"<saved ID>"}` when finished.

Call `prewarm` with `{}` or `{"count":2,"base":"origin/main"}` to top up
the local pool once. `inspect`, `storage` and `optimize` accept
`"all_hosts":true`. Both storage tools accept `"incremental":true`;
`storage` also accepts `"refresh":true` instead. `acquire` accepts
`"warm":true`. Use `cache` with `{}`, `review` with a `revision` and
optional `file` or `base`, or `move_worktree` with `branch`, `assignment` and `host`.

Tool failures set `isError` and return `structuredContent.error`. Disconnecting
does not release an assignment. Retry `acquire` with the original arguments
through MCP or the CLI to resume.

See the [design and roadmap](docs/design.md).
