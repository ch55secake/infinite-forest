# Infinite Forest design

## Git is the integration

An agent asks for a branch. `inforest` gives it a regular linked worktree and an
absolute path. The agent works there. A person opens the same repository in
their editor, refreshes its worktree list and sees exactly that checkout.
Caelum is one example of a client that already reads
`git worktree list --porcelain -z`. Discovery works without a plugin, service
or special configuration.

Git owns the checkout, refs and working files. Infinite Forest adds coordination
among its own clients, but a reservation cannot stop someone editing through
another tool. Treat Git state as live: a previous path can be occupied by a
different branch, commit, repository or physical checkout. Discovery alone
never gives Infinite Forest ownership of a worktree.

## First workflow

1. **List** from the main checkout or any linked worktree. Include ordinary
   Git worktrees and ones made by other tools. Mark missing registrations,
   detached heads and locks.
2. **Acquire** a local branch for a task. Reuse an available managed checkout
   or create a linked one with Git. A repeated request from the same session
   returns the same assignment. A competing writer gets a conflict. A parallel
   experiment asks for its own branch.
3. **Release** only that assignment. Leave the worktree, its branch, local
   edits and ignored files in place. A late release must not revoke a newer
   assignment. A client disconnect is not proof that work has stopped.

The standalone Rust CLI, `inforest`, and its local MCP adapter share the same
operations. Keep this workflow usable offline.

Inventory, storage, pool checks and SSH queries use up to four workers per
request. Return rows in Git order and remote hosts in alias order, regardless
of which finishes first. Assignment changes still take the repository lock.

## Prewarmed worktrees

Prepare detached Git worktrees under the selected root using normal
copy-on-write creation. A separate marker in the linked Git directory binds
each slot to its original path, device, inode and commit. Count unavailable
slots toward the per-root limit. Refill on request or from a foreground
watcher, never during acquisition.

Serialize refillers separately. Build each detached checkout outside the
assignment lock, then reacquire it to verify the registration and directory,
recount live slots and publish the marker. A pass fills at most its initial
shortfall, even if agents consume slots concurrently. Resolve the starting
commit as for a new branch checkout. Require a matching detached, full,
unlocked slot with no active Git operation, hidden index entries, submodules,
local changes or ignored files. Switch branches with Git, recheck the
registration after hooks and retire the marker before recording the writer.
External worktrees and released branches cannot become slots. Never reset or
clean an unsuitable worktree.

Adaptive refills use the last 64 eligible starts in the past 30 minutes.
Record only the resolved commit, root device and inode, timestamp and pool
hit in `infinite-forest-demand-v1.json` in the common Git directory. Retries,
branch reuse, sparse checkouts, transfers and requests that bypass sharing
do not count. A missing history starts cold. A failed observation cannot
invalidate a successful assignment.

Automatic prewarming is a per-user, per-machine opt-in. After the assignment
is committed, start a short-lived copy of the current executable with the
resolved commit, worktree root and expected common Git directory. Disconnect
its standard streams and process group. Coalesce queued requests for the same
root and commit. A waiting worker reads the latest demand and setting before working.
Failures never affect the original receipt. There is no automatic SSH work.

Reserve each new adaptive path in the common Git directory before calling
Git. Clear the reservation when the linked slot is published. A failed hook
or interrupted checkout can leave files behind; pause further adaptive
allocations in that root while the unpublished path exists. The reservation
alone never authorizes a claim.

Before creating more slots, an adaptive refill can reuse a detached slot
created by a previous adaptive refill at a now quiet commit. Recheck the
marker, original revision, demand, index and files under the writer lock.
Clear the marker's revision atomically before switching without the lock.
Only publish the new commit after the same registration passes all checks
again. An interrupted or modified slot remains registered but unavailable.

## Small checkouts

For a sparse request, validate directories at the selected commit, register
with `git worktree add --no-checkout`, then set the cone and sparse index
before populating the worktree. Git enables
worktree-specific configuration and owns the selection. Read it live so a
change made through Git is visible in `inspect`. A sparse checkout is still
a normal branch and registration.

Only the current assignment can expand an unlocked managed checkout.
Expansion only adds directories or disables sparsity. Git can delete ignored
files in other excluded directories when it reapplies a cone, so first check
the boundary of the cone for local data. Other Git clients do not share the
assignment lock: avoid editing excluded paths during expansion.

## Copy-on-write creation

