use std::{
    collections::HashSet,
    ffi::OsStr,
    fs::{self, File, Permissions},
    io::Write,
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use rustix::fs::{CWD, Mode, OFlags, RenameFlags, mkdirat, openat, renameat_with};
use serde::Serialize;
use tempfile::TempDir;

use super::{Repository, Worktree, bytes, git, output};
use crate::parallel;

#[derive(Default, Serialize)]
pub struct Cloned {
    pub files: u64,
    pub logical_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<PathBuf>,
}

pub(super) struct Seed {
    caller: PathBuf,
    scratch: TempDir,
    permissions: u32,
}

const INDEX: [&str; 5] = ["ls-files", "--stage", "--sparse", "-t", "-z"];
const RAW: &str = ":(attr:!filter !working-tree-encoding !ident !crlf !text !eol)";
const BATCH: usize = 128;

struct Snapshot<'a> {
    temp: PathBuf,
    path: &'a Path,
    blob: &'a [u8],
    size: u64,
}

struct Donor<'a> {
    path: PathBuf,
    dir: File,
    entries: Vec<&'a [u8]>,
}

// Only retain references into the target index. Donor indexes and working
// diffs can be discarded as soon as each probe finishes.
fn probe<'a>(
    repo: &Repository,
    tree: &Worktree,
    device: u64,
    wanted: &HashSet<&'a [u8]>,
    minimum: usize,
) -> Option<Donor<'a>> {
    repo.verify(tree).ok()?;
    let dir = File::open(&tree.path).ok()?;
    if dir.metadata().ok()?.dev() != device {
        return None;
    }
    let index = bytes(git(&tree.path).args(INDEX)).ok()?;
    let mut entries: Vec<_> = index
        .split(|&b| b == 0)
        .filter_map(|line| wanted.get(line).copied())
        .collect();
    if entries.len() <= minimum {
        return None;
    }
    let dirty = bytes(git(&tree.path).args([
        "diff-files",
        "--name-only",
        "-z",
        "--no-ext-diff",
        "--",
        RAW,
    ]))
    .ok()?;
    let dirty: HashSet<_> = dirty.split(|&b| b == 0).collect();
    entries.retain(|entry| {
        entry
            .splitn(2, |&b| b == b'\t')
            .nth(1)
            .is_some_and(|name| !dirty.contains(name))
    });
    (entries.len() > minimum).then(|| Donor {
        path: tree.path.clone(),
        dir,
        entries,
    })
}

impl Seed {
    // Probe before changing how Git creates the worktree.
    pub fn prepare(directory: &Path, destination: &Path) -> Result<Self> {
        let source = PathBuf::from(output(
            git(directory).args(["rev-parse", "--show-toplevel"]),
        )?);
        let root = destination.parent().context("missing worktree root")?;
        let scratch = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(root)?;
        let mut probe = File::options()
            .create_new(true)
            .read(true)
            .write(true)
            .mode(0o777)
            .open(scratch.path().join("probe"))?;
        probe.write_all(b"x")?;
        // Observe the effective umask without changing it in the MCP server.
        let permissions = probe.metadata()?.mode() & 0o777;
        clone_file(&probe, &scratch.path().join("clone"), permissions)?;
        Ok(Self {
            caller: source,
            scratch,
            permissions,
        })
    }

    pub fn install(self, repo: &Repository, destination: &Path, oid: &str) -> Result<Cloned> {
        let mut cloned = Cloned::default();
        let crlf =
            output(git(destination).args(["config", "--bool", "--default=false", "core.autocrlf"]));
        if crlf.as_deref().ok() != Some("false") {
            return Ok(cloned);
        }

        // Match complete index records (mode, blob, stage and raw path). Git
        // handles all conversions, symlinks, gitlinks and sparse exclusions.
        let target_index = bytes(git(destination).args(INDEX).args(["--", RAW]))?;
        let wanted: HashSet<_> = target_index
            .split(|&b| b == 0)
            .filter(|entry| entry.starts_with(b"H 100644 ") || entry.starts_with(b"H 100755 "))
            .collect();
        if wanted.is_empty() {
            return Ok(cloned);
        }
        let target = File::open(destination)?;
        let device = target.metadata()?.dev();
        let mut trees = repo.worktrees()?;
        trees.retain(|tree| tree.path != destination && !tree.locked);
        trees.sort_by_key(|t| (t.path != self.caller, t.head.as_deref() != Some(oid)));
        let Some((first, rest)) = trees.split_first() else {
            return Ok(cloned);
        };
        // A clean caller usually covers the entire target. Only fan out on a
        // miss, and keep the earlier donor on ties regardless of finish order.
        let mut best = probe(repo, first, device, &wanted, 0);
        for batch in rest.chunks(parallel::WORKERS) {
            let minimum = best.as_ref().map_or(0, |d| d.entries.len());
            if minimum == wanted.len() {
                break;
            }
            let probes = parallel::map(batch, |tree| probe(repo, tree, device, &wanted, minimum));
            for donor in probes.into_iter().flatten() {
                if best
                    .as_ref()
                    .is_none_or(|d| donor.entries.len() > d.entries.len())
                {
                    best = Some(donor);
                }
            }
        }
        let Some(donor) = best else {
            return Ok(cloned);
        };
        let batches = parallel::map(donor.entries.chunks(BATCH).enumerate(), |(i, entries)| {
            self.install_batch(&donor.dir, &target, destination, i * BATCH, entries)
        });
        for batch in batches {
            let (files, bytes) = batch?;
            cloned.files += files;
            cloned.logical_bytes += bytes;
        }
        if cloned.files > 0 {
            cloned.source = Some(donor.path);
        }
        Ok(cloned)
    }

