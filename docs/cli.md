# Using inforest

Run commands from any worktree. Use `-C` to select another repository,
for example `inforest -C /path/to/repo list`. Run `inforest --help` to list
commands or `inforest acquire --help` for the options on a single command.

## Branches and sessions

```sh
inforest list
inforest acquire fix/login --session alex --base origin/main
```

Use `--base` only when creating a branch. It defaults to the current `HEAD`.
An existing local branch keeps its tip. New worktrees go in `~/.forest/worktrees`.
To change that, set `FOREST_WORKTREE_ROOT` or pass `--root` with a directory
outside the repository's checkouts. `inforest` finds existing worktrees
through Git, even if you change the root.

The **session** is a name you choose for each writer. Pass `--session` or
set `FOREST_SESSION`. The **assignment** is the ID `inforest` returns for
that reservation. `acquire` prints the absolute path to stdout and the
release command, including the ID, to stderr.

- **Resume:** `inforest recover fix/login --session alex` returns the current
  path and release command, even if you forgot the original `--base`. It
  fails if the assignment ended or the checkout is unavailable. Repeating
  `acquire` with the original arguments can also start a new assignment.
- **Switch writers:** Stop editing and run the printed `inforest release`
  command. The next writer gets a new ID and the existing files, including
  uncommitted, untracked and ignored files. An old ID can't release a new
  assignment.
- **Work in parallel:** Use a separate branch and session for each writer.
  `inforest` rejects competing requests for a busy branch. Other Git clients
  can still edit files or switch branches.

`inforest list` includes external worktrees. `acquire` won't take over an
external, locked or missing checkout. If the branch or directory changed,
inspect `git worktree list` before retrying.

## Launch a command

```sh
inforest run fix/login -- codex
inforest run experiment -- bash
inforest run feature/ui --base origin/main -- opencode --standalone
```

`run` reserves the branch with a unique session, sets `FOREST_SESSION`
and `FOREST_ASSIGNMENT`, and runs the command directly in the checkout.
Use `--warm` to request Cargo cache cloning. The command owns the terminal,
stdout, stderr and exit code; put its arguments after `--` and omit the
global `--json`. A signal exit returns 128 plus the signal number.

The foreground process defines the lifetime. Use a foreground client that
waits for its work to finish. When it exits, even on error, the assignment
ends and the files stay. For persistent servers, use the agent adapter or
`acquire` instead.

If the launcher dies, use `list` and `recover` to find the assignment. Once
the old writer has stopped, `inforest run fix/login --resume <assignment> -- codex`
can take over that exact assignment. It also works with an explicit `acquire`.
An unsuccessful launch preserves a supplied assignment. A live run blocks
release, handoff and a second launch; a surviving child inherits the lock
unless it closes extra file descriptors.

## Local usage

`inforest stats` shows successful new assignments, mean checkout time,
pool hits, idle checkout reuse, copy-on-write hits and Cargo cache hits.
`--json` returns per-client counts and cumulative `checkout_us`. Timing
starts after the assignment lock is acquired and includes cache warming.
Retries, recovery and failed requests don't count. CLI and MCP sessions
prefixed `opencode:` or `codex:` are grouped by adapter. `run` and incoming
handoffs are separate categories.

The counters are local to each repository, in `infinite-forest-stats-v1.json`
under the common Git directory. They contain no session IDs, commands, paths
or branch names. Delete that file between assignments to reset the totals.

## Sparse checkouts

```sh
inforest acquire docs/setup --session sam --sparse docs --sparse "web app"
```

Repeat `--sparse` for each directory, relative to the repository root.
Git also includes files directly in each parent directory. Use `--sparse`
alone for root files only. Without the flag, Git can inherit the current
worktree's sparse selection. `inforest list` shows the active selection.

To add directories or switch to a full checkout, set `assignment` to the
ID printed by `acquire`:

```sh
inforest expand "$assignment" src tests
inforest expand "$assignment" --all
```

If `expand` reports local files outside the selection, inspect them first.
Git can remove ignored files when it reapplies sparse rules. Release preserves
the selection. If a worktree excludes a directory you need, acquire it without
`--sparse`, then expand it.

## Prewarm worktrees

Enable automatic prewarming once on each machine where you work:

```sh
inforest prewarm --auto on
inforest prewarm --auto status
```

After an eligible checkout, a local background process tops up the pool
at that exact commit and root. It exits after one pass. No service or
watcher is required. This works for the CLI, launcher, MCP and agent
integrations. `inforest prewarm --auto off` stops future automatic refills
and keeps existing checkouts. The default is off. The setting lives in
`~/.forest/prewarm.json` (`{"enabled":true}`).

To prepare a fixed pool before the first request, run this from a full checkout:

```sh
inforest prewarm --count 2 --base origin/main
inforest acquire fix/search --session sam --base origin/main
```

