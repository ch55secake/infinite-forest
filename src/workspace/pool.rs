use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use clap::Args;
use rmcp::schemars;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use super::{RECORD_FILE, Workspaces};
use crate::git::{Checkout, Target, Worktree, bytes, check_idle, checkout, git, output};
use crate::{parallel, storage};

mod automatic;
pub(super) mod demand;
pub use automatic::Automatic;
use demand::Demand;

const SLOT_FILE: &str = "infinite-forest-pool-v1.json";
const LIMIT: usize = 8;

#[derive(Args, Deserialize, schemars::JsonSchema)]
#[group(skip)]
#[serde(deny_unknown_fields)]
pub struct Prewarm {
    /// Number of ready checkouts, or the adaptive ceiling (1-8, default 2).
    #[arg(long)]
    count: Option<usize>,
    /// Prepare full checkouts of this commit (default HEAD).
    #[arg(long)]
    base: Option<String>,
    /// Size the pool using recent local demand for this commit and root.
    #[arg(long)]
    #[serde(default)]
    adaptive: bool,
    /// Show the current pool and proposed refill without making changes.
    #[arg(long)]
    #[serde(default)]
    preview: bool,
}

#[derive(Serialize, PartialEq)]
pub struct Pool {
    pub head: String,
    pub requested: usize,
    pub created: usize,
    pub ready: Vec<PathBuf>,
    pub unavailable: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adaptive: Option<Demand>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub planned: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub would_refresh: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub refreshed: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paused: Option<String>,
}

impl Pool {
    fn additions(&self) -> usize {
        self.requested
            .saturating_sub(self.ready.len() + self.would_refresh.len())
            .min(LIMIT.saturating_sub(self.ready.len() + self.unavailable.len()))
    }
}

// The marker lives in the linked registration. A detached HEAD alone never
// gives us ownership, even when it has exactly the right commit and path.
#[derive(PartialEq, Serialize, Deserialize)]
struct Slot {
    path: PathBuf,
    device: u64,
    inode: u64,
    // No head while switching revisions. A crash leaves the slot unavailable
    // and counted against the cap, even if the switch changed HEAD on disk.
    head: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    adaptive: bool,
}

impl Slot {
    // Pin the directory identity before Git or any checkout hook runs. The
    // in-memory slot is invisible to acquire until we publish its marker.
    fn reserve(path: PathBuf, head: &str, adaptive: bool) -> Result<Self> {
        fs::create_dir(&path)?;
        let meta = path.symlink_metadata()?;
        Ok(Self {
            path,
            device: meta.dev(),
            inode: meta.ino(),
            head: Some(head.to_owned()),
            adaptive,
        })
    }

    fn matches(&self, tree: &Worktree) -> bool {
        self.path == tree.path
            && tree.path.symlink_metadata().is_ok_and(|meta| {
                meta.is_dir() && meta.dev() == self.device && meta.ino() == self.inode
            })
    }

    fn load(tree: &Worktree, admin: &Path) -> Option<Self> {
        if tree.primary || tree.branch.is_some() || admin.join(RECORD_FILE).try_exists().ok()? {
            return None;
        }
        let marker = admin.join(SLOT_FILE);
        if !marker.symlink_metadata().ok()?.is_file() {
            return None;
        }
        let slot: Self = serde_json::from_slice(&fs::read(marker).ok()?).ok()?;
        slot.matches(tree).then_some(slot)
    }

    fn save(&self, admin: &Path, replace: bool) -> Result<()> {
        self.write(&admin.join(SLOT_FILE), replace)
    }

    fn write(&self, marker: &Path, replace: bool) -> Result<()> {
        let mut temp = NamedTempFile::new_in(marker.parent().context("missing marker directory")?)?;
        serde_json::to_writer(&mut temp, self)?;
        if replace {
            temp.persist(marker)?;
        } else {
            temp.persist_noclobber(marker)?;
        }
        Ok(())
    }
}

pub(super) fn registered(tree: &Worktree, admin: &Path) -> bool {
    Slot::load(tree, admin).is_some()
}

