use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, TryLockError},
    io::ErrorKind,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use clap::Args;
use rmcp::schemars;
use serde::{Deserialize, Serialize};

use crate::fleet::Config;
use crate::git::{self, Repository, Worktree};
use crate::{cache, parallel, workspace};

mod incremental;
mod private;
mod reclaim;
pub use reclaim::{Reclaim, Reclaimed, reclaim};

#[derive(Args, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Storage {
    /// Restrict the scan to a local branch (default: all registered worktrees).
    pub branch: Option<String>,
    /// Include configured SSH hosts.
    #[arg(long)]
    #[serde(default)]
    pub all_hosts: bool,
    /// Reuse recent private-byte estimates for unchanged files.
    #[arg(long)]
    #[serde(default)]
    pub incremental: bool,
    /// Remeasure all files and replace the incremental cache.
    #[arg(long)]
    #[serde(default)]
    pub refresh: bool,
}

#[derive(Serialize, Deserialize, Default)]
pub struct Report {
    pub worktrees: Vec<Row>,
    pub total: Size,
    pub volumes: BTreeMap<u64, Volume>,
}

#[derive(Serialize, Deserialize)]
pub struct Row {
    #[serde(flatten)]
    pub tree: Worktree,
    pub usage: Option<Usage>,
    pub error: Option<String>,
    pub device: Option<u64>,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Volume {
    pub free_bytes: u64,
    pub allocated_bytes: u64,
    pub budget_bytes: Option<u64>,
    pub min_free_bytes: Option<u64>,
    pub excess_allocated_bytes: u64,
    pub free_shortfall_bytes: u64,
    pub over_budget: bool,
}

#[derive(Args, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Optimize {
    /// Show recommendations only. This command never removes files.
    #[arg(long)]
    #[serde(default)]
    pub preview: bool,
    /// Evaluate each configured machine using its own limits.
    #[arg(long)]
    #[serde(default)]
    pub all_hosts: bool,
    /// Reuse recent private-byte estimates for unchanged files.
    #[arg(long)]
    #[serde(default)]
    pub incremental: bool,
    /// Override the allocated workspace budget per volume.
    #[arg(long)]
    pub budget_gib: Option<u64>,
    /// Override the minimum free space on each volume.
    #[arg(long)]
    pub min_free_gib: Option<u64>,
}

impl Optimize {
    pub fn overrides(&self) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(value) = self.budget_gib {
            args.push(format!("--budget-gib={value}"));
        }
        if let Some(value) = self.min_free_gib {
            args.push(format!("--min-free-gib={value}"));
        }
        args
    }
}

fn configured(repo: &Repository, budget: Option<u64>, free: Option<u64>) -> Result<Config> {
    let mut config = Config::load(repo)?;
    config.budget_gib = budget.or(config.budget_gib);
    config.min_free_gib = free.or(config.min_free_gib);
    Ok(config)
}

#[derive(Serialize, Deserialize)]
pub struct Preview {
    pub volumes: BTreeMap<u64, Volume>,
    pub candidates: Vec<Candidate>,
    pub unavailable: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reused_files: Option<u64>,
}

#[derive(Serialize, Deserialize)]
pub struct Candidate {
    pub path: PathBuf,
    pub device: u64,
    pub cache: Size,
    pub over_budget: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reclaim: Option<reclaim::Plan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protected: Option<String>,
}

impl Volume {
    fn allow_reclaim(&self) -> Result<()> {
        ensure!(
            self.over_budget || (self.budget_bytes.is_none() && self.min_free_bytes.is_none()),
            "volume is within storage limits"
        );
        Ok(())
    }

    fn limits(&mut self, budget: Option<u64>, free: Option<u64>) {
        self.budget_bytes = budget.map(|v| v.saturating_mul(1 << 30));
        self.min_free_bytes = free.map(|v| v.saturating_mul(1 << 30));
        self.excess_allocated_bytes = self
            .allocated_bytes
            .saturating_sub(self.budget_bytes.unwrap_or(u64::MAX));
        self.free_shortfall_bytes = self
            .min_free_bytes
            .unwrap_or_default()
            .saturating_sub(self.free_bytes);
        self.over_budget = self.excess_allocated_bytes > 0 || self.free_shortfall_bytes > 0;
    }
}

