# Infinite Forest

Git worktrees for people and coding agents. Give a task its own checkout, find
it from any Git client, and keep the work when a session finishes.

The `inforest` CLI creates ordinary linked worktrees. Your editor, agent host
and other tools can see them through `git worktree list`. It works offline
without a service, editor plugin or agent host.

## Install

On macOS or Linux, use current stable Rust and a Git version that supports
`git worktree list --porcelain -z`. From this source checkout:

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
  "created": true
}
```

`created` describes the checkout, not the branch. `inforest --json list` returns
`worktrees` with `path`, `branch` (short local name or `null`), `head`,
`primary`, `bare`, `locked`, `missing`, `prunable`, `managed` and `session`.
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
2. Call `acquire` with `{"branch":"feature/test","session":"agent-a"}` and
   optionally `base`. Save `structuredContent.assignment` and use
   `structuredContent.path` as the agent's working directory.
3. Call `release` with `{"assignment":"<saved ID>"}` when finished.

Tool failures set `isError` and return `structuredContent.error`. Disconnecting
does not release an assignment. Retry `acquire` with the original arguments
through MCP or the CLI to resume.

See the [design and roadmap](docs/design.md).
