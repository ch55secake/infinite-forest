use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use anyhow::{Result, ensure};
use clap::Args;
use rmcp::schemars;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use super::{RECORD_FILE, Workspaces};
use crate::git::{Checkout, Target, Worktree, bytes, check_idle, checkout, git};
use crate::parallel;

const SLOT_FILE: &str = "infinite-forest-pool-v1.json";
const LIMIT: usize = 8;

#[derive(Args, Deserialize, schemars::JsonSchema)]
#[group(skip)]
#[serde(deny_unknown_fields)]
pub struct Prewarm {
    /// Number of ready checkouts to keep at this revision (1-8, default 2).
    #[arg(long)]
    count: Option<usize>,
    /// Prepare full checkouts of this commit (default HEAD).
    #[arg(long)]
    base: Option<String>,
}

#[derive(Serialize, PartialEq)]
pub struct Pool {
    pub head: String,
    pub requested: usize,
    pub created: usize,
    pub ready: Vec<PathBuf>,
    pub unavailable: Vec<PathBuf>,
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

    fn save(tree: &Worktree, admin: &Path, head: &str) -> Result<()> {
        let meta = tree.path.symlink_metadata()?;
        let slot = Self {
            path: tree.path.clone(),
            device: meta.dev(),
            inode: meta.ino(),
            head: head.to_owned(),
        };
        let mut temp = NamedTempFile::new_in(admin)?;
        serde_json::to_writer(&mut temp, &slot)?;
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

    pub fn prewarm(&self, request: &Prewarm) -> Result<Pool> {
        let requested = request.count.unwrap_or(2);
        ensure!(
            (1..=LIMIT).contains(&requested),
            "choose a count from 1 to {LIMIT}"
        );
        let _lock = self.repo.lock()?;
        let trees = self.repo.worktrees()?;
        ensure!(
            matches!(checkout(self.repo.directory())?, Checkout::Full),
            "prewarm from a full checkout"
        );
        let target = self.repo.target(None, request.base.as_deref())?;
        let root = self.root(&trees)?;
        let mut pool = Pool {
            head: target.head.clone(),
            requested,
            created: 0,
            ready: Vec::new(),
            unavailable: Vec::new(),
        };
        let slots = parallel::map(trees, |tree| {
            let (admin, slot) = self.slot(&tree, &root)?;
            let usable =
                slot.head == target.head && ready(&tree, &admin, &target.head).unwrap_or(false);
            Some((tree.path, usable))
        });
        for (path, usable) in slots.into_iter().flatten() {
            if usable {
                pool.ready.push(path);
            } else {
                pool.unavailable.push(path);
            }
        }
        while pool.ready.len() < requested && pool.ready.len() + pool.unavailable.len() < LIMIT {
            let path = Self::destination(&root, "pool");
            let (tree, _) = self.repo.add(&target, &path, None, true)?;
            let admin = self.repo.verify(&tree)?;
            ensure!(
                ready(&tree, &admin, &target.head)?,
                "new checkout is not clean and full; inspect {}",
                path.display()
            );
            Slot::save(&tree, &admin, &target.head)?;
            pool.ready.push(path);
            pool.created += 1;
        }
        pool.ready.sort();
        Ok(pool)
    }

    // Called under the same repository lock as prewarm and assignment writes.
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