pub fn preview(repo: &Repository, request: &Optimize) -> Result<Preview> {
    let config = configured(repo, request.budget_gib, request.min_free_gib)?;
    let report = scan(repo, None, &config, request.incremental, false)?;
    let mut reused = 0;
    let mut eligible = Vec::new();
    let mut unavailable = Vec::new();
    for row in report.worktrees {
        let (Some(usage), Some(device)) = (row.usage, row.device) else {
            unavailable.push(row.tree.path);
            continue;
        };
        reused += usage.reused_files.unwrap_or_default();
        if usage.complete_and_unlocked() && !row.tree.primary && !row.tree.locked {
            eligible.push((row.tree, device, usage.cargo_cache));
        }
    }
    let plans = parallel::map(eligible, |(tree, device, cache)| -> Result<_> {
        let Some(marker) = workspace::idle(repo, &tree)? else {
            return Ok(None);
        };
        let volume = &report.volumes[&device];
        let (reclaim, protected) = match reclaim::plan(&tree, &marker, volume) {
            Ok(plan) => (Some(plan), None),
            Err(error) => (None, Some(format!("{error:#}"))),
        };
        Ok(Some(Candidate {
            path: tree.path,
            device,
            cache,
            over_budget: volume.over_budget,
            reclaim,
            protected,
        }))
    });
    let mut candidates = plans
        .into_iter()
        .filter_map(Result::transpose)
        .collect::<Result<Vec<_>>>()?;
    candidates.sort_by_key(|item| {
        let volume = &report.volumes[&item.device];
        let size = item.reclaim.as_ref().map_or(item.cache, |plan| plan.size);
        let priority = if volume.free_shortfall_bytes > 0 {
            size.private_bytes.unwrap_or_default()
        } else {
            size.allocated_bytes
        };
        std::cmp::Reverse((
            item.over_budget,
            item.reclaim.is_some(),
            priority,
            size.allocated_bytes,
        ))
    });
    Ok(Preview {
        volumes: report.volumes,
        candidates,
        unavailable,
        reused_files: request.incremental.then_some(reused),
    })
}

#[derive(Serialize, Deserialize, Clone, Copy)]
pub struct Size {
    pub files: u64,
    pub logical_bytes: u64,
    pub allocated_bytes: u64,
    pub private_bytes: Option<u64>,
}

impl Default for Size {
    fn default() -> Self {
        Self {
            files: 0,
            logical_bytes: 0,
            allocated_bytes: 0,
            private_bytes: Some(0),
        }
    }
}

impl Size {
    fn add(&mut self, other: Self) {
        self.files += other.files;
        self.logical_bytes += other.logical_bytes;
        self.allocated_bytes += other.allocated_bytes;
        self.private_bytes = self
            .private_bytes
            .zip(other.private_bytes)
            .and_then(|(a, b)| a.checked_add(b));
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct Usage {
    pub total: Size,
    pub tracked: Size,
    pub untracked: Size,
    pub ignored: Size,
    pub cargo_cache: Size,
    pub cargo_artifacts: Size,
    pub cargo_activity: Activity,
    pub skipped: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reused_files: Option<u64>,
}

#[derive(Default, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    NoLockObserved,
    #[default]
    Unknown,
    Locked,
}

impl Activity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::NoLockObserved => "no lock observed",
            Self::Locked => "locked",
        }
    }
}

// Precedence for aliases of one inode. Cargo frequently hard-links a binary
// in deps/ to the final executable at the root of its profile.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Ignored,
    Cache,
    Artifact,
    Untracked,
    Tracked,
}

impl Usage {
    fn complete_and_unlocked(&self) -> bool {
        self.cargo_cache.files > 0
            && self.cargo_activity == Activity::NoLockObserved
            && self.skipped == 0
    }

    fn add(&mut self, kind: Kind, size: Size) {
        self.total.add(size);
        match kind {
            Kind::Tracked => &mut self.tracked,
            Kind::Untracked => &mut self.untracked,
            Kind::Ignored => &mut self.ignored,
            Kind::Cache => &mut self.cargo_cache,
            Kind::Artifact => &mut self.cargo_artifacts,
        }
        .add(size);
    }
}

