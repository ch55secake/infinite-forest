use std::{
    collections::HashMap,
    fs::{File, Metadata},
    hash::{DefaultHasher, Hash, Hasher},
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use clap::Args;
use rmcp::schemars;
use rustix::fs::{AtFlags, Dir, FlockOperation, Mode, OFlags, fcntl_lock, openat, unlinkat};
use serde::{Deserialize, Serialize};

use super::{Size, Volume, configured, incremental::Stamp, private};
use crate::git::{self, Repository, Worktree};
use crate::{cache, workspace};

#[derive(Args, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Reclaim {
    /// Exact local plan ID from optimize --preview.
    plan: String,
    /// Repeat the workspace budget override used in the preview.
    #[arg(long)]
    budget_gib: Option<u64>,
    /// Repeat the minimum free-space override used in the preview.
    #[arg(long)]
    min_free_gib: Option<u64>,
}

#[derive(Serialize, Deserialize)]
pub struct Plan {
    pub id: String,
    pub sessions: usize,
    /// Native objects with another name outside the sessions, excluded from size.
    #[serde(default)]
    pub retained_objects: usize,
    pub size: Size,
}

#[derive(Serialize)]
pub struct Reclaimed {
    pub path: PathBuf,
    pub removed: Plan,
    pub free_before: u64,
    pub free_after: u64,
}

// Only operate on individual names relative to pinned, same-volume directories.
// Neither an old preview nor a caller can supply a path to unlink.
fn open(parent: &File, name: &str, flags: OFlags) -> Result<File> {
    let file = File::from(openat(
        parent,
        name,
        flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOCTTY,
        Mode::empty(),
    )?);
    let meta = file.metadata()?;
    ensure!(
        meta.dev() == parent.metadata()?.dev()
            && (flags.contains(OFlags::DIRECTORY) || meta.is_file()),
        "unexpected cache entry: {name}"
    );
    Ok(file)
}

fn entries(dir: &File) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_str()?;
        if name != "." && name != ".." {
            names.push(name.to_string());
        }
    }
    names.sort_unstable();
    Ok(names)
}

fn lock(dir: &File, name: &str, rustc: bool) -> Result<File> {
    let file = open(dir, name, OFlags::RDWR)?;
    let meta = file.metadata()?;
    ensure!(
        meta.nlink() == 1 && meta.len() == 0,
        "unrecognized lock: {name}"
    );
    if rustc {
        // rustc uses POSIX record locks, distinct from Cargo's flock on Linux.
        // Do not reopen and close this inode while holding the process lock.
        fcntl_lock(&file, FlockOperation::NonBlockingLockExclusive)
            .context("rustc session is busy")?;
    } else {
        file.try_lock().context("Cargo profile is busy")?;
    }
    Ok(file)
}

