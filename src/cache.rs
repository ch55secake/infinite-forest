use std::{
    collections::BTreeMap,
    env,
    fs::{self, File, FileTimes},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, ensure};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use serde::Serialize;

use crate::git::{Checkout, Cloned, Repository, bytes, checkout, cow, git, output};
use crate::parallel;

pub const PROFILE_LOCKS: [&str; 3] = [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"];

// Package managers own these stores. Keep mutable install trees and target
// directories local to each task, even when the download cache is shared.
pub fn environment() -> Result<BTreeMap<String, String>> {
    let home = PathBuf::from(env::var_os("HOME").context("set HOME")?);
    let base = env::var_os("FOREST_CACHE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".forest/cache"));
    let mut vars = BTreeMap::new();
    for (key, default) in [
        ("CARGO_HOME", home.join(".cargo")),
        ("pnpm_config_store_dir", base.join("pnpm")),
        ("npm_config_cache", base.join("npm")),
        ("UV_CACHE_DIR", base.join("uv")),
        ("PIP_CACHE_DIR", base.join("pip")),
    ] {
        let path = env::var_os(key)
            .or_else(|| env::var_os(key.to_ascii_uppercase()))
            .map(PathBuf::from)
            .unwrap_or(default);
        ensure!(
            path.is_absolute(),
            "{key} must be absolute to share across checkouts"
        );
        vars.insert(
            key.to_owned(),
            path.into_os_string()
                .into_string()
                .map_err(|_| anyhow::anyhow!("invalid {key}"))?,
        );
    }
    vars.insert("UV_LINK_MODE".into(), "clone".into());
    vars.insert(
        "pnpm_config_package_import_method".into(),
        "clone-or-copy".into(),
    );
    Ok(vars)
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Warm {
    Cloned(Cloned),
    Cold(String),
}

fn directory(path: &Path) -> Result<()> {
    ensure!(
        path.symlink_metadata()?.is_dir(),
        "expected an ordinary directory: {}",
        path.display()
    );
    Ok(())
}

// Cargo 1.100 moved compiler outputs and fingerprints into per-package
// build units. Both layouts can coexist after a toolchain upgrade. Select
// only recognized pairs; build-script run directories can contain local data.
pub fn directories(profile: &Path) -> Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    if directory(&profile.join("deps")).is_ok() && directory(&profile.join(".fingerprint")).is_ok()
    {
        dirs.extend([PathBuf::from("deps"), PathBuf::from(".fingerprint")]);
    }
    let build = profile.join("build");
    if directory(&build).is_ok() {
        for package in fs::read_dir(&build)? {
            let package = package?;
            if !package.file_type()?.is_dir()
                || package.file_name().as_encoded_bytes().starts_with(b".")
            {
                continue;
            }
            for unit in fs::read_dir(package.path())? {
                let unit = unit?;
                let name = unit.file_name();
                let id = name.as_encoded_bytes();
                if id.len() != 16
                    || !id.iter().all(u8::is_ascii_hexdigit)
                    || !unit.file_type()?.is_dir()
                {
                    continue;
                }
                let path = unit.path();
                if directory(&path.join("fingerprint")).is_ok()
                    && directory(&path.join("out")).is_ok()
                    && !path.join("run").try_exists()?
                {
                    let relative = path.strip_prefix(profile)?;
                    dirs.extend([relative.join("fingerprint"), relative.join("out")]);
                }
            }
        }
    }
    if !dirs.is_empty() && directory(&profile.join("incremental")).is_ok() {
        dirs.push("incremental".into());
    }
    Ok(dirs)
}

pub fn open(path: &Path) -> Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    ensure!(file.metadata()?.is_file(), "unexpected Cargo cache entry");
    Ok(file)
}

fn clone_profile(profile: &Path, debug: &Path) -> Result<Cloned> {
    let source = File::open(profile)?;
    let mut dirs = directories(profile)?;
    let mut files = Vec::new();
    while let Some(dir) = dirs.pop() {
        let from = profile.join(&dir);
        directory(&from)?;
        fs::create_dir_all(debug.join(&dir))?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            let name = entry.file_name();
            let kind = entry.file_type()?;
            ensure!(
                name != ".git" && !kind.is_symlink(),
                "nested repository or symlink in cache"
            );
            if kind.is_dir() {
                dirs.push(dir.join(name));
            } else {
                ensure!(kind.is_file(), "special file in cache");
                files.push(dir.join(name));
            }
        }
    }
    ensure!(!files.is_empty(), "empty or unrecognized Cargo profile");

    // One large deps/ directory should use all workers too. Reopen each
    // component without following links after the walk, under the Cargo locks.
    let batches = parallel::map(files.chunks(32), |batch| -> Result<u64> {
        let mut bytes = 0;
        for path in batch {
            let (file, meta) = cow::open_source(&source, path)?;
            let dest = debug.join(path);
            cow::clone_file(&file, &dest, meta.permissions().mode() & 0o700)
                .with_context(|| format!("could not clone {}", path.display()))?;
            File::open(&dest)?.set_times(FileTimes::new().set_modified(meta.modified()?))?;
            bytes += meta.len();
        }
        Ok(bytes)
    });
    Ok(Cloned {
        files: files.len() as u64,
        logical_bytes: batches.into_iter().sum::<Result<_>>()?,
        source: None,
    })
}