    fn install_batch(
        &self,
        source: &File,
        target: &File,
        destination: &Path,
        offset: usize,
        entries: &[&[u8]],
    ) -> Result<(u64, u64)> {
        let staged: Vec<_> = entries
            .iter()
            .enumerate()
            .filter_map(|(i, entry)| self.snapshot(source, offset + i, entry))
            .collect();
        if staged.is_empty() {
            return Ok((0, 0));
        }
        // The source may be dirty or changing. Validate the private snapshots,
        // never the live files, before exposing any data in the new worktree.
        let hashes = output(
            git(destination)
                .args(["hash-object", "--no-filters", "--"])
                .args(staged.iter().map(|file| &file.temp)),
        )?;
        let mut files = 0;
        let mut bytes = 0;
        for (file, hash) in staged.iter().zip(hashes.lines()) {
            if hash.as_bytes() != file.blob {
                continue;
            }
            let dir = parent(target, file.path, true)?;
            renameat_with(
                CWD,
                &file.temp,
                dir,
                file.path.file_name().context("invalid file name")?,
                RenameFlags::NOREPLACE,
            )?;
            files += 1;
            bytes += file.size;
        }
        Ok((files, bytes))
    }

    fn snapshot<'a>(&self, source: &File, slot: usize, entry: &'a [u8]) -> Option<Snapshot<'a>> {
        // `ls-files -t --stage -z`: H <mode> <blob> <stage>\t<raw path>
        let (mode, rest) = if let Some(rest) = entry.strip_prefix(b"H 100644 ") {
            (0o666, rest)
        } else {
            (0o777, entry.strip_prefix(b"H 100755 ")?)
        };
        let mut fields = rest.splitn(2, |&b| b == b'\t');
        let blob = fields.next()?.strip_suffix(b" 0")?;
        let path = Path::new(OsStr::from_bytes(fields.next()?));
        let temp = self.scratch.path().join(slot.to_string());
        let size = stage(source, path, &temp, mode & self.permissions).ok()?;
        Some(Snapshot {
            temp,
            path,
            blob,
            size,
        })
    }
}

// Walk both sides relative to open directories. A source directory replaced
// by a symlink must not redirect reads outside the checkout.
fn parent(root: &File, name: &Path, create: bool) -> Result<File> {
    let mut dir = root.try_clone()?;
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    for component in name.parent().context("missing parent")?.components() {
        let Component::Normal(part) = component else {
            anyhow::bail!("invalid checkout path");
        };
        let next = match openat(&dir, part, flags, Mode::empty()) {
            Err(rustix::io::Errno::NOENT) if create => {
                // Another batch may have created this parent. Reopen with
                // DIRECTORY | NOFOLLOW in either case.
                match mkdirat(&dir, part, Mode::RWXU | Mode::RWXG | Mode::RWXO) {
                    Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                    Err(err) => return Err(err.into()),
                }
                openat(&dir, part, flags, Mode::empty())?
            }
            result => result?,
        };
        dir = next.into();
    }
    Ok(dir)
}

pub(crate) fn open_source(root: &File, name: &Path) -> Result<(File, fs::Metadata)> {
    let source = File::from(openat(
        parent(root, name, false)?,
        name.file_name().context("invalid file name")?,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let meta = source.metadata()?;
    ensure!(meta.is_file(), "not a regular file");
    // Cloning an immutable file could leave an undeletable snapshot.
    #[cfg(target_os = "macos")]
    ensure!(
        std::os::macos::fs::MetadataExt::st_flags(&meta) == 0,
        "local file flags"
    );
    Ok((source, meta))
}

fn stage(root: &File, name: &Path, temp: &Path, mode: u32) -> Result<u64> {
    let (source, meta) = open_source(root, name)?;
    ensure!(meta.len() > 0, "empty file");
    clone_file(&source, temp, mode)?;
    Ok(temp.metadata()?.len())
}

#[cfg(target_os = "macos")]
pub(crate) fn clone_file(source: &File, temp: &Path, mode: u32) -> Result<()> {
    use rustix::fs::{CloneFlags, fclonefileat, flistxattr};

    fclonefileat(source, CWD, temp, CloneFlags::NOOWNERCOPY)?;
    // macOS can attach provenance to every new file, including the probe.
    // Keep that OS-managed marker; reject resource forks and other local data.
    let mut names = [0u8; 64];
    let len = flistxattr(File::open(temp)?, &mut names[..])?;
    ensure!(
        len == 0 || &names[..len] == b"com.apple.provenance\0",
        "local extended attributes"
    );
    fs::set_permissions(temp, Permissions::from_mode(mode))?;
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn clone_file(source: &File, temp: &Path, mode: u32) -> Result<()> {
    let destination = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(mode)
        .open(temp)?;
    rustix::fs::ioctl_ficlone(destination, source)?;
    Ok(())
}