// Recheck the live index and files on every claim. Even ignored local data
// or an assume-unchanged entry disqualifies a slot. Never clean or reset it.
fn ready(tree: &Worktree, admin: &Path, head: &str) -> Result<bool> {
    if tree.locked || tree.head.as_deref() != Some(head) {
        return Ok(false);
    }
    check_idle(admin)?;
    Ok(matches!(checkout(&tree.path)?, Checkout::Full)
        && full_index(&tree.path)?
        && clean(&tree.path, head)?)
}

fn full_index(path: &Path) -> Result<bool> {
    let index = bytes(git(path).args(["ls-files", "-v", "--stage", "-z"]))?;
    Ok(!index.split(|&b| b == 0).any(|line| {
        !line.is_empty() && !line.starts_with(b"H 100") && !line.starts_with(b"H 120000 ")
    }))
}

fn clean(path: &Path, head: &str) -> Result<bool> {
    let status = bytes(git(path).args([
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.untrackedCache=false",
        "status",
        "--porcelain=v2",
        "--branch",
        "--ignored",
        "--untracked-files=all",
        "--ignore-submodules=none",
        "-z",
    ]))?;
    Ok(status == format!("# branch.oid {head}\0# branch.head (detached)\0").as_bytes())
}

impl Workspaces {
    fn slot(&self, tree: &Worktree, root: &Path) -> Option<(PathBuf, Slot)> {
        if tree.primary || tree.branch.is_some() || tree.path.parent() != Some(root) {
            return None;
        }
        let admin = self.repo.verify(tree).ok()?;
        let slot = Slot::load(tree, &admin)?;
        Some((admin, slot))
    }

    fn inspect_pool(&self, trees: &[Worktree], root: &Path, pool: &mut Pool) {
        let slots = parallel::map(trees, |tree| {
            let (admin, slot) = self.slot(tree, root)?;
            let usable = slot.head.as_ref() == Some(&pool.head)
                && ready(tree, &admin, &pool.head).unwrap_or(false);
            Some((slot.path, usable))
        });
        pool.ready.clear();
        pool.unavailable.clear();
        for (path, usable) in slots.into_iter().flatten() {
            if usable {
                pool.ready.push(path);
            } else {
                pool.unavailable.push(path);
            }
        }
    }

    // Only rotate an adaptive slot at its original, now quiet revision.
    // Fixed-count slots, user-detached checkouts and changed registrations
    // are not candidates, even if the pool is full.
    fn refreshable(
        &self,
        tree: &Worktree,
        root: &Path,
        demand: &Demand,
    ) -> Option<(PathBuf, Slot)> {
        let (admin, slot) = self.slot(tree, root)?;
        let old = slot.head.as_deref()?;
        (slot.adaptive
            && !demand.active(old)
            && !self.repo.directory().starts_with(&slot.path)
            && ready(tree, &admin, old).unwrap_or(false))
        .then_some((admin, slot))
    }

    // An add can fail after Git has written files but before a linked slot
    // can be published. Keep one reservation per root across crashes so an
    // unattended refiller cannot accumulate unregistered checkouts.
    fn pending(&self, root: &Path) -> Result<PathBuf> {
        let meta = root.metadata()?;
        Ok(self.repo.common().join(format!(
            "infinite-forest-prewarm-{}-{}.pending",
            meta.dev(),
            meta.ino()
        )))
    }

