use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct Worktree {
    pub path: PathBuf,
    pub head: Option<String>,
    pub branch: Option<String>,
    pub primary: bool,
    pub bare: bool,
    pub locked: bool,
    pub missing: bool,
    pub prunable: bool,
}

#[derive(Clone)]
pub struct Repository {
    directory: PathBuf,
    common: PathBuf,
}

fn git(directory: &Path) -> Command {
    let mut cmd = Command::new("git");
    // A hook or an agent may have inherited a different worktree's environment.
    for key in [
        "GIT_DIR",
        "GIT_COMMON_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_NAMESPACE",
    ] {
        cmd.env_remove(key);
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .args(["--no-optional-locks", "-C"])
        .arg(directory);
    cmd
}

fn output(command: &mut Command) -> Result<String> {
    let result = command.output().context("could not start git")?;
    ensure!(
        result.status.success(),
        "git: {}",
        String::from_utf8_lossy(&result.stderr).trim()
    );
    let mut text = String::from_utf8(result.stdout).context("Git returned non-UTF-8 data")?;
    if text.ends_with('\n') {
        text.pop();
    }
    Ok(text)
}

fn common_directory(directory: &Path) -> Result<PathBuf> {
    let path =
        output(git(directory).args(["rev-parse", "--path-format=absolute", "--git-common-dir"]))?;
    Ok(fs::canonicalize(path)?)
}

impl Repository {
    pub fn open(directory: &Path) -> Result<Self> {
        let directory = directory
            .canonicalize()
            .context("invalid repository directory")?;
        let common = common_directory(&directory)?;
        Ok(Self { directory, common })
    }

    // All clients of all linked checkouts contend on the same advisory lock.
    pub fn lock(&self) -> Result<File> {
        let file = File::options()
            .create(true)
            .append(true)
            .open(self.common.join("infinite-forest.lock"))?;
        file.lock()?;
        Ok(file)
    }

    pub fn worktrees(&self) -> Result<Vec<Worktree>> {
        ensure!(
            common_directory(&self.directory)? == self.common,
            "repository changed; restart {}",
            crate::BIN_NAME
        );
        let list = output(git(&self.directory).args(["worktree", "list", "--porcelain", "-z"]))?;
        list.split_terminator("\0\0")
            .enumerate()
            .map(|(i, record)| {
                let mut fields = record.split('\0');
                let path = fields
                    .next()
                    .and_then(|f| f.strip_prefix("worktree "))
                    .context("invalid worktree record from Git")?;
                let mut tree = Worktree {
                    path: path.into(),
                    head: None,
                    branch: None,
                    primary: i == 0,
                    bare: false,
                    locked: false,
                    missing: !Path::new(path).is_dir(),
                    prunable: false,
                };
                for field in fields {
                    let (key, value) = field.split_once(' ').unwrap_or((field, ""));
                    match key {
                        "HEAD" => tree.head = Some(value.into()),
                        "branch" => {
                            tree.branch = value.strip_prefix("refs/heads/").map(String::from)
                        }
                        "bare" => tree.bare = true,
                        "locked" => tree.locked = true,
                        "prunable" => tree.prunable = true,
                        _ => {}
                    }
                }
                Ok(tree)
            })
            .collect()
    }

    // Git gives each linked checkout its own administrative directory. Using it
    // keeps assignments outside the working files and ties them to the registration.
    pub fn admin(&self, path: &Path) -> Result<PathBuf> {
        ensure!(path.join(".git").is_file(), "not a linked checkout");
        let dir = output(git(path).args(["rev-parse", "--absolute-git-dir"]))?;
        let dir = fs::canonicalize(dir)?;
        ensure!(
            dir.parent() == Some(self.common.join("worktrees").as_path()),
            "worktree belongs to a different repository"
        );
        Ok(dir)
    }

    pub fn add(&self, branch: &str, base: Option<&str>, destination: &Path) -> Result<Worktree> {
        let name = output(git(&self.directory).args(["check-ref-format", "--branch", branch]))?;
        ensure!(name == branch, "expected a literal branch name");
        let reference = format!("refs/heads/{branch}");
        let exists = git(&self.directory)
            .args(["show-ref", "--verify", "--quiet", &reference])
            .output()?;
        let mut add = git(&self.directory);
        add.args(["worktree", "add"]);
        let start = match exists.status.code() {
            Some(0) => {
                ensure!(
                    base.is_none(),
                    "branch {branch} already exists; omit --base"
                );
                add.arg("--").arg(destination).arg(branch);
                reference
            }
            Some(1) => {
                let start = base.unwrap_or("HEAD");
                add.args(["--no-track", "-b", branch, "--"])
                    .arg(destination);
                start.to_owned()
            }
            _ => bail!("could not check local branch {branch}"),
        };
        let oid = output(git(&self.directory).args([
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{start}^{{commit}}"),
        ]))?;
        if !exists.status.success() {
            add.arg(&oid);
        }
        output(&mut add)?;
        let tree = self
            .worktrees()?
            .into_iter()
            .find(|tree| tree.path == destination)
            .context("Git did not register the new worktree at the requested path")?;
        ensure!(
            tree.branch.as_deref() == Some(branch)
                && tree.head.as_ref() == Some(&oid)
                && !tree.primary
                && !tree.locked
                && !tree.missing
                && !tree.prunable,
            "unexpected checkout at {}; inspect it with Git",
            destination.display()
        );
        Ok(tree)
    }
}