fn base36(text: &str, length: usize) -> bool {
    text.len() == length
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

fn session_lock(name: &str) -> Result<String> {
    let parts = name.split('-').collect::<Vec<_>>();
    ensure!(
        matches!(parts.as_slice(), ["s", time, salt, tag]
            if base36(time, 10) && base36(salt, 7) && (base36(tag, 25) || *tag == "final")),
        "unfinished or unknown rustc session: {name}"
    );
    Ok(format!("s-{}-{}.lock", parts[1], parts[2]))
}

const INDEXES: [&str; 3] = ["dep-graph.bin", "query-cache.bin", "work-products.bin"];

fn compiler_file(dir: &File, name: &str) -> Result<Metadata> {
    let mut file = open(dir, name, OFlags::RDONLY)?;
    let meta = file.metadata()?;
    let mut header = [0; 18];
    let recognized = if INDEXES.contains(&name) {
        file.read_exact(&mut header[..4])?;
        &header[..4] == b"RSIC"
    } else {
        // Executables and shared libraries have the same magic. Require
        // ET_REL (ELF) or MH_OBJECT (little-endian 64-bit Mach-O).
        file.read_exact(&mut header)?;
        name.strip_suffix(".o").is_some_and(|id| base36(id, 25))
            && match &header[..4] {
                b"\x7fELF" => matches!((header[5], &header[16..]), (1, [1, 0]) | (2, [0, 1])),
                b"\xcf\xfa\xed\xfe" => header[12..16] == [1, 0, 0, 0],
                _ => false,
            }
    };
    ensure!(recognized, "unrecognized incremental file: {name}");
    Ok(meta)
}

struct Session {
    parent: File,
    name: String,
    dir: File,
    files: Vec<(String, Metadata)>,
}

struct Prepared {
    plan: Plan,
    sessions: Vec<Session>,
    directories: Vec<(PathBuf, Metadata)>,
    _locks: Vec<File>,
}

fn stamp(meta: &Metadata) -> (u64, u64, Stamp) {
    (meta.dev(), meta.ino(), Stamp::from(meta))
}

fn identity(idle: &workspace::Idle) -> impl Hash + PartialEq {
    (stamp(&idle.record), stamp(&idle.index))
}

// A lookup hint so a local cleanup needn't reopen every other Cargo cache.
fn key(tree: &Worktree) -> String {
    let mut hash = DefaultHasher::new();
    tree.path.hash(&mut hash);
    format!("{:016x}", hash.finish())
}

pub(super) fn plan(tree: &Worktree, marker: &workspace::Idle, volume: &Volume) -> Result<Plan> {
    Ok(prepare(tree, marker, volume)?.plan)
}

fn prepare(tree: &Worktree, marker: &workspace::Idle, volume: &Volume) -> Result<Prepared> {
    volume.allow_reclaim()?;
    let root = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(&tree.path)?;
    let target = open(&root, "target", OFlags::DIRECTORY)?;
    let debug = open(&target, "debug", OFlags::DIRECTORY)?;
    let incremental =
        open(&debug, "incremental", OFlags::DIRECTORY).context("no debug incremental cache")?;
    let profile = tree.path.join("target/debug");
    let cache_path = profile.join("incremental");
    let mut directories = vec![
        (tree.path.join("target"), target.metadata()?),
        (profile.clone(), debug.metadata()?),
        (cache_path.clone(), incremental.metadata()?),
    ];
    ensure!(
        cache::directories(&profile)?.contains(&PathBuf::from("incremental")),
        "unrecognized Cargo profile"
    );
    let head = tree.head.as_deref().context("missing HEAD")?;
    cache::clean(&tree.path, head)?;
    ensure!(
        git::full_index(&tree.path)?,
        "hidden index entries or submodules"
    );
    git::output(git::git(&tree.path).args(["ls-files", "--error-unmatch", "--", "Cargo.toml"]))?;

    let mut locks = Vec::new();
    let names = entries(&debug)?;
    for name in cache::PROFILE_LOCKS {
        if name == ".cargo-lock" || names.iter().any(|n| n == name) {
            locks.push(lock(&debug, name, false)?);
        }
    }

    // Change detector only. Ownership, file formats and locks must all be
    // established from scratch, even when the caller knows a matching ID.
    let mut hash = DefaultHasher::new();
    (&tree.path, &tree.branch, head, identity(marker)).hash(&mut hash);
    (volume.budget_bytes, volume.min_free_bytes).hash(&mut hash);
    let root = root.metadata()?;
    (root.dev(), root.ino()).hash(&mut hash);
    let mut sessions = Vec::new();
    let mut size = Size::default();
    let mut links = HashMap::new();
    for krate in entries(&incremental)? {
        let parent = open(&incremental, &krate, OFlags::DIRECTORY)?;
        let crate_path = cache_path.join(&krate);
        directories.push((crate_path.clone(), parent.metadata()?));
        for name in entries(&parent)? {
            if name.ends_with(".lock") {
                continue;
            }
            let lock_name = session_lock(&name)?;
            locks.push(lock(&parent, &lock_name, true)?);
            let dir = open(&parent, &name, OFlags::DIRECTORY)?;
            let session_path = crate_path.join(&name);
            directories.push((session_path.clone(), dir.metadata()?));
            let names = entries(&dir)?;
            ensure!(
                INDEXES.iter().all(|index| names.iter().any(|n| n == index)),
                "incomplete rustc session"
            );
            let mut files = Vec::new();
            for file in names {
                let meta = compiler_file(&dir, &file)?;
                (&file, stamp(&meta)).hash(&mut hash);
                // Darwin debug output can keep another name for an object
                // outside incremental/. Charge only the last link, never an
                // object that will still be present after cleanup.
                let (remaining, is_index) =
                    links.entry(meta.ino()).or_insert((meta.nlink(), false));
                *remaining = remaining.checked_sub(1).context("cache links changed")?;
                *is_index |= INDEXES.contains(&file.as_str());
                if *remaining == 0 {
                    size.add(Size {
                        files: 1,
                        logical_bytes: meta.len(),
                        allocated_bytes: meta.blocks() * 512,
                        private_bytes: private::bytes(&session_path.join(&file), &meta),
                    });
                }
                files.push((file, meta));
            }
            sessions.push(Session {
                parent: parent.try_clone()?,
                name,
                dir,
                files,
            });
        }
    }
    ensure!(!sessions.is_empty(), "no completed rustc sessions");
    links.retain(|_, (remaining, _)| *remaining > 0);
    ensure!(
        links.values().all(|(_, index)| !index),
        "rustc index linked outside the plan"
    );
    for lock in &locks {
        stamp(&lock.metadata()?).hash(&mut hash);
    }
    for (path, meta) in &directories {
        (path, stamp(meta)).hash(&mut hash);
    }
    Ok(Prepared {
        plan: Plan {
            id: format!("{}{:016x}", key(tree), hash.finish()),
            sessions: sessions.len(),
            retained_objects: links.len(),
            size,
        },
        sessions,
        directories,
        _locks: locks,
    })
}

fn remove(prepared: &Prepared) -> Result<()> {
    // Catch renamed ancestors, replaced locks and new files before the first unlink.
    for (path, meta) in &prepared.directories {
        ensure!(
            stamp(&path.symlink_metadata()?) == stamp(meta),
            "cache directory changed"
        );
    }
    let mut linked = HashMap::new();
    for session in &prepared.sessions {
        for (name, original) in &session.files {
            let file = open(&session.dir, name, OFlags::RDONLY)?;
            let meta = file.metadata()?;
            let expected = linked
                .remove(&original.ino())
                .unwrap_or_else(|| stamp(original));
            ensure!(stamp(&meta) == expected, "cache file changed: {name}");
            unlinkat(&session.dir, name, AtFlags::empty())?;
            if meta.nlink() > 1 {
                // Our unlink changed the inode's ctime and link count.
                linked.insert(meta.ino(), stamp(&file.metadata()?));
            }
        }
        // Never recursively delete a directory, including on a failed cleanup.
        unlinkat(&session.parent, &session.name, AtFlags::REMOVEDIR)?;
    }
    Ok(())
}

fn free(path: &Path) -> Result<u64> {
    let stat = rustix::fs::statvfs(path)?;
    Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
}

pub fn reclaim(repo: &Repository, request: Reclaim) -> Result<Reclaimed> {
    let stale = "stale or unavailable plan; run optimize --preview again";
    let target = repo
        .worktrees()?
        .into_iter()
        .find(|tree| request.plan.starts_with(&key(tree)))
        .context(stale)?;
    let branch = target.branch.as_deref().context(stale)?;
    // Two cleanups must not both act on the same shortfall. This lock is
    // independent of assignments and never held by a normal storage scan.
    let cleanup = File::options()
        .create(true)
        .append(true)
        .open(repo.common().join("infinite-forest-reclaim.lock"))?;
    cleanup.try_lock().context("another cleanup is running")?;
    let limits = || configured(repo, request.budget_gib, request.min_free_gib);
    let config = limits()?;
    // Scan without the assignment lock, then reserve the profile before
    // entering the short writer critical section. Do not wait for a Git
    // hook that may itself be waiting for Cargo.
    let filter = config.budget_gib.is_none().then_some(branch);
    let mut report = super::scan(repo, filter, &config, false, false)?;
    let row = report
        .worktrees
        .into_iter()
        .find(|row| row.tree.path == target.path)
        .context(stale)?;
    ensure!(
        row.usage.is_some_and(|u| u.complete_and_unlocked()),
        "{stale}"
    );
    let marker = workspace::idle(repo, &row.tree)?.context(stale)?;
    let mut volume = report
        .volumes
        .remove(&row.device.context(stale)?)
        .context(stale)?;
    let prepared = prepare(&row.tree, &marker, &volume)?;
    ensure!(prepared.plan.id == request.plan, "{stale}");
    let writer = repo.lock_file()?;
    writer
        .try_lock()
        .context("assignments are changing; retry cleanup")?;
    let tree = repo
        .worktrees()?
        .into_iter()
        .find(|tree| tree.path == target.path)
        .context(stale)?;
    let live = workspace::idle(repo, &tree)?.context(stale)?;
    ensure!(
        tree.branch == row.tree.branch
            && tree.head == row.tree.head
            && identity(&live) == identity(&marker),
        "{stale}"
    );
    let current = limits()?;
    ensure!(
        current.budget_gib == config.budget_gib && current.min_free_gib == config.min_free_gib,
        "storage limits changed; preview again"
    );
    let free_before = free(&tree.path)?;
    volume.free_bytes = free_before;
    volume.limits(current.budget_gib, current.min_free_gib);
    volume.allow_reclaim()?;
    remove(&prepared).context("cache cleanup interrupted; preview again")?;
    Ok(Reclaimed {
        free_before,
        free_after: free(&tree.path)?,
        path: tree.path,
        removed: prepared.plan,
    })
}
