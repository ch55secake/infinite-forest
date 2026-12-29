use std::{
    env, fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Instant,
};

use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use rmcp::schemars;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use uuid::Uuid;

use crate::git::{self, Checkout, Repository, Worktree};
use crate::storage::{self, Optimize, Preview, Report, Storage};
use crate::{
    cache,
    fleet::{Fleet, List, Scan, Scope},
    parallel,
    review::{self, Review, Reviewed},
};

pub(crate) mod codex;
mod pool;
mod run;
mod stats;
mod transfer;
pub use pool::{Automatic, Prewarm};
pub use run::Run;
pub use stats::Client;
pub use transfer::Move;

#[derive(Args, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Acquire {
    /// Local branch name. A missing branch will be created.
    branch: String,
    /// Unique caller session ID. Reuse it when retrying the same request.
    #[arg(long, env = "FOREST_SESSION")]
    session: String,
    /// Starting revision for a new branch (default: HEAD).
    #[arg(long)]
    base: Option<String>,
    /// Check out selected directories (repeatable). With no directories, start with root files only.
    #[arg(long, num_args = 0..=1, value_name = "DIR")]
    sparse: Option<Vec<String>>,
    /// Let Git write every file instead of sharing unchanged data on supported filesystems.
    #[arg(long)]
    #[serde(default)]
    no_copy_on_write: bool,
    /// Clone compatible Cargo debug caches from the trusted calling checkout.
    #[arg(long, conflicts_with = "no_copy_on_write")]
    #[serde(default)]
    warm: bool,
}

#[derive(Args, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Recover {
    /// Branch reserved by this session.
    branch: String,
    /// Original writer's session ID.
    #[arg(long, env = "FOREST_SESSION")]
    session: String,
}

#[derive(Serialize)]
pub struct Recovered {
    pub path: PathBuf,
    branch: String,
    session: String,
    pub assignment: String,
    base: Option<String>,
}

#[derive(Args, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Expand {
    /// Assignment ID returned by acquire.
    assignment: String,
    /// Repository-relative directories to add to the checkout.
    #[arg(value_name = "DIR")]
    #[serde(default)]
    directories: Vec<String>,
    /// Materialize the full checkout instead of adding individual directories.
    #[arg(long, conflicts_with = "directories")]
    #[serde(default)]
    all: bool,
}

#[derive(Args, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Release {
    /// Assignment ID returned by acquire.
    assignment: String,
}

#[derive(Serialize, Deserialize)]
pub struct Inventory {
    pub worktrees: Vec<Entry>,
}

impl Inventory {
    pub(crate) fn read(repo: &Repository) -> Result<Self> {
        let entries = parallel::map(repo.worktrees()?, |tree| Entry::inspect(repo, tree));
        Ok(Self {
            worktrees: entries.into_iter().collect::<Result<_>>()?,
        })
    }
}

#[derive(Serialize, Deserialize)]
pub struct Entry {
    #[serde(flatten)]
    pub tree: Worktree,
    pub managed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pooled: bool,
    pub session: Option<String>,
    pub checkout: Option<Checkout>,
}

impl Entry {
    pub(crate) fn inspect(repo: &Repository, tree: Worktree) -> Result<Self> {
        let (record, pooled, checkout) = match repo.verify(&tree) {
            Ok(admin) => (
                Record::load(&tree, &admin)?,
                pool::registered(&tree, &admin),
                git::checkout(&tree.path).ok(),
            ),
            Err(_) => (None, false, None),
        };
        Ok(Self {
            tree,
            managed: record.is_some() || pooled,
            pooled,
            session: record.and_then(|r| r.writer.map(|w| w.session)),
            checkout,
        })
    }
}

#[derive(Serialize)]
pub struct Acquired {
    pub path: PathBuf,
    branch: String,
    head: String,
    pub assignment: String,
    created: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub prewarmed: bool,
    pub checkout: Checkout,
    pub cloned: git::Cloned,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warm: Option<cache::Warm>,
}

#[derive(Serialize)]
pub struct Expanded {
    pub path: PathBuf,
    pub checkout: Checkout,
}

#[derive(Serialize)]
pub struct Released {
    pub path: PathBuf,
    branch: String,
}

