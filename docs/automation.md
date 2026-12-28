# Scripts and coding agents

The CLI and the MCP server share assignments. Give each writer a unique
session ID. Use the returned **path** as the working directory for edits
and commands. Save the **assignment** ID to expand or release the worktree.

## Shared agent skill

Install the skill for OpenCode and Codex from a source checkout:

```sh
mkdir -p ~/.agents/skills/inforest
cp integrations/skills/inforest/SKILL.md ~/.agents/skills/inforest/
```

Add the [isolated work instructions](../integrations/AGENTS.md) to your
agent's global instructions. Ask it to work in a separate checkout. Use
the adapter below for your client and check `inforest list` from the
original repository to see the reservation.

## OpenCode

Install the [V2 server plugin](../integrations/opencode/inforest.js) from
this repository, with `inforest` on the server's `PATH`:

```sh
plugins="${XDG_CONFIG_HOME:-$HOME/.config}/opencode/plugins"
mkdir -p "$plugins"
cp integrations/opencode/inforest.js "$plugins/"
```

Restart the server. Create a worktree as usual and open or move the
session into the returned directory. The plugin uses the requested starting
ref, an independent `opencode/<name>-<suffix>` branch and the local Infinite
Forest root, including any compatible prewarmed checkout.

OpenCode creates the worktree before it knows the session ID. The first
prompt or model request binds the reservation to its root session; its
subagents share that reservation. Each independent writer needs a separate
worktree. Reopening the same session keeps its assignment. Removing it in
OpenCode releases the saved assignment and keeps the files, even with
force. Archiving or deleting the owning session also releases it when the
plugin is running there. Closing a client or going idle doesn't release it.

## Codex

For a new foreground session use `inforest run fix/login -- codex`.
For an existing chat, register the MCP server and install the optional
Python 3 hooks from this repository:

```sh
codex mcp add inforest -- inforest mcp
config="${CODEX_HOME:-$HOME/.codex}"
mkdir -p "$config/hooks"
cp integrations/codex/inforest.py "$config/hooks/"
```

Merge the event arrays in [hooks.json](../integrations/codex/hooks.json)
into `$config/hooks.json`, preserving existing entries. Review and trust
the three hooks in Codex with `/hooks`. Start Codex in a Git checkout.

- `SessionStart` supplies `codex:<thread-id>` for MCP acquisitions. Opening
  an idle managed checkout claims it. A launcher keeps its own assignment.
- `PostToolUse` saves receipts for this thread's MCP acquisitions under
  `~/.forest/codex` and forgets them on explicit MCP release.
- `SessionEnd` releases saved IDs only. A crash or timeout can leave an
  assignment for recovery. Ending a turn or compacting the chat doesn't
  release the worktree.

MCP can't relocate a running chat. Use the absolute returned path for file
tools and commands, or `/cd` there between turns. Codex's own `--worktree`
creates a separate checkout outside this integration.

## Shell scripts

`--json` writes the result to stdout. This example uses `jq` to extract
the path and assignment ID:

```sh
#!/bin/sh
set -eu

claim=$(inforest --json acquire fix/login --session agent-42)
worktree=$(printf '%s\n' "$claim" | jq -er .path)
assignment=$(printf '%s\n' "$claim" | jq -er .assignment)

git -C "$worktree" status
inforest release "$assignment"
```

The example releases the worktree immediately after checking its status.
If you launch an agent, wait for it to stop before releasing. A failed
operation exits nonzero and writes `{"error":"…"}` to stderr.

### Reading the results

`acquire` returns an object like this:

```json
{
  "path": "/home/alex/.forest/worktrees/fix_login-52a7b903c82c",
  "branch": "fix/login",
  "head": "f2c26ce937723a59328d88789e3a7cc18c27a2ad",
  "assignment": "dc6de437-a372-45f6-bbdb-4bd3ba916def",
  "created": true,
  "cloned": {"files": 42, "logical_bytes": 1048576, "source": "/home/alex/project"},
  "checkout": {"mode": "full"}
}
```

- `created` describes the worktree, not the branch. A prewarmed worktree
  returns `prewarmed: true` and `created: false`.
- `cloned` counts files and logical bytes cloned by this call. It doesn't
  measure physical space saved. On new and prewarmed worktrees, `--warm`
  adds `warm.cloned` with separate cache counts or `warm.cold` with the reason.
- `checkout` can also be `{"mode":"sparse","directories":["docs"]}` or
  `{"mode":"patterns"}` for custom sparse patterns.

`list` returns a `worktrees` array with `path`, `branch`, `head`, `primary`,
`bare`, `locked`, `missing`, `prunable`, `managed`, `session` and `checkout`.
`branch` is the short local name or `null`. An unavailable checkout has
`checkout: null`. Pool members include `pooled: true`.

`prewarm` returns `head`, `requested`, `created` and the `ready` and
`unavailable` paths. `release` returns `path` and `branch`.

## MCP over stdio

Configure the client to start `inforest -C /absolute/path/to/repo mcp` for
each repository. For clients that use `mcpServers`:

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

1. Call `inspect` with `{}` to list worktrees.
2. Call `acquire` with `{"branch":"fix/login","session":"agent-42"}`.
   Save `structuredContent.assignment` and work in `structuredContent.path`.
   The server can't change the client's working directory.
3. When editing stops, call `release` with `{"assignment":"<saved ID>"}`.

Disconnecting doesn't release an assignment. Call `recover` with the
original `branch` and `session` to look up the path, assignment ID and
base without claiming an idle branch. Tool failures set
`isError` and return `structuredContent.error`.

### Other tool calls

| Tool | Example arguments |
| --- | --- |
| `prewarm` | `{"count":2,"base":"origin/main"}` |
| `acquire` | `{"branch":"docs/setup","session":"agent-43","sparse":["docs"]}` |
| `expand` | `{"assignment":"<saved ID>","directories":["src","tests"]}` |
| `review` | `{"revision":"HEAD","file":"README.md"}` |
| `cache` | `{}` |
| `storage` | `{"branch":"fix/login","incremental":true}` |
| `optimize` | `{"preview":true,"all_hosts":true}` |
| `move_worktree` | `{"branch":"fix/login","assignment":"<saved ID>","host":"aegis"}` |

For `acquire`, use `"sparse":[]` for root files only or omit `sparse` for
Git's default. It also accepts `base`, `warm` and `no_copy_on_write`.
To expand fully, replace `directories` with `"all":true`. For a diff,
pass `base` instead of `file` to `review`.

`inspect`, `storage` and `optimize` accept `"all_hosts":true`. Both storage
tools accept `"incremental":true`; `storage` also accepts `"refresh":true`
instead. See the [CLI guide](cli.md) for options and SSH setup.
