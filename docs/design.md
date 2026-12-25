# Carbon design

## Git is the integration

An agent asks for a branch. Carbon gives it a regular linked worktree and an
absolute path. The agent works there. A person opens the same repository in
their editor, refreshes its worktree list and sees exactly that checkout.
Caelum is one example of a client that already reads
`git worktree list --porcelain -z`. No client needs a Carbon plugin, service or
configuration to discover it.

Git owns the checkout, refs and working files. Carbon can add coordination
among its own clients, but a reservation cannot stop someone editing through
another tool. Treat Git state as live: a previous path can be occupied by a
different branch, commit, repository or physical checkout. Discovery alone
never gives Carbon ownership of a worktree.

## First workflow

1. **List** from the main checkout or any linked worktree. Include ordinary
   Git worktrees and ones made by other tools. Mark missing registrations,
   detached heads and locks.
2. **Acquire** a local branch for a task. Reuse an available Carbon checkout
   or create a linked one with Git. A repeated request from the same session
   returns the same assignment. A competing writer gets a conflict. A parallel
   experiment asks for its own branch.
3. **Release** only that assignment. Leave the worktree, its branch, local
   edits and ignored files in place. A late release must not revoke a newer
   assignment. A client disconnect is not proof that work has stopped.

First ship the workflow in a standalone Rust CLI with structured output so
an agent can use it directly. A local MCP adapter and interactive clients
should invoke the same operations. Keep the common path usable offline.

## Next milestones

- **Storage.** Measure checkout data separately from build output. Make
  compilers' caches cheaper without removing the Git worktree. Compare warm
  rebuilds against copy-on-write sharing, packing and rebuilding. Measure
  actual free space and time to the next successful build. A directory named
  `target` or an ignored file is not evidence that its contents are disposable.
- **Worksets.** Group a task across repositories and machines. Matching branch
  names are a suggestion, not proof. Execute Git operations on the owning host
  and keep unreachable members pending. Build replicas have their own owners
  and retention policies.
- **Reversible parking.** Make parking a distinct, explicit operation. A parked
  checkout is no longer discoverable by Git until restored. Start with clean,
  idle, linked worktrees. Pin the exact commit before removal and refuse to
  overwrite moved refs or occupied paths on restore. Verify crash recovery
  before considering automation or checkpoints of uncommitted work.

## Compatibility test

In a disposable repository, acquire from one client and inspect the raw Git
worktree list from another. Check the exact path, ref and revision, including
paths with spaces. Repeat after release with local edits present. Replace the
checkout using Git and make sure an old assignment cannot claim the replacement.