Probe native cloning under the worktree root before opting into `--no-checkout`.
Rank available registrations on that volume by matching index records,
excluding known working changes. Try the caller first. On a miss, prefer
checkouts at the target commit and probe up to four at a time. Keep the first
equally good match and stop after a batch finds a perfect match. Sharing is
local to the filesystem.

Load the target index with `read-tree -m`, then apply skip-worktree bits with
`read-tree -mu` on the same commit. Match regular files by raw path, mode
and blob ID in both indexes. Leave conversions, links and submodules to Git.
An index match alone cannot rule out local edits. Clone to a private temporary
directory with `fclonefileat` (macOS) or `FICLONE` (Linux), then hash the
snapshot with Git without filters. Process independent batches in parallel,
using unique temporary names. Install only exact matches, without
overwriting existing paths. Never hard-link working files.

Refresh the cloned entries and let `checkout-index` write the rest. This
avoids first writing a full second copy. The `cloned` counters describe
creation, not live shared extents. Reuse and expansion do not reclone files.

Build data has a stricter trust boundary than Git blobs. Only an explicit
`--warm` can clone a debug profile from the calling checkout. Require clean,
identical revisions and the active compiler's identity in Cargo's cache.
Hold the profile locks while enumerating compiler files and cloning batches
in parallel, even within a single `deps` directory. Reopen paths relative to
the profile without following links. Stage the whole cache outside the
worktree and install it without replacement only if every batch succeeds.
The package managers own their download stores; Nova owns its replicas.

## Host operations

Read SSH aliases from the user's registry or the common Git directory, never
from branch content. For fleet inventory, send one nonrecursive request per
alias. Find candidates under project roots, then deduplicate them by their
canonical common Git directory **on that machine**. Use Git's registrations
and the same checkout and assignment checks as `list`. Keep duplicate clones
distinct even when their origins match. Omit credentials and local filesystem
remotes from the origin label.

Find a [workset][2] by the writer's session across repositories. Resolve
pull requests once on the caller and filter by the head repository and
exact branch on each host. Branch and PR matches are search results, never
proof of ownership. Only live assignment records can match a session.

For repository-scoped reads, explicit mappings take precedence. Otherwise
look for a unique clone with the same normalized network origin and the
same first-parent root of `HEAD` on the remote host. An unknown, ambiguous
or shallow history can require a mapping. Select and inspect the repository
in one SSH call. Discovery never selects a destination for a handoff.

Run each inventory on its owning host using noninteractive SSH. Keep remote
errors local to that host. Budgets use allocated bytes and filesystem free
space. A preview uses the storage scan directly. Check live assignment records
only for potential candidates. Exclude assigned, externally owned, locked,
incomplete and unknown-activity checkouts.

For a handoff, capture the index and working tree as separate Git trees via
a temporary index. Send a Git pack relative to a shared ancestor, excluding
ignored build data. The receiver creates a new registered checkout, restores
the working tree before the staged tree, verifies both, then assigns it.
The source verifies its own identity and contents again before releasing.
A lost acknowledgement can be retried only for the same source assignment
and unchanged destination. The original registration and files remain.

## Storage report

The on-demand scan uses Git's index and ignore rules plus filesystem metadata.
It counts materialized files and symlinks, without following links. Git
administration, directory overhead and the shared object store are outside
the totals. Nested repositories, other devices, special files and entries that disappear
during inspection contribute to `skipped`. A scan is a live sample.

Sizes are file lengths and allocated 512-byte blocks. Deduplicate by device
and inode, including across worktrees in the aggregate. Query APFS private
size or count unshared FIEMAP extents on XFS and Btrfs separately. An
inconclusive file makes the corresponding private total unknown. A private
byte count does not predict the space reclaimed by deleting one hard link.

Incremental scans keep one disposable snapshot in each checkout's Git
administrative directory. Match the filesystem, checkout inode, worktree
registration directory timestamp and each file's inode, modification and
change times, size, blocks, mode and link count. Only the private-size probe
is reusable. Another clone can change extent sharing without touching the
original, so reuse is opt-in and expires 60 seconds after the first sample.
Replace snapshots atomically. Missing, unreadable or invalid snapshots
fall back to live measurements.

For ignored files, look for a Cargo lock alongside compiler outputs and
fingerprints. Recognize both `deps` and `.fingerprint` and Cargo 1.100's
`build/<package>/<unit>/out` and `fingerprint` pairs. Exclude build-script
execution units (`run`). Count these compiler directories and `incremental`
under `cargo_cache`, and top-level executables and libraries under
`cargo_artifacts`. A final artifact takes precedence over its hard links.
Other ignored data stays in `ignored`. A nonblocking exclusive lock probe reports
`locked`, `no_lock_observed` or `unknown` for Cargo activity. An unlocked file
does not establish that a build has stopped or that its output is disposable.