`prewarm` tops up to the requested count (default two at `HEAD`). Agents can
keep claiming worktrees during a refill, so fewer may be ready when it finishes.
Add `--watch` to refill every five seconds in the foreground. Stop with Ctrl-C.
With `--json`, watch mode prints one object per change.

Use `--adaptive` to follow local demand. Preview the decision or keep
the pool filled while you work:

```sh
inforest prewarm --adaptive --preview
inforest prewarm --adaptive --watch
```

Each new full checkout at the same commit and worktree root counts once,
including pool hits. The target follows starts in the last two minutes,
capped by `--count` (default two). After a burst, one checkout stays in
demand for 30 minutes. With no recent demand the target is zero. A lower
target stops refills; it never removes worktrees. `--preview` also works
with a fixed count and writes no files.

When you start work at a new commit, adaptive refills prefer to switch a
clean, detached adaptive slot whose old commit has no recent demand.
`--preview` lists these paths separately. Fixed-count slots, edited or
locked checkouts and previously assigned branches are never repurposed.

Before each adaptive refill or refresh, `inforest` checks free space on
the worktree volume. At 5 GiB or less it pauses. Set `min_free_gib` in
[repository settings](#repository-settings) to change that threshold.
Setting `budget_gib` also checks current workspace allocation and pauses
at the budget or on an incomplete measurement. These are live checks, not
a reservation of the space a checkout might need. Existing slots can
still be assigned.

Adaptive refills skip commits containing submodules. If a pending path
persists after a refill stops, inspect it with `git worktree list` and
`git status` before retrying. Keep any files you need. Moving the checkout
elsewhere or removing it with Git allows refills to resume.

`acquire` uses a clean worktree under the same root at the exact starting
commit, or creates one if none matches. Sparse requests, `--no-copy-on-write`
and incoming SSH transfers bypass the pool. Released worktrees stay with
their branches.

Each repository can have eight pooled worktrees per root. Locked, edited
and outdated entries count toward the limit. Inspect skipped paths with Git.
Remove an unused clean worktree with `git worktree remove <path>`.

## Review commits

Read committed content without creating a worktree or including local edits:

```sh
inforest review origin/main                       # list files
inforest review origin/main --file src/main.rs    # read a UTF-8 file
inforest review HEAD --base origin/main           # compare commits
```

## Shared files and build caches

Keep worktrees on the same volume to share disk blocks until files change.
`inforest` uses copy-on-write on APFS and Linux filesystems with reflink
support, including Btrfs and some XFS volumes. Git writes the remaining
files. New worktrees don't inherit local edits or untracked files. Use
`--no-copy-on-write` to have Git write every file.

To share Cargo, pnpm, npm, uv and pip download caches, run this in a POSIX shell:

```sh
eval "$(inforest cache)"
```

Existing cache paths take precedence. Defaults are `~/.cargo` and directories
under `~/.forest/cache` (`FOREST_CACHE_ROOT`). Build and install directories
remain separate. `inforest --json cache` returns the environment as a map.

To reuse a trusted local Cargo build, run from the checkout that built it:

```sh
inforest acquire fix/build --session sam --warm
```

`--warm` clones compiler output, fingerprints and incremental data from
`target/debug`, which can include executable code. Both worktrees must be
clean, full and at the same commit, with a tracked `Cargo.lock`, an ignored
`target/` and matching `rustc -vV`. If the cache is busy or incompatible,
`inforest` reports why it started cold. Cargo checks freshness on the next build.

## Disk usage

```sh
inforest storage
inforest storage fix/login
inforest optimize --preview --min-free-gib 30 --budget-gib 80
```

`storage` measures all registered worktrees or one branch. It separates
tracked and untracked files, Cargo caches, build artifacts and other ignored
files. `optimize --preview` ranks idle Cargo caches for review. Neither
command deletes files.

### Reclaim an idle compiler cache

Run `inforest optimize --preview` on the machine that owns the checkout.
If a candidate includes a `reclaim` command, review the path and the smaller
**rustc sessions** estimate. To apply just that plan, run the printed command:

```text
inforest reclaim <plan-id>
```

This removes completed Rust incremental sessions from `target/debug/incremental`
in one released, clean checkout. The worktree stays in `git worktree list`.
Dependencies, final binaries, build-script output, lock files and other ignored
data stay in place. Cargo can rebuild the sessions on the next code change.
Neither release nor prewarming runs cleanup.

The command takes a fresh measurement and checks ownership, Git state and
Cargo and rustc locks again. A new assignment, a changed cache or an
unrecognized file can invalidate the plan. Stop editing and building before
cleanup. If a plan goes stale, preview again on that host.

With `budget_gib` or `min_free_gib` set, only volumes outside their limits
get plans. Repeat any command-line overrides from the preview, as shown in
the printed command. `reclaim` measures again and stops if the pressure has
cleared. Each invocation handles one checkout. Without limits, any eligible
checkout can be selected explicitly.

### Reading sizes

In JSON, each category reports `files`, `logical_bytes`, `allocated_bytes`
and `private_bytes`. Shared blocks can count toward allocated space. Private
bytes exclude shared data and are `null` if the filesystem can't measure them.
Hard links count once per worktree and once in the combined total. Unavailable
worktrees return `usage: null` and an `error`. See [how sizes are measured](design.md#storage-report).

For repeated scans, use `inforest storage --incremental` or
`inforest optimize --preview --incremental`. Only private-byte estimates
for unchanged files can be reused, for up to 60 seconds. `reused_files`
reports how many. Edits in another worktree can change which blocks are shared.
Use `inforest storage --refresh` to replace the estimates. Plain scans bypass the cache.

## SSH hosts

Run `inforest fleet` from any directory to find worktrees across projects.
For a second machine, put the same `inforest` version on its noninteractive
`PATH` and register an SSH alias once on the machine you work from:

```sh
inforest host add aegis
inforest fleet
inforest fleet --local
```

Each machine checks `~/Projects`, its immediate children and one level of
groups such as `~/Projects/team/app`. Discovery skips hidden directories
and symlinks, stops at Git repositories and includes linked worktrees
wherever Git registered them. To change where it looks:

```sh
inforest host add local --projects "$HOME/Code" --projects "$HOME/Projects"
inforest host list
inforest host remove aegis
```

The registry lives in `~/.forest/hosts.json`. `add` replaces the roots for
one alias. Use absolute paths on the target machine, or omit `--projects`
to use that machine's defaults (`~/Projects` unless configured). `local`
is always included. Removing its override restores the default.

`fleet` groups results by host and primary checkout. A missing registration,
unreadable repository or offline host is reported separately. Only a live
assignment shows a session. The scan never fetches, reserves a branch or
follows a remote machine's SSH aliases.

### Find a task

```sh
inforest fleet --branch fix/login
inforest fleet --session alex-login
inforest fleet --pr https://github.com/owner/app/pull/42
```

`--branch` matches an exact branch across projects. Use `--session` to
find one writer's active assignments, even across different branches and
repositories. It can narrow a branch or PR search. Missing registrations
can still match a branch, but never establish an active session.

`--pr` uses an authenticated GitHub CLI (`gh`) on the calling machine to
look up the PR's head repository and branch. It also accepts `owner/app#42`
or just `42` from a checkout of the base repository. A match can have local
commits. Check `head` in the JSON output for the checked-out revision.

### Repository settings

From a Git checkout, `list --all-hosts`, `storage --all-hosts` and
`optimize --preview --all-hosts` look for one clone per registered SSH host.
The network origin and first-parent root commit of the primary `HEAD` must
match. SSH and HTTPS URLs for the same GitHub repository match even if the
paths, branches or tips differ.

For multiple clones, local-only origins, shallow history, or a handoff, pin
a destination. A mapping overrides discovery for that alias and works
without a global registration. Put `infinite-forest-hosts.json` in the
directory printed by `git rev-parse --path-format=absolute --git-common-dir`.
Use SSH aliases and absolute remote paths.

```json
{
  "budget_gib": 100,
  "min_free_gib": 25,
  "hosts": {
    "aegis": {"repository": "/home/me/project", "root": "/home/me/tasks"}
  }
}
```

The limits are optional and apply per volume on each machine. `storage`
flags volumes over budget or below the free-space limit. An unreachable
host reports an error alongside the other results.

```sh
inforest list --all-hosts
inforest storage --all-hosts
inforest optimize --preview --all-hosts
```

### Move a task

`move` requires an explicit repository mapping. The destination needs a
clone with shared history and a free branch name.
Resolve conflicts, submodules and special index entries first. Clean sparse
checkouts keep their selection; expand modified ones before moving.

Stop editing and supply the assignment ID from `acquire`:

```sh
inforest move fix/login --host aegis --assignment "$assignment"
```

The transfer includes local commits, staged and unstaged changes, and
**all nonignored untracked files**. Ignored caches stay local. Git filters
apply as on checkout.

Continue with the returned path and assignment on the destination. `inforest`
releases the local assignment after verification and leaves the original files
in place. If the connection drops, retry the same command before editing either copy.

## Install without Homebrew

- **Binary:** Download the `darwin` or `linux` archive for your CPU (`arm64`
  or `amd64`) from [GitHub Releases](https://github.com/ch55secake/infinite-forest/releases/latest).
  Verify it against `checksums.txt`, extract `inforest` and put it on your `PATH`.
- **Source:** From this repository with stable Rust, run `cargo install --locked --path .`.
  With Nix, `nix develop` provides the toolchain and `nix develop -c make check`
  runs the project checks.