#[derive(Deserialize, Serialize)]
struct Assignment {
    id: String,
    session: String,
    base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    moved_from: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Record {
    branch: String,
    device: u64,
    inode: u64,
    writer: Option<Assignment>,
}

const RECORD_FILE: &str = "infinite-forest-v1.json";

impl Record {
    // Use the existing registrations only to choose which branch to try first.
    // A stale hint cannot grant ownership or prevent the normal search.
    fn branch_hint(repo: &Repository, assignment: &str) -> Option<String> {
        let entries = fs::read_dir(repo.common().join("worktrees")).ok()?;
        entries.filter_map(Result::ok).find_map(|entry| {
            if !entry.file_type().ok()?.is_dir() {
                return None;
            }
            let path = entry.path().join(RECORD_FILE);
            if !path.symlink_metadata().ok()?.is_file() {
                return None;
            }
            let record: Self = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
            (record.writer?.id == assignment).then_some(record.branch)
        })
    }

    fn load(tree: &Worktree, admin: &Path) -> Result<Option<Self>> {
        let path = admin.join(RECORD_FILE);
        if tree.primary || !path.try_exists()? {
            return Ok(None);
        }
        let record: Self = serde_json::from_slice(&fs::read(&path)?)
            .with_context(|| format!("invalid workspace record: {}", path.display()))?;
        let metadata = tree.path.symlink_metadata()?;
        if !metadata.is_dir()
            || metadata.dev() != record.device
            || metadata.ino() != record.inode
            || tree.branch.as_ref() != Some(&record.branch)
        {
            return Ok(None);
        }
        Ok(Some(record))
    }

    fn save(&self, admin: &Path) -> Result<()> {
        let mut temp = NamedTempFile::new_in(admin)?;
        serde_json::to_writer(&mut temp, self)?;
        temp.as_file().sync_all()?;
        temp.persist(admin.join(RECORD_FILE))?;
        Ok(())
    }
}

// The record is replaced atomically on every acquire and release. Bind a
// cache plan to this particular idle period, even if HEAD never changes.
pub(crate) fn idle(repo: &Repository, tree: &Worktree) -> Result<Option<fs::Metadata>> {
    if tree.primary || tree.locked || tree.branch.is_none() {
        return Ok(None);
    }
    let Ok(admin) = repo.verify(tree) else {
        return Ok(None);
    };
    let Ok(marker) = admin.join(RECORD_FILE).symlink_metadata() else {
        return Ok(None);
    };
    if !marker.is_file()
        || Record::load(tree, &admin)?.is_none_or(|record| record.writer.is_some())
        || run::check_stopped(&admin).is_err()
        || git::check_idle(&admin).is_err()
    {
        return Ok(None);
    }
    Ok(Some(marker))
}

#[derive(Clone)]
pub struct Workspaces {
    repo: Repository,
    root: Option<PathBuf>,
}

impl Workspaces {
    pub fn open(directory: &Path, root: Option<PathBuf>) -> Result<Self> {
        Ok(Self {
            repo: Repository::open(directory)?,
            root,
        })
    }

    pub fn inspect(&self, request: List) -> Result<Scope<Inventory>> {
        Scope::collect(
            &self.repo,
            request.all_hosts,
            Inventory::read(&self.repo)?,
            &["list"],
        )
    }

    pub fn fleet(&self, request: Fleet) -> Result<Scope<Scan>> {
        request.inspect(self.repo.directory())
    }

    pub fn storage(&self, request: Storage) -> Result<Scope<Report>> {
        let mut args = vec!["storage"];
        if request.incremental {
            args.push("--incremental");
        }
        if request.refresh {
            args.push("--refresh");
        }
        if let Some(branch) = request.branch.as_deref() {
            args.extend(["--", branch]);
        }
        Scope::collect(
            &self.repo,
            request.all_hosts,
            storage::report(&self.repo, &request)?,
            &args,
        )
    }

    pub fn optimize(&self, request: Optimize) -> Result<Scope<Preview>> {
        let budget = request.budget_gib.map(|n| n.to_string());
        let free = request.min_free_gib.map(|n| n.to_string());
        let mut args = vec!["optimize", "--preview"];
        if request.incremental {
            args.push("--incremental");
        }
        if let Some(value) = budget.as_deref() {
            args.extend(["--budget-gib", value]);
        }
        if let Some(value) = free.as_deref() {
            args.extend(["--min-free-gib", value]);
        }
        let preview = storage::preview(&self.repo, &request)?;
        Scope::collect(&self.repo, request.all_hosts, preview, &args)
    }

    pub fn reclaim(&self, request: storage::Reclaim) -> Result<storage::Reclaimed> {
        storage::reclaim(&self.repo, request)
    }

