use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, TryLockError},
    io::ErrorKind,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use clap::Args;
use rmcp::schemars;
use serde::{Deserialize, Serialize};

use crate::cache;
use crate::git::{self, Repository, Worktree};

mod private;

#[derive(Args, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Storage {
    /// Restrict the scan to a local branch (default: all registered worktrees).
    branch: Option<String>,
}

#[derive(Serialize, Default)]
pub struct Report {
    pub worktrees: Vec<Row>,
    pub total: Size,
}

#[derive(Serialize)]
pub struct Row {
    #[serde(flatten)]
    pub tree: Worktree,
    pub usage: Option<Usage>,
    pub error: Option<String>,
}

#[derive(Serialize, Clone, Copy)]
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
            .map(|(a, b)| a + b);
    }
}

#[derive(Default, Serialize)]
pub struct Usage {
    pub total: Size,
    pub tracked: Size,
    pub untracked: Size,
    pub ignored: Size,
    pub cargo_cache: Size,
    pub cargo_artifacts: Size,
    pub cargo_activity: Activity,
    pub skipped: u64,
}

#[derive(Default, Serialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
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
    matches!(
        name.file_name().and_then(|s| s.to_str()),
        Some(".cargo-lock" | ".cargo-build-lock" | ".cargo-artifact-lock")
    )
}

fn activity(path: &Path) -> Activity {
    let Ok(lock) = File::open(path) else {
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

fn measure(root: &Path, seen: &mut HashSet<Inode>, total: &mut Size) -> Result<Usage> {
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
            if entry.file_name() == ".git" {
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
            let path = dir.join(entry.file_name());
            if meta.is_file() && cargo_lock(&path) && !tracked.contains(&path) {
                locks = locks.max(Some(activity(&entry.path())));
                has_lock = true;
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
            let size = Size {
                files: 1,
                logical_bytes: meta.len(),
                allocated_bytes: meta.blocks() * 512,
                private_bytes: private::bytes(&root.join(&path), &meta),
            };
            if meta.nlink() > 1 {
                let link = links
                    .entry((meta.dev(), meta.ino()))
                    .or_insert((kind, size));
                link.0 = link.0.max(kind);
            } else {
                usage.add(kind, size);
            }
        }
    }
    // Each row stands alone; only the repository total deduplicates across rows.
    usage.cargo_activity = locks.unwrap_or_default();
    total.add(usage.total);
    for (inode, (kind, size)) in links {
        usage.add(kind, size);
        if seen.insert(inode) {
            total.add(size);
        }
    }
    Ok(usage)
}

pub fn report(repo: &Repository, request: Storage) -> Result<Report> {
    let mut report = Report::default();
    let mut seen = HashSet::new();
    for tree in repo.worktrees()? {
        if request.branch.is_some() && tree.branch != request.branch {
            continue;
        }
        let scan = repo.verify(&tree).and_then(|_| {
            measure(&tree.path, &mut seen, &mut report.total).context("cannot measure checkout")
        });
        let (usage, error) = match scan {
            Ok(usage) => (Some(usage), None),
            Err(err) => (None, Some(format!("{err:#}"))),
        };
        report.worktrees.push(Row { tree, usage, error });
    }
    ensure!(!report.worktrees.is_empty(), "no checkout for that branch");
    Ok(report)
}