fn cargo_lock(name: &Path) -> bool {
    name.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|name| cache::PROFILE_LOCKS.contains(&name))
}

fn activity(path: &Path) -> Activity {
    let Ok(lock) = cache::open(path) else {
        return Activity::Unknown;
    };
    match lock.try_lock() {
        Ok(()) => Activity::NoLockObserved,
        Err(TryLockError::WouldBlock) => Activity::Locked,
        Err(_) => Activity::Unknown,
    }
}

fn ignored_kind(path: &Path, profile: bool, in_cache: bool, meta: &fs::Metadata) -> Kind {
    if in_cache {
        Kind::Cache
    } else if profile
        && meta.is_file()
        && (meta.permissions().mode() & 0o111 != 0
            || matches!(
                path.extension().and_then(|s| s.to_str()),
                Some("rlib" | "dylib" | "so" | "a")
            ))
    {
        Kind::Artifact
    } else {
        Kind::Ignored
    }
}

type Inode = (u64, u64);

struct Measurement {
    device: u64,
    free_bytes: u64,
    usage: Usage,
    links: HashMap<Inode, (Kind, Size)>,
}

fn measure(root: &Path, device: u64, mut cache: Option<incremental::Cache>) -> Result<Measurement> {
    let fs = rustix::fs::statvfs(root)?;
    let tracked = git::files(root, &["--cached", "--sparse"])?;
    let ignored = git::files(
        root,
        &["--others", "--ignored", "--exclude-standard", "--directory"],
    )?;
    let mut usage = Usage::default();
    let mut locks: Option<Activity> = None;
    let mut links: HashMap<Inode, (Kind, Size)> = HashMap::new();
    let mut cache_roots = HashSet::new();
    let mut pending = vec![(PathBuf::new(), false, false)];
    while let Some((dir, in_cache, excluded)) = pending.pop() {
        let absolute = root.join(&dir);
        let mut has_lock = false;
        let mut entries = Vec::new();
        for entry in fs::read_dir(&absolute)? {
            let entry = entry?;
            let name = entry.file_name();
            if name == ".git" {
                continue;
            }
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    usage.skipped += 1;
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            let path = dir.join(name);
            // Never charge a nested mount's files to the checkout volume.
            if meta.dev() != device {
                usage.skipped += 1;
                continue;
            }
            if cargo_lock(&path) {
                let state = if meta.is_file() && !tracked.contains(&path) {
                    has_lock = true;
                    activity(&entry.path())
                } else {
                    Activity::Unknown
                };
                locks = locks.max(Some(state));
            }
            entries.push((path, meta));
        }
        let mut profile = false;
        if has_lock {
            let dirs = cache::directories(&absolute)?;
            profile = !dirs.is_empty();
            cache_roots.extend(dirs.iter().map(|d| dir.join(d)));
        }
        for (path, meta) in entries {
            let excluded = excluded || ignored.contains(&path);
            if meta.is_dir() {
                if root.join(&path).join(".git").try_exists()? {
                    usage.skipped += 1;
                } else {
                    let cached = in_cache || cache_roots.contains(&path);
                    pending.push((path, cached, excluded));
                }
                continue;
            }
            // DirEntry::metadata does not follow symlinks on Unix.
            if !meta.is_file() && !meta.is_symlink() {
                usage.skipped += 1;
                continue;
            }
            let kind = if tracked.contains(&path) {
                Kind::Tracked
            } else if excluded {
                ignored_kind(&path, profile, in_cache, &meta)
            } else {
                Kind::Untracked
            };
            let mut size = || Size {
                files: 1,
                logical_bytes: meta.len(),
                allocated_bytes: meta.blocks() * 512,
                private_bytes: match &mut cache {
                    Some(cache) => cache.bytes(root, &path, &meta),
                    None => private::bytes(&root.join(&path), &meta),
                },
            };
            if meta.nlink() > 1 {
                let link = links
                    .entry((meta.dev(), meta.ino()))
                    .or_insert_with(|| (kind, size()));
                link.0 = link.0.max(kind);
            } else {
                usage.add(kind, size());
            }
        }
    }
    usage.cargo_activity = locks.unwrap_or_default();
    usage.reused_files = cache.map(incremental::Cache::finish);
    Ok(Measurement {
        device,
        free_bytes: fs.f_bavail.saturating_mul(fs.f_frsize),
        usage,
        links,
    })
}

