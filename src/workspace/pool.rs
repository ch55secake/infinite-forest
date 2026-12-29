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
use crate::git::{Checkout, Target, Worktree, bytes, check_idle, checkout, git};
use crate::parallel;

pub(super) mod demand;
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
}

impl Pool {
    fn shortfall(&self) -> usize {
        self.requested
            .saturating_sub(self.ready.len())
            .min(LIMIT.saturating_sub(self.ready.len() + self.unavailable.len()))
    }
}

// The marker lives in the linked registration. A detached HEAD alone never
// gives us ownership, even when it has exactly the right commit and path.
#[derive(Serialize, Deserialize)]
struct Slot {
    path: PathBuf,
    device: u64,
    inode: u64,
    head: String,
}

impl Slot {
    // Pin the directory identity before Git or any checkout hook runs. The
    // in-memory slot is invisible to acquire until we publish its marker.
    fn reserve(path: PathBuf, head: &str) -> Result<Self> {
        fs::create_dir(&path)?;
        let meta = path.symlink_metadata()?;
        Ok(Self {
            path,
            device: meta.dev(),
            inode: meta.ino(),
            head: head.to_owned(),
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
        let slot: Self = serde_json::from_slice(&fs::read(admin.join(SLOT_FILE)).ok()?).ok()?;
        slot.matches(tree).then_some(slot)
    }

    fn publish(&self, admin: &Path) -> Result<()> {
        let mut temp = NamedTempFile::new_in(admin)?;
        serde_json::to_writer(&mut temp, self)?;
        temp.persist_noclobber(admin.join(SLOT_FILE))?;
        Ok(())
    }
}

pub(super) fn registered(tree: &Worktree, admin: &Path) -> bool {
    Slot::load(tree, admin).is_some()
}

// Recheck the live index and files on every claim. Even ignored local data
// or an assume-unchanged entry disqualifies a slot. Never clean or reset it.
fn ready(tree: &Worktree, admin: &Path, head: &str) -> Result<bool> {
    if tree.locked
        || tree.head.as_deref() != Some(head)
        || !matches!(checkout(&tree.path)?, Checkout::Full)
    {
        return Ok(false);
    }
    check_idle(admin)?;
    let index = bytes(git(&tree.path).args(["ls-files", "-v", "--stage", "-z"]))?;
    if index.split(|&b| b == 0).any(|line| {
        !line.is_empty() && !line.starts_with(b"H 100") && !line.starts_with(b"H 120000 ")
    }) {
        return Ok(false);
    }
    let status = bytes(git(&tree.path).args([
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
            let usable = slot.head == pool.head && ready(tree, &admin, &pool.head).unwrap_or(false);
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
        };
        self.inspect_pool(&trees, &root, &mut pool);
        Ok((target, root, pool))
    }

    pub fn prewarm(&self, request: &Prewarm) -> Result<Pool> {
        if request.preview {
            let (_, _, mut pool) = self.plan_pool(request)?;
            pool.planned = Some(pool.shortfall());
            return Ok(pool);
        }
        // Only refillers wait on this lock. Always take it before the
        // assignment lock so queued watchers cannot block other clients.
        let refill = fs::File::options()
            .create(true)
            .append(true)
            .open(self.repo.common().join("infinite-forest-prewarm.lock"))?;
        refill.lock()?;
        let mut lock = self.repo.lock()?;
        let (target, root, mut pool) = self.plan_pool(request)?;
        // Bound this pass even when agents keep taking slots as we build.
        let missing = pool.shortfall();
        for _ in 0..missing {
            let slot = Slot::reserve(Self::destination(&root, "pool"), &target.head)?;
            drop(lock);
            let (tree, _) = self.repo.add(&target, &slot.path, None, true)?;
            let admin = self.repo.verify(&tree)?;

            lock = self.repo.lock()?;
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
            slot.publish(&admin)?;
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
    ) -> Result<Option<Worktree>> {
        for tree in trees {
            let Some((admin, slot)) = self.slot(tree, root) else {
                continue;
            };
            if slot.head != target.head
                || self.repo.directory().starts_with(&tree.path)
                || !ready(tree, &admin, &target.head).unwrap_or(false)
            {
                continue;
            }
            if !matches!(checkout(self.repo.directory())?, Checkout::Full) {
                return Ok(None);
            }
            let attached = self.repo.attach(target, &tree.path)?;
            ensure!(
                self.repo.verify(&attached)? == admin && slot.matches(&attached),
                "pool checkout changed during assignment"
            );
            fs::remove_file(admin.join(SLOT_FILE))?;
            return Ok(Some(attached));
        }
        Ok(None)
    }
}
