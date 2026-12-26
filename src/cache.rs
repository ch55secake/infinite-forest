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

fn open(path: &Path) -> Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    ensure!(file.metadata()?.is_file(), "unexpected Cargo cache entry");
    Ok(file)
}

fn copy_tree(from: &Path, to: &Path, stats: &mut Cloned) -> Result<()> {
    directory(from)?;
    fs::create_dir(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let dest = to.join(entry.file_name());
        let meta = entry.metadata()?;
        ensure!(
            entry.file_name() != ".git" && !meta.is_symlink(),
            "nested repository or symlink in cache"
        );
        if meta.is_dir() {
            copy_tree(&entry.path(), &dest, stats)?;
        } else {
            ensure!(meta.is_file(), "special file in cache");
            let file = open(&entry.path())?;
            let mode = meta.permissions().mode() & 0o700;
            cow::clone_file(&file, &dest, mode).context("cache cloning unavailable")?;
            File::open(&dest)?.set_times(FileTimes::new().set_modified(meta.modified()?))?;
            stats.files += 1;
            stats.logical_bytes += meta.len();
        }
    }
    Ok(())
}

fn clean(path: &Path, oid: &str) -> Result<()> {
    ensure!(
        matches!(checkout(path)?, Checkout::Full),
        "warm caches require full checkouts"
    );
    ensure!(
        output(git(path).args(["rev-parse", "HEAD"]))? == oid,
        "different revision"
    );
    ensure!(
        bytes(git(path).args(["status", "--porcelain", "--untracked-files=all", "-z"]))?.is_empty(),
        "checkout has local changes"
    );
    ensure!(
        output(git(path).args(["check-ignore", "target/"]))? == "target/",
        "target/ is not ignored"
    );
    ensure!(
        bytes(git(path).args(["ls-files", "-z", "--", "target"]))?.is_empty(),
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
    for name in [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"] {
        let path = profile.join(name);
        if name != ".cargo-lock" && !path.try_exists()? {
            continue;
        }
        let lock = open(&path)?;
        lock.try_lock().context("Cargo profile is busy")?;
        locks.push(lock);
    }
    let info: serde_json::Value = serde_json::from_reader(open(&target.join(".rustc_info.json"))?)?;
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
    let mut stats = Cloned::default();
    for dir in ["deps", ".fingerprint", "incremental"] {
        let path = profile.join(dir);
        if dir == "incremental" && !path.try_exists()? {
            continue;
        }
        copy_tree(&path, &debug.join(dir), &mut stats)?;
    }
    ensure!(stats.files > 0, "empty Cargo profile");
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