    fn blocked(&self, root: &Path, pool: &Pool) -> Result<Option<String>> {
        let pending = self.pending(root)?;
        match fs::read(&pending) {
            Ok(data) => {
                let slot: Slot = serde_json::from_slice(&data)
                    .with_context(|| format!("invalid {}", pending.display()))?;
                if slot.path.parent() == Some(root)
                    && slot.path.try_exists()?
                    && !pool.ready.contains(&slot.path)
                    && !pool.unavailable.contains(&slot.path)
                {
                    return Ok(Some(format!("checkout pending at {}", slot.path.display())));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        // A gitlink can never pass full_index. Avoid even the first add.
        let modes = bytes(git(self.repo.directory()).args([
            "ls-tree",
            "-r",
            "--full-tree",
            "--format=%(objectmode)",
            &pool.head,
        ]))?;
        Ok(modes
            .split(|&b| b == b'\n')
            .any(|mode| mode == b"160000")
            .then(|| "commit contains submodules".to_owned()))
    }

    fn plan_pool(&self, request: &Prewarm) -> Result<(Target<'static>, PathBuf, Pool)> {
        let limit = request.count.unwrap_or(2);
        ensure!(
            (1..=LIMIT).contains(&limit),
            "choose a count from 1 to {LIMIT}"
        );
        let trees = self.repo.worktrees()?;
        ensure!(
            matches!(checkout(self.repo.directory())?, Checkout::Full),
            "prewarm from a full checkout"
        );
        let target = self.repo.target(None, request.base.as_deref())?;
        let root = self.root(&trees, !request.preview && !request.adaptive)?;
        let adaptive = request
            .adaptive
            .then(|| Demand::read(&self.repo, &root, &target.head, limit))
            .transpose()?;
        let mut pool = Pool {
            head: target.head.clone(),
            requested: adaptive.as_ref().map_or(limit, Demand::target),
            created: 0,
            ready: Vec::new(),
            unavailable: Vec::new(),
            adaptive,
            planned: None,
            would_refresh: Vec::new(),
            refreshed: Vec::new(),
            paused: None,
        };
        self.inspect_pool(&trees, &root, &mut pool);
        if let Some(demand) = &pool.adaptive
            && pool.ready.len() < pool.requested
        {
            pool.paused = self.blocked(&root, &pool)?;
            if pool.paused.is_some() {
                return Ok((target, root, pool));
            }
            pool.would_refresh = trees
                .iter()
                .filter(|tree| pool.unavailable.contains(&tree.path))
                .filter_map(|tree| self.refreshable(tree, &root, demand))
                .map(|(_, slot)| slot.path)
                .take(pool.requested - pool.ready.len())
                .collect();
        }
        Ok((target, root, pool))
    }

    fn refresh(&self, root: &Path, path: &Path, pool: &mut Pool) -> Result<()> {
        let (admin, mut slot) = {
            let _lock = self.repo.lock()?;
            let live = self.repo.worktrees()?;
            let demand = Demand::read(&self.repo, root, &pool.head, LIMIT)?;
            let Some((admin, mut slot)) = live
                .iter()
                .find(|tree| tree.path == path)
                .and_then(|tree| self.refreshable(tree, root, &demand))
            else {
                return Ok(());
            };
            slot.head = None;
            slot.save(&admin, true)?;
            (admin, slot)
        };
        // Never force a switch or let Git overwrite a newly ignored file.
        // Hooks can run here; keep the writer lock free for other checkouts.
        output(git(path).args([
            "checkout",
            "--detach",
            "--no-overwrite-ignore",
            "--no-recurse-submodules",
            &pool.head,
        ]))
        .with_context(|| format!("could not refresh {}; inspect it with Git", path.display()))?;
        let _lock = self.repo.lock()?;
        let live = self.repo.worktrees()?;
        let tree = live
            .iter()
            .find(|tree| tree.path == path)
            .context("refresh checkout disappeared")?;
        ensure!(
            self.slot(tree, root)
                .is_some_and(|(dir, current)| dir == admin && current == slot)
                && ready(tree, &admin, &pool.head)?,
            "checkout changed during refresh; inspect {}",
            path.display()
        );
        slot.head = Some(pool.head.clone());
        slot.save(&admin, true)?;
        pool.refreshed.push(slot.path);
        self.inspect_pool(&live, root, pool);
        Ok(())
    }

    pub fn prewarm(&self, request: &Prewarm) -> Result<Pool> {
        if request.preview {
            let (_, root, mut pool) = self.plan_pool(request)?;
            if request.adaptive
                && pool.paused.is_none()
                && (pool.additions() > 0 || !pool.would_refresh.is_empty())
            {
                pool.paused = storage::refill_pressure(&self.repo, &root)?;
            }
            if pool.paused.is_some() {
                pool.would_refresh.clear();
                pool.planned = Some(0);
                return Ok(pool);
            }
            pool.planned = Some(pool.additions());
            return Ok(pool);
        }
        let _refill = self.refill_lock()?;
        self.refill(request)
    }

    // Always take this lock before the assignment lock so queued refillers
    // cannot block writers.
    fn refill_lock(&self) -> Result<fs::File> {
        let refill = fs::File::options()
            .create(true)
            .append(true)
            .open(self.repo.common().join("infinite-forest-prewarm.lock"))?;
        refill.lock()?;
        Ok(refill)
    }

    fn refill(&self, request: &Prewarm) -> Result<Pool> {
        // Planning is advisory; refillers are serialized, and claims can
        // only reduce the available slots while this pass is running.
        let (target, root, mut pool) = self.plan_pool(request)?;
        if pool.paused.is_some() {
            return Ok(pool);
        }
        // Bound this pass even when agents keep taking slots as we build.
        let missing = pool.additions();
        let refresh = std::mem::take(&mut pool.would_refresh);
        for i in 0..refresh.len() + missing {
            if request.adaptive {
                pool.paused = storage::refill_pressure(&self.repo, &root)?;
                if pool.paused.is_some() {
                    break;
                }
            }
            if let Some(path) = refresh.get(i) {
                self.refresh(&root, path, &mut pool)?;
                continue;
            }
            let pending = request.adaptive.then(|| self.pending(&root)).transpose()?;
            let slot = Slot::reserve(
                Self::destination(&root, "pool"),
                &target.head,
                request.adaptive,
            )?;
            if let Some(path) = &pending {
                slot.write(path, true)?;
            }
            let (tree, _) = self.repo.add(&target, &slot.path, None, true)?;
            let admin = self.repo.verify(&tree)?;

            let _lock = self.repo.lock()?;
            let live = self.repo.worktrees()?;
            let tree = live
                .iter()
                .find(|tree| tree.path == slot.path)
                .context("new pool checkout disappeared")?;
            ensure!(
                !tree.primary
                    && tree.branch.is_none()
                    && slot.matches(tree)
                    && self.repo.verify(tree)? == admin
                    && !admin.join(RECORD_FILE).try_exists()?
                    && ready(tree, &admin, &target.head)?,
                "new checkout changed or is not clean and full; inspect {}",
                slot.path.display()
            );
            self.inspect_pool(&live, &root, &mut pool);
            ensure!(
                pool.ready.len() + pool.unavailable.len() < LIMIT,
                "pool filled during checkout; inspect {}",
                slot.path.display()
            );
            slot.save(&admin, false)?;
            if let Some(path) = pending {
                fs::remove_file(path)?;
            }
            pool.ready.push(slot.path);
            pool.created += 1;
            if pool.ready.len() >= pool.requested {
                break;
            }
        }
        pool.ready.sort();
        Ok(pool)
    }

    // Called under the same repository lock as slot publication and assignment writes.
    pub(super) fn take_prewarmed(
        &self,
        trees: &[Worktree],
        root: &Path,
        target: &Target,
    ) -> Result<Option<(Worktree, PathBuf)>> {
        for tree in trees {
            if tree.locked
                || tree.head.as_ref() != Some(&target.head)
                || self.repo.directory().starts_with(&tree.path)
            {
                continue;
            }
            let Some((admin, slot)) = self.slot(tree, root) else {
                continue;
            };
            if slot.head.as_ref() != Some(&target.head) || check_idle(&admin).is_err() {
                continue;
            }
            // Overlap the status walk with the independent index and sparse
            // checks. A claim only validates one candidate at a time.
            let ((status, index), (caller, candidate)) = parallel::join(
                || {
                    parallel::join(
                        || clean(&tree.path, &target.head),
                        || full_index(&tree.path),
                    )
                },
                || parallel::join(|| checkout(self.repo.directory()), || checkout(&tree.path)),
            );
            if !matches!(candidate, Ok(Checkout::Full))
                || !index.unwrap_or(false)
                || !status.unwrap_or(false)
            {
                continue;
            }
            if !matches!(caller?, Checkout::Full) {
                return Ok(None);
            }
            let (attached, live_admin) = self.repo.attach(target, &tree.path)?;
            ensure!(
                live_admin == admin && slot.matches(&attached),
                "pool checkout changed during assignment"
            );
            fs::remove_file(admin.join(SLOT_FILE))?;
            return Ok(Some((attached, admin)));
        }
        Ok(None)
    }
}
