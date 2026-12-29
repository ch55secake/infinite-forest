# Infinite Forest

`inforest` creates Git worktrees and tracks which session is using each one.
You can keep working on your branch while a coding agent edits another.

## Install

Requires macOS or Linux and Git 2.37 or newer.

```sh
brew install ch55secake/tap/inforest
```

For OpenCode or Codex, run [`inforest setup`](docs/automation.md#agent-setup).

You can also [download a binary](https://github.com/ch55secake/infinite-forest/releases/latest)
or [build from source](docs/cli.md#install-without-homebrew).

## Quick start

From your repository, choose a branch and a unique session name:

```sh
worktree=$(inforest acquire fix/login --session alex) && cd "$worktree"
git status
```

`acquire` uses the existing `fix/login` branch or creates it from `HEAD`.
Start your editor or agent in the new directory. If you're returning to a
worktree, `git status` shows any edits left by the last session.

Run `inforest list` from any worktree to see who's working where:

```console
$ inforest list
main        primary  /Users/alex/project
fix/login   alex     /Users/alex/.forest/worktrees/fix_login-52a7b903c82c
```

When you're done, run the `inforest release` command printed by `acquire`.
Another session can now take over the branch. **Release keeps your worktree
and edits.** To recover the release command, repeat the same `acquire` request.

## Common tasks

| Task | Command |
| --- | --- |
| [Run an agent and release on exit](docs/cli.md#launch-a-command) | `inforest run fix/login -- codex` |
| [Keep checkouts ready automatically](docs/cli.md#prewarm-worktrees) | `inforest prewarm --auto on` |
| [Check out selected directories](docs/cli.md#sparse-checkouts) | `inforest acquire fix/api --session sam --sparse src` |
| [Read a committed file](docs/cli.md#review-commits) | `inforest review HEAD --file README.md` |
| [Measure disk usage](docs/cli.md#disk-usage) | `inforest storage` |
| [Review idle compiler caches](docs/cli.md#reclaim-an-idle-compiler-cache) | `inforest optimize --preview` |
| [Find worktrees across repositories and machines](docs/cli.md#ssh-hosts) | `inforest fleet` |
| [Use JSON in scripts](docs/automation.md#shell-scripts) | `inforest --json list` |
| [Connect another MCP client](docs/automation.md#mcp-over-stdio) | `inforest mcp` |

[CLI guide](docs/cli.md) · [Scripts and agents](docs/automation.md) · [How it works](docs/design.md)