    pub fn review(&self, request: Review) -> Result<Reviewed> {
        review::review(&self.repo, request)
    }

    fn root(&self, trees: &[Worktree], create: bool) -> Result<PathBuf> {
        let root = match &self.root {
            Some(root) => std::path::absolute(root)?,
            None => PathBuf::from(env::var_os("HOME").context("set HOME or pass --root")?)
                .join(".forest/worktrees"),
        };
        let outside = |root: &Path| {
            ensure!(
                !trees.iter().any(|tree| root.starts_with(&tree.path)),
                "choose a --root outside the repository's existing checkouts"
            );
            Ok(())
        };
        outside(&root)?;
        if create {
            fs::create_dir_all(&root)?;
        } else if !root.try_exists()? {
            return Ok(root);
        }
        let root = root.canonicalize()?;
        outside(&root)?;
        Ok(root)
    }

    fn destination(root: &Path, branch: &str) -> PathBuf {
        let slug: String = branch
            .chars()
            .take(60)
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || ch == '-' {
                    ch
                } else {
                    '_'
                }
            })
            .collect();
        root.join(format!(
            "{slug}-{}",
            &Uuid::new_v4().simple().to_string()[..12]
        ))
    }

    pub fn acquire(&self, request: Acquire, client: Client) -> Result<Acquired> {
        let _lock = self.repo.lock()?;
        self.acquire_locked(request, None, client)
    }

    fn existing<'a>(trees: &'a [Worktree], branch: &str) -> Result<Option<&'a Worktree>> {
        let mut matches = trees.iter().filter(|t| t.branch.as_deref() == Some(branch));
        let tree = matches.next();
        ensure!(
            matches.next().is_none(),
            "multiple worktrees have branch {branch}"
        );
        Ok(tree)
    }

    // A reconnect must not create a checkout or take an idle assignment.
    pub fn recover(&self, request: Recover) -> Result<Recovered> {
        let _lock = self.repo.lock()?;
        let trees = self.repo.worktrees()?;
        let tree = Self::existing(&trees, &request.branch)?.context("branch is not checked out")?;
        ensure!(!tree.locked, "worktree is locked");
        let admin = self.repo.verify(tree)?;
        let writer = Record::load(tree, &admin)?
            .and_then(|record| record.writer)
            .filter(|writer| writer.session == request.session)
            .context("no matching assignment for this session")?;
        Ok(Recovered {
            path: tree.path.clone(),
            branch: request.branch,
            session: writer.session,
            assignment: writer.id,
            base: writer.base,
        })
    }

    fn acquire_locked(
        &self,
        request: Acquire,
        incoming: Option<&transfer::Transfer>,
        client: Client,
    ) -> Result<Acquired> {
        let start = Instant::now();
        let client = client.for_session(&request.session);
        let Acquire {
            branch,
            session,
            base,
            sparse,
            no_copy_on_write,
            warm,
        } = request;
        ensure!(!warm || !no_copy_on_write, "warming requires copy-on-write");
        ensure!(
            !session.trim().is_empty() && !session.contains(char::is_control),
            "supply a non-empty session ID without control characters"
        );
        // Both are read-only. An existing checkout uses its own live state,
        // so only consume the target resolution for a new checkout.
        let (trees, target) = parallel::join(
            || self.repo.worktrees(),
            || self.repo.target(Some(&branch), base.as_deref()),
        );
        let trees = trees?;
        let existing = Self::existing(&trees, &branch)?;
        let created = existing.is_none();
        let pool_eligible = incoming.is_none() && sparse.is_none() && !no_copy_on_write;
        let mut prewarmed = false;
        let new_tree;
        let mut cloned = git::Cloned::default();
        let (tree, admin, mut record) = if let Some(tree) = existing {
            ensure!(
                !tree.locked && !tree.missing && !tree.prunable,
                "locked or missing worktree: {}",
                tree.path.display()
            );
            let admin = self.repo.verify(tree)?;
            let record = Record::load(tree, &admin)?.with_context(|| {
                format!(
                    "branch {branch} is already checked out at {} outside Infinite Forest's control",
                    tree.path.display()
                )
            })?;
            (tree, admin, record)
        } else {
            let target = target?;
            let root = self.root(&trees, true)?;
            let admin;
            if pool_eligible
                && let Some((tree, dir)) = self.take_prewarmed(&trees, &root, &target)?
            {
                new_tree = tree;
                admin = dir;
                prewarmed = true;
            } else {
                let path = Self::destination(&root, &branch);
                (new_tree, cloned) =
                    self.repo
                        .add(&target, &path, sparse.as_deref(), !no_copy_on_write)?;
                admin = self.repo.admin(&new_tree.path)?;
            }
            let metadata = new_tree.path.symlink_metadata()?;
            let record = Record {
                branch: branch.clone(),
                device: metadata.dev(),
                inode: metadata.ino(),
                writer: None,
            };
            (&new_tree, admin, record)
        };
        let head = tree.head.clone().context("checkout has no HEAD")?;
        if let Some(incoming) = incoming {
            if created {
                incoming.restore(&tree.path)?;
            } else {
                ensure!(
                    record.writer.as_ref().and_then(|w| w.moved_from.as_ref())
                        == Some(&incoming.assignment),
                    "destination already has this branch checked out"
                );
            }
            incoming.verify(&tree.path)?;
        }
        let checkout = if prewarmed {
            // attach already verified the live selection after checkout hooks.
            Checkout::Full
        } else {
            git::checkout(&tree.path)?
        };
        if let Some(directories) = &sparse {
            if !created {
                git::check_directories(&tree.path, "HEAD", directories)?;
            }
            ensure!(
                checkout.covers(directories),
                "checkout excludes requested directories; acquire without --sparse, then expand"
            );
        }
        let new_assignment = record.writer.is_none();
        let assignment = if let Some(writer) = record.writer.as_ref() {
            ensure!(
                writer.session == session,
                "{branch} is busy in another session"
            );
            run::check_stopped(&admin)?;
            ensure!(
                incoming.is_some() || writer.base == base,
                "retry with the original base"
            );
            writer.id.clone()
        } else {
            ensure!(
                created || base.is_none(),
                "branch {branch} already exists; omit --base"
            );
            let id = Uuid::new_v4().to_string();
            record.writer = Some(Assignment {
                id: id.clone(),
                session,
                base: if incoming.is_some() { None } else { base },
                moved_from: incoming.map(|t| t.assignment.clone()),
            });
            record.save(&admin)?;
            id
        };
        let warm = (warm && created).then(|| cache::warm(&self.repo, &tree.path, &head));
        let claim = Acquired {
            path: tree.path.clone(),
            branch,
            head,
            assignment,
            created: created && !prewarmed,
            prewarmed,
            checkout,
            cloned,
            warm,
        };
        if new_assignment {
            // A metrics failure must never hide an already committed assignment.
            let _ = self.observe(client, &claim, start.elapsed());
            if created
                && pool_eligible
                && matches!(claim.checkout, Checkout::Full)
                && pool::demand::record(&self.repo, &claim).is_ok()
            {
                let _ = self.schedule_refill(&claim);
            }
        }
        Ok(claim)
    }

    fn assigned(&self, assignment: &str) -> Result<(Worktree, PathBuf, Record)> {
        let mut trees = self.repo.worktrees()?;
        if trees.len() > 2
            && let Some(branch) = Record::branch_hint(&self.repo, assignment)
        {
            trees.sort_by_key(|tree| tree.branch.as_ref() != Some(&branch));
        }
        for tree in trees {
            if tree.primary {
                continue;
            }
            if let Ok(admin) = self.repo.verify(&tree)
                && let Some(record) = Record::load(&tree, &admin)?
                && record.writer.as_ref().is_some_and(|w| w.id == assignment)
            {
                return Ok((tree, admin, record));
            }
        }
        bail!("assignment is unknown, already released, or its checkout changed")
    }

    pub fn expand(&self, request: Expand) -> Result<Expanded> {
        ensure!(
            request.all == request.directories.is_empty(),
            "supply directories or --all"
        );
        let _lock = self.repo.lock()?;
        let (tree, _, _) = self.assigned(&request.assignment)?;
        ensure!(!tree.locked, "worktree is locked");
        let checkout = git::expand(&tree.path, &request.directories, request.all)?;
        Ok(Expanded {
            path: tree.path,
            checkout,
        })
    }

    pub fn release(&self, request: Release) -> Result<Released> {
        let _lock = self.repo.lock()?;
        self.release_locked(request)
    }

    fn release_locked(&self, request: Release) -> Result<Released> {
        let (tree, admin, mut record) = self.assigned(&request.assignment)?;
        run::check_stopped(&admin)?;
        record.writer = None;
        record.save(&admin)?;
        Ok(Released {
            path: tree.path,
            branch: record.branch,
        })
    }
}