## Cache reclamation

`optimize` distinguishes the broad storage estimate from a much smaller
removal plan. Only a released managed branch with a full, clean checkout,
a tracked Cargo manifest and an entirely ignored, untracked `target/` can
have a plan. Check Git operations, index flags and the foreground lease.
Require the recognized Cargo profile layout, exclusive Cargo locks and
exclusive POSIX locks on rustc's completed incremental sessions. A working
session, missing lock, unknown entry or incomplete scan rules out cleanup.

Bind the plan ID to the branch, commit, physical checkout, Git index,
assignment record and the ordered session, lock and file metadata. This ID
detects changes; it doesn't grant ownership or contain paths to remove.
Recheck locally with the assignment lock held. Only recognized rustc indexes
and native object files in `target/debug/incremental` qualify. Reject indexes
linked outside the plan. A native object can also be linked into debug output;
keep those other names and count bytes only when removing the last link.
Check the ELF or Mach-O file type so executables and libraries can't pass as
object files. Open each component relative to a directory descriptor without
following symlinks. Unlink verified names individually, then remove only
empty session directories. A failure can leave a partial cache; it never
triggers recursive deletion. Leave Git registration, locks, dependency
outputs and final artifacts in place.

Bind the effective storage limits into the plan. Under a free-space limit,
rank by private bytes first and sample free space again just before removal.
A workspace budget requires a fresh scan across registrations to account
for hard links. Serialize cleanups separately so two calls cannot use the
same shortfall. Acquire the assignment lock only for final revalidation and
removal. A configured limit is a condition on an explicit cleanup, never a
trigger for background deletion.

## Comparing cache strategies

On APFS, `acquire --warm` used **55 MiB less private space** after the
first build than starting cold. Startup times overlapped. Keep warming
opt-in: a clone requires a trusted donor and still counts toward the
allocated workspace budget. Packing the same cache added work at both ends.

| New checkout | Start to successful build | Allocated after build | Private after build |
| --- | ---: | ---: | ---: |
| Cold | 16.63 s | 386.4 MiB | 325.8 MiB |
| Copy-on-write | 16.95 s | 464.5 MiB | 270.5 MiB |
| Gzip archive | 22.13 s | 464.4 MiB | 403.7 MiB |

These are medians of three rounds on a shared Apple silicon builder
(APFS, Cargo 1.99.0, December 2026). The [comparison][1] used a disposable
copy of Infinite Forest, a primed Cargo download store, incremental builds
and the same commit in each worktree. Startup includes acquisition, any
extraction and `cargo build --offline --locked -j4`. Sizes cover the working
files after the build, excluding the donor and archive.

Before building, the 960 cloned files occupied 344.9 MiB allocated and
zero private bytes. Archiving that exact cache with `tar` and gzip took
7.19 s and occupied 113.0 MiB. Extraction took 1.10 s. Packing time is
separate from startup.

**Returning to a released checkout.** After each cold build, reclaiming
one completed session took 104 ms and reduced allocated Cargo cache data
from 345.5 to 266.5 MiB. Free space increased by 71.25 MiB (range
34.85–79.11 MiB). Other writes on the volume affect this measurement.
Reacquiring the same branch left the binary usable. The next unchanged
build took 56 ms. The first small edit took 3.21 s, compared with 0.94 s
in the two cases that kept incremental state. Prefer reclaiming checkouts
that are unlikely to be edited again soon.

## Next milestone

**[Reversible parking][4].** Make parking a distinct, explicit operation. A
parked checkout is no longer discoverable by Git until restored. Start with
clean, idle, linked worktrees. Pin the exact commit before removal and refuse
to overwrite moved refs or occupied paths on restore. Verify crash recovery
before considering automation or checkpoints of uncommitted work.

## Compatibility test

In a disposable repository, acquire from one client and inspect the raw Git
worktree list from another. Check the exact path, ref and revision, including
paths with spaces. Repeat after release with local edits present. Replace the
checkout using Git and make sure an old assignment cannot claim the replacement.

[1]: https://github.com/ch55secake/infinite-forest/issues/1
[2]: https://github.com/ch55secake/infinite-forest/issues/2
[4]: https://github.com/ch55secake/infinite-forest/issues/4
