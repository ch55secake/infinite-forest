---
name: inforest
description: Create, resume or release isolated Git worktrees for coding tasks and parallel writers using Infinite Forest. Use when a task needs its own checkout or an existing assignment.
---

<!-- Managed by inforest setup. -->

Work on the machine running this session. Inspect `inforest --json list`
or the `inforest` MCP `inspect` tool first. Check the current directory,
branch and `git status` before editing. Keep existing edits intact.

## Start isolated work

- **OpenCode with the Infinite Forest plugin:** For a new independent
  branch, call the native `worktree_create` tool with a short task name.
  Use `session.move` with the returned `directory` in a separate call.
  Wait for the location change before reading, editing or running commands.
  The plugin owns the assignment. For an exact named branch or specific
  base, use the CLI flow below, then move to the returned path.
- **Codex or another MCP client:** Call `acquire` with `branch` and
  `session`. In Codex use the `codex:<thread-id>` from the startup hook.
  If the chat cannot move, set the command working directory and use
  absolute file paths under the returned `path`. If the client cannot
  write there, report the path so the user can open it before proceeding.
- **CLI:** `inforest --json acquire <branch> --session <id>`. Use a stable
  unique ID for this writer, such as `opencode:$OPENCODE_SESSION_ID` or
  a new UUID. Only specify `--base <ref>` for a new branch. Keep the
  returned `assignment` and `path`. Use `git -C <path> status` to confirm
  the location. Never assume `cd` carries over to the next tool call.

Use a separate branch and session for each independent writer. On conflict,
inspect the existing assignment and choose a fresh branch if appropriate.
Never take another writer's session ID from the inventory, reset a checkout,
or bypass a conflict with a raw Git worktree.

## Resume and finish

To find related checkouts across projects or registered SSH hosts, use
`inforest --json fleet --session <id>` or search by `--branch` or `--pr`.
Keep the host with each path. A match is a lead, not permission to edit.

When reconnecting, verify the original branch and session with `recover`
if available. On older versions, check that the original writer is still
listed, then repeat the exact acquisition request. Stop if ownership changed.
An idle agent, a disconnected client or an interrupted turn can still own work.

When all writers have stopped, release only an assignment you explicitly
acquired, using MCP `release` or `inforest release <assignment>`. Release
keeps the branch, checkout and local edits. Leave assignments created by
the launcher, a lifecycle hook or the OpenCode strategy to that owner.
