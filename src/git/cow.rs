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

use super::{bytes, git, output};

#[derive(Default, Serialize)]
pub struct Cloned {
    pub files: u64,
    pub logical_bytes: u64,
}

pub(super) struct Seed {
    source: File,
    index: Vec<u8>,
    scratch: TempDir,
    permissions: u32,
}

const INDEX: [&str; 5] = ["ls-files", "--stage", "--sparse", "-t", "-z"];

struct Snapshot<'a> {
    temp: PathBuf,
    path: &'a Path,
    blob: &'a [u8],
    size: u64,
}

impl Seed {
    // Probe before changing how Git creates the worktree. A bare repository,
    // another volume or a filesystem without native clones uses normal Git.
    pub fn prepare(directory: &Path, destination: &Path) -> Result<Self> {
        let source = PathBuf::from(output(
            git(directory).args(["rev-parse", "--show-toplevel"]),
        )?);
        let root = destination.parent().context("missing worktree root")?;
        ensure!(
            source.metadata()?.dev() == root.metadata()?.dev(),
            "different volumes"
        );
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
            source: File::open(&source)?,
            index: bytes(git(&source).args(INDEX))?,
            scratch,
            permissions,
        })
    }

    pub fn install(self, destination: &Path) -> Result<Cloned> {
        let mut cloned = Cloned::default();
        let crlf =
            output(git(destination).args(["config", "--bool", "--default=false", "core.autocrlf"]));
        if crlf.as_deref().ok() != Some("false") {
            return Ok(cloned);
        }

        // Match complete index records (mode, blob, stage and raw path). Git
        // handles all conversions, symlinks, gitlinks and sparse exclusions.
        let tracked: HashSet<_> = self.index.split(|&b| b == 0).collect();
        let target_index = bytes(git(destination).args(INDEX).args([
            "--",
            ":(attr:!filter !working-tree-encoding !ident !crlf !text !eol)",
        ]))?;
        let target = File::open(destination)?;
        let entries = target_index.split(|&b| b == 0).enumerate();
        let mut staged = Vec::new();
        for (slot, entry) in entries {
            if !tracked.contains(entry) {
                continue;
            }
            if let Some(snapshot) = self.snapshot(slot, entry) {
                staged.push(snapshot);
            }
        }

        // The source may be dirty or changing. Validate the private snapshots,
        // never the live files, before exposing any data in the new worktree.
        for batch in staged.chunks(128) {
            let hashes = output(
                git(destination)
                    .args(["hash-object", "--no-filters", "--"])
                    .args(batch.iter().map(|file| &file.temp)),
            )?;
            for (file, hash) in batch.iter().zip(hashes.lines()) {
                if hash.as_bytes() != file.blob {
                    continue;
                }
                let dir = parent(&target, file.path, true)?;
                renameat_with(
                    CWD,
                    &file.temp,
                    dir,
                    file.path.file_name().context("invalid file name")?,
                    RenameFlags::NOREPLACE,
                )?;
                cloned.files += 1;
                cloned.logical_bytes += file.size;
            }
        }
        Ok(cloned)
    }

    fn snapshot<'a>(&self, slot: usize, entry: &'a [u8]) -> Option<Snapshot<'a>> {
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
        let size = stage(&self.source, path, &temp, mode & self.permissions).ok()?;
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
                mkdirat(&dir, part, Mode::RWXU | Mode::RWXG | Mode::RWXO)?;
                openat(&dir, part, flags, Mode::empty())?
            }
            result => result?,
        };
        dir = next.into();
    }
    Ok(dir)
}

fn stage(root: &File, name: &Path, temp: &Path, mode: u32) -> Result<u64> {
    let source = File::from(openat(
        parent(root, name, false)?,
        name.file_name().context("invalid file name")?,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let meta = source.metadata()?;
    ensure!(
        meta.is_file() && meta.len() > 0,
        "not a nonempty regular file"
    );
    // Cloning an immutable file could leave an undeletable snapshot.
    #[cfg(target_os = "macos")]
    ensure!(
        std::os::macos::fs::MetadataExt::st_flags(&meta) == 0,
        "local file flags"
    );
    clone_file(&source, temp, mode)?;
    Ok(temp.metadata()?.len())
}

#[cfg(target_os = "macos")]
fn clone_file(source: &File, temp: &Path, mode: u32) -> Result<()> {
    use rustix::fs::{CloneFlags, fclonefileat, flistxattr_query};

    fclonefileat(source, CWD, temp, CloneFlags::NOOWNERCOPY)?;
    // Unlike FICLONE, APFS also clones extended attributes and permissions.
    ensure!(
        flistxattr_query(File::open(temp)?)? == 0,
        "local extended attributes"
    );
    fs::set_permissions(temp, Permissions::from_mode(mode))?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn clone_file(source: &File, temp: &Path, mode: u32) -> Result<()> {
    let destination = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(mode)
        .open(temp)?;
    rustix::fs::ioctl_ficlone(destination, source)?;
    Ok(())
}