pub fn report(repo: &Repository, request: &Storage) -> Result<Report> {
    ensure!(
        !request.incremental || !request.refresh,
        "choose incremental or refresh"
    );
    let config = Config::load(repo)?;
    let report = scan(
        repo,
        request.branch.as_deref(),
        &config,
        request.incremental,
        request.refresh,
    )?;
    ensure!(
        request.all_hosts || !report.worktrees.is_empty(),
        "no checkout for that branch"
    );
    Ok(report)
}

// Check the volume where the next checkout would actually live. The common
// case is a single statvfs; only an explicit workspace budget needs a scan.
pub(crate) fn refill_pressure(repo: &Repository, root: &Path) -> Result<Option<String>> {
    let config = Config::load(repo)?;
    let minimum = config.min_free_gib.unwrap_or(5);
    let fs = rustix::fs::statvfs(root)?;
    if fs.f_bavail.saturating_mul(fs.f_frsize) <= minimum.saturating_mul(1 << 30) {
        return Ok(Some(format!("at or below {minimum} GiB of free space")));
    }
    if let Some(budget) = config.budget_gib {
        let device = root.metadata()?.dev();
        let report = scan(repo, None, &config, false, false)?;
        let allocated = report.volumes.get(&device).map_or(0, |v| v.allocated_bytes);
        if allocated >= budget.saturating_mul(1 << 30) {
            return Ok(Some(format!("reached {budget} GiB workspace budget")));
        }
        if report.worktrees.iter().any(|row| {
            !row.tree.bare
                && !row.tree.missing
                && (row.error.is_some()
                    || (row.device == Some(device)
                        && row.usage.as_ref().is_some_and(|u| u.skipped > 0)))
        }) {
            return Ok(Some("incomplete workspace measurement".to_string()));
        }
    }
    Ok(None)
}

fn scan(
    repo: &Repository,
    branch: Option<&str>,
    config: &Config,
    incremental: bool,
    refresh: bool,
) -> Result<Report> {
    let mut trees = repo.worktrees()?;
    if let Some(branch) = branch {
        trees.retain(|tree| tree.branch.as_deref() == Some(branch));
    }
    let scans = parallel::map(trees, |tree| {
        let scan = repo.verify(&tree).and_then(|admin| {
            let root = tree.path.metadata()?;
            let cache = (incremental || refresh)
                .then(|| incremental::Cache::open(&admin, &root, repo.common(), refresh));
            measure(&tree.path, root.dev(), cache).context("cannot measure checkout")
        });
        (tree, scan)
    });

    // Merge in Git order. Each row counts its own hard links once, but only
    // the first row containing an inode charges it to the repository and volume.
    let mut report = Report::default();
    let mut seen = HashSet::new();
    for (tree, scan) in scans {
        let (device, usage, error) = match scan {
            Ok(Measurement {
                device,
                free_bytes,
                mut usage,
                links,
            }) => {
                let before = report.total.allocated_bytes;
                report.total.add(usage.total);
                for (inode, (kind, size)) in links {
                    usage.add(kind, size);
                    if seen.insert(inode) {
                        report.total.add(size);
                    }
                }
                let volume = report.volumes.entry(device).or_insert(Volume {
                    free_bytes,
                    ..Volume::default()
                });
                volume.allocated_bytes += report.total.allocated_bytes - before;
                (Some(device), Some(usage), None)
            }
            Err(err) => (None, None, Some(format!("{err:#}"))),
        };
        report.worktrees.push(Row {
            tree,
            usage,
            error,
            device,
        });
    }
    for volume in report.volumes.values_mut() {
        volume.limits(
            config.budget_gib.filter(|_| branch.is_none()),
            config.min_free_gib,
        );
    }
    Ok(report)
}