pub fn clean(path: &Path, oid: &str) -> Result<()> {
    ensure!(
        matches!(checkout(path)?, Checkout::Full),
        "Cargo caches require full checkouts"
    );
    ensure!(
        output(git(path).args(["rev-parse", "HEAD"]))? == oid,
        "different revision"
    );
    ensure!(
        bytes(git(path).args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
            "status",
            "--porcelain",
            "--untracked-files=all",
            "-z",
        ]))?
        .is_empty(),
        "checkout has local changes"
    );
    ensure!(
        output(git(path).args(["check-ignore", "target/"]))? == "target/",
        "target/ is not ignored"
    );
    ensure!(
        bytes(git(path).args(["ls-files", "-z", "--", ":(icase,literal)target"]))?.is_empty(),
        "target/ contains tracked files"
    );
    Ok(())
}

// Only the explicitly selected calling checkout may supply executable build
// data. Stage a complete profile privately, then publish it without replacement.
fn seed(repo: &Repository, dest: &Path, oid: &str) -> Result<Cloned> {
    let source = PathBuf::from(output(
        git(repo.directory()).args(["rev-parse", "--show-toplevel"]),
    )?);
    clean(&source, oid)?;
    clean(dest, oid)?;
    output(git(&source).args(["ls-files", "--error-unmatch", "--", "Cargo.lock"]))?;
    let target = source.join("target");
    let profile = target.join("debug");
    directory(&target).context("no local Cargo target")?;
    directory(&profile)?;
    ensure!(
        source.metadata()?.dev() == dest.metadata()?.dev(),
        "different volumes"
    );
    let mut locks = Vec::new();
    for name in PROFILE_LOCKS {
        let path = profile.join(name);
        if name != ".cargo-lock" && !path.try_exists()? {
            continue;
        }
        let lock = open(&path)?;
        lock.try_lock().context("Cargo profile is busy")?;
        locks.push(lock);
    }
    let info: serde_json::Value = serde_json::from_reader(
        open(&target.join(".rustc_info.json")).context("missing Cargo compiler metadata")?,
    )?;
    let compiler = Command::new("rustc")
        .current_dir(dest)
        .arg("-vV")
        .output()
        .context("rustc unavailable")?;
    let version = String::from_utf8(compiler.stdout)?;
    ensure!(
        compiler.status.success()
            && info["outputs"].as_object().is_some_and(|outputs| outputs
                .values()
                .any(|v| v["success"] == true && v["stdout"] == version)),
        "different Rust toolchain"
    );
    let stage = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(dest.parent().context("no parent")?)?;
    let debug = stage.path().join("debug");
    fs::create_dir(&debug)?;
    // A new, unlocked inode for this checkout, never the donor's build lock.
    File::create_new(debug.join(".cargo-lock"))?;
    let mut stats = clone_profile(&profile, &debug)?;
    clean(&source, oid)?;
    renameat_with(
        CWD,
        stage.path(),
        CWD,
        dest.join("target"),
        RenameFlags::NOREPLACE,
    )?;
    stats.source = Some(source);
    Ok(stats)
}

pub fn warm(repo: &Repository, dest: &Path, oid: &str) -> Warm {
    match seed(repo, dest, oid) {
        Ok(stats) => Warm::Cloned(stats),
        Err(e) => Warm::Cold(format!("{e:#}")),
    }
}
