use std::{
    collections::HashSet,
    fs::{self, File},
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::parallel;

pub(crate) mod cow;
pub use cow::Cloned;

#[derive(Debug, Serialize, Deserialize)]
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

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum Checkout {
    Full,
    Sparse { directories: Vec<String> },
    Patterns,
}

impl Checkout {
    pub fn covers(&self, requested: &[String]) -> bool {
        match self {
            Self::Full => true,
            Self::Sparse { directories } => requested.iter().all(|path| {
                directories
                    .iter()
                    .any(|dir| Path::new(path).starts_with(dir))
            }),
            Self::Patterns => false,
        }
    }
}

#[derive(Clone)]
pub struct Repository {
    directory: PathBuf,
    common: PathBuf,
}

pub struct Target<'a> {
    pub head: String,
    branch: Option<&'a str>,
    create: bool,
}

pub(crate) fn clear_environment(cmd: &mut Command) {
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
}

pub(crate) fn git(directory: &Path) -> Command {
    let mut cmd = Command::new("git");
    clear_environment(&mut cmd);
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .args(["--no-optional-locks", "-C"])
        .arg(directory);
    cmd
}

pub(crate) fn bytes(command: &mut Command) -> Result<Vec<u8>> {
    let result = command.output().context("could not start git")?;
    ensure!(
        result.status.success(),
        "git: {}",
        String::from_utf8_lossy(&result.stderr).trim()
    );
    Ok(result.stdout)
}

pub(crate) fn output(command: &mut Command) -> Result<String> {
    let mut text = String::from_utf8(bytes(command)?).context("Git returned non-UTF-8 data")?;
    if text.ends_with('\n') {
        text.pop();
    }
    Ok(text)
}

pub fn files(path: &Path, flags: &[&str]) -> Result<HashSet<PathBuf>> {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let data = bytes(git(path).args(["ls-files", "-z"]).args(flags))?;
    Ok(data
        .split(|&b| b == 0)
        .filter(|name| !name.is_empty())
        .map(|name| PathBuf::from(OsStr::from_bytes(name)))
        .collect())
}

fn common_directory(directory: &Path) -> Result<PathBuf> {
    let path =
        output(git(directory).args(["rev-parse", "--path-format=absolute", "--git-common-dir"]))?;
    Ok(fs::canonicalize(path)?)
}

pub fn checkout(path: &Path) -> Result<Checkout> {
    let enabled = |key: &str| -> Result<bool> {
        Ok(output(git(path).args(["config", "--bool", "--default=false", key]))? == "true")
    };
    if !enabled("core.sparsecheckout")? {
        return Ok(Checkout::Full);
    }
    if !enabled("core.sparsecheckoutcone")? {
        return Ok(Checkout::Patterns);
    }
    let list = output(git(path).args(["-c", "core.quotePath=false", "sparse-checkout", "list"]))?;
    if list.lines().any(|dir| dir.starts_with(['"', '/', '!'])) {
        // Leave Git-quoted names and non-cone fallback patterns to Git.
        return Ok(Checkout::Patterns);
    }
    Ok(Checkout::Sparse {
        directories: list.lines().map(String::from).collect(),
    })
}

pub fn check_idle(admin: &Path) -> Result<()> {
    for name in [
        "index.lock",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_START",
        "rebase-merge",
        "rebase-apply",
        "sequencer",
    ] {
        ensure!(
            !admin.join(name).try_exists()?,
            "finish the Git operation in progress"
        );
    }
    Ok(())
}

pub fn full_index(path: &Path) -> Result<bool> {
    let index = bytes(git(path).args(["ls-files", "-v", "--stage", "-z"]))?;
    Ok(!index.split(|&b| b == 0).any(|line| {
        !line.is_empty() && !line.starts_with(b"H 100") && !line.starts_with(b"H 120000 ")
    }))
}

pub fn check_directories(path: &Path, revision: &str, directories: &[String]) -> Result<()> {
    for dir in directories {
        let dir = dir.trim_end_matches('/');
        ensure!(
            !dir.contains(['\\', '"', '*', '?', '[', ']'])
                && !dir.contains(char::is_control)
                && !dir.starts_with('!')
                && dir
                    .split('/')
                    .all(|s| !matches!(s, "" | "." | ".." | ".git")),
            "expected a literal repository-relative directory: {dir:?}"
        );
        let object = format!("{revision}:{dir}");
        let kind = output(git(path).args(["cat-file", "-t", &object]))
            .with_context(|| format!("directory {dir:?} not found at {revision}"))?;
        ensure!(kind == "tree", "{dir:?} is not a tracked directory");
    }
    Ok(())
}

// Even `sparse-checkout add` can delete ignored files in a different excluded
// directory. Check the boundary of the current cone, including sparse-index
// directory entries, before letting Git reapply its patterns.
fn check_excluded(path: &Path, included: &[String]) -> Result<()> {
    let files = files(path, &["--cached", "--sparse"])?;
    let mut checked = HashSet::new();
    for file in &files {
        if included.iter().any(|dir| file.starts_with(dir)) {
            continue;
        }
        let is_directory = file.as_os_str().as_encoded_bytes().ends_with(b"/");
        let boundary = file
            .ancestors()
            .skip(usize::from(!is_directory))
            .take_while(|dir| {
                !dir.as_os_str().is_empty()
                    && !included.iter().any(|d| Path::new(d).starts_with(dir))
            })
            .last();
        if let Some(dir) = boundary
            && checked.insert(dir)
        {
            match path.join(dir).symlink_metadata() {
                Ok(_) => {
                    bail!("local data in excluded directory {dir:?}; inspect it before expanding")
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(())
}

pub fn expand(path: &Path, directories: &[String], all: bool) -> Result<Checkout> {
    let current = checkout(path)?;
    if !all {
        check_directories(path, "HEAD", directories)?;
    }
    let included = match &current {
        Checkout::Full => return Ok(current),
        Checkout::Patterns => bail!("custom sparse patterns; manage this checkout with Git"),
        Checkout::Sparse { directories } => directories,
    };
    if !all && current.covers(directories) {
        return Ok(current);
    }
    check_excluded(path, included)?;
    if all {
        output(git(path).args(["sparse-checkout", "disable"]))?;
    } else {
        output(
            git(path)
                .args(["sparse-checkout", "add", "--"])
                .args(directories),
        )?;
    }
    checkout(path)
}

impl Repository {
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn common(&self) -> &Path {
        &self.common
    }

    pub fn open(directory: &Path) -> Result<Self> {
        let directory = directory
            .canonicalize()
            .context("invalid repository directory")?;
        let common = common_directory(&directory)?;
        Ok(Self { directory, common })
    }

    // All clients of all linked checkouts contend on the same advisory lock.
    pub fn lock(&self) -> Result<File> {
        let file = self.lock_file()?;
        file.lock()?;
        Ok(file)
    }

    pub fn lock_file(&self) -> Result<File> {
        Ok(File::options()
            .create(true)
            .append(true)
            .open(self.common.join("infinite-forest.lock"))?)
    }

    pub fn worktrees(&self) -> Result<Vec<Worktree>> {
        self.check_location()?;
        self.list_worktrees()
    }

    fn check_location(&self) -> Result<()> {
        ensure!(
            common_directory(&self.directory)? == self.common,
            "repository changed; restart {}",
            crate::BIN_NAME
        );
        Ok(())
    }

    fn list_worktrees(&self) -> Result<Vec<Worktree>> {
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

    pub fn verify(&self, tree: &Worktree) -> Result<PathBuf> {
        ensure!(
            !tree.bare && !tree.missing && !tree.prunable && tree.path.symlink_metadata()?.is_dir(),
            "checkout unavailable"
        );
        if !tree.primary {
            return self.admin(&tree.path);
        }
        ensure!(
            common_directory(&tree.path)? == self.common,
            "repository changed"
        );
        Ok(self.common.clone())
    }

    // Resolve the same exact starting commit for a new or prewarmed checkout.
    pub fn target<'a>(&self, branch: Option<&'a str>, base: Option<&str>) -> Result<Target<'a>> {
        let mut start = base.unwrap_or("HEAD").to_owned();
        let mut create = false;
        if let Some(branch) = branch {
            let reference = format!("refs/heads/{branch}");
            let (name, exists) = parallel::join(
                || output(git(&self.directory).args(["check-ref-format", "--branch", branch])),
                || {
                    git(&self.directory)
                        .args(["show-ref", "--verify", "--quiet", &reference])
                        .output()
                },
            );
            ensure!(name? == branch, "expected a literal branch name");
            match exists?.status.code() {
                Some(0) => {
                    ensure!(
                        base.is_none(),
                        "branch {branch} already exists; omit --base"
                    );
                    start = reference;
                }
                Some(1) => create = true,
                _ => bail!("could not check local branch {branch}"),
            }
        }
        let head = output(git(&self.directory).args([
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{start}^{{commit}}"),
        ]))?;
        Ok(Target {
            head,
            branch,
            create,
        })
    }

    pub fn attach(&self, target: &Target, path: &Path) -> Result<(Worktree, PathBuf)> {
        let branch = target.branch.context("expected a branch")?;
        let mut switch = git(path);
        switch.args(["switch", "--no-guess"]);
        if target.create {
            // The detached slot is already at the exact commit. Omitting the
            // start point lets Git create the branch without merging the tree
            // into itself. added_tree checks the live tip again after hooks.
            switch.args(["--no-track", "-c", branch]);
        } else {
            switch.arg(branch);
        }
        output(&mut switch)?;
        // Switch hooks can move HEAD, replace the registration or enable
        // sparsity. All reads must start after the switch has finished.
        let (tree, (admin, mode)) = parallel::join(
            || self.added_tree(target, path),
            || parallel::join(|| self.admin(path), || checkout(path)),
        );
        let tree = tree?;
        ensure!(
            matches!(mode?, Checkout::Full),
            "pool checkout became sparse during assignment"
        );
        Ok((tree, admin?))
    }

    pub fn add(
        &self,
        target: &Target,
        destination: &Path,
        sparse: Option<&[String]>,
        copy_on_write: bool,
    ) -> Result<(Worktree, Cloned)> {
        let mut add = git(&self.directory);
        add.args(["worktree", "add"]);
        let seed = if copy_on_write {
            cow::Seed::prepare(&self.directory, destination).ok()
        } else {
            None
        };
        if sparse.is_some() || seed.is_some() {
            add.arg("--no-checkout");
        }
        if let Some(directories) = sparse {
            check_directories(&self.directory, &target.head, directories)?;
        }
        match target.branch {
            Some(branch) if target.create => {
                add.args(["--no-track", "-b", branch, "--"])
                    .arg(destination)
                    .arg(&target.head);
            }
            Some(branch) => {
                add.arg("--").arg(destination).arg(branch);
            }
            None => {
                add.args(["--detach", "--"])
                    .arg(destination)
                    .arg(&target.head);
            }
        }
        output(&mut add)?;
        let tree = self.added_tree(target, destination)?;
        if sparse.is_none() && seed.is_none() {
            return Ok((tree, Cloned::default()));
        }
        self.admin(destination)?;
        let cloned =
            populate(self, destination, &target.head, sparse, seed).with_context(|| {
                format!(
                    "could not populate {}; inspect it with Git",
                    destination.display()
                )
            })?;
        // Filters and post-checkout hooks can change the live registration.
        Ok((self.added_tree(target, destination)?, cloned))
    }

    fn added_tree(&self, target: &Target, destination: &Path) -> Result<Worktree> {
        let (location, trees) = parallel::join(|| self.check_location(), || self.list_worktrees());
        location?;
        let tree = trees?
            .into_iter()
            .find(|tree| tree.path == destination)
            .context("Git did not register the new worktree at the requested path")?;
        ensure!(
            tree.branch.as_deref() == target.branch
                && tree.head.as_ref() == Some(&target.head)
                && !tree.primary
                && !tree.bare
                && !tree.locked
                && !tree.missing
                && !tree.prunable,
            "unexpected checkout at {}; inspect it with Git",
            destination.display()
        );
        Ok(tree)
    }
}

fn populate(
    repo: &Repository,
    path: &Path,
    oid: &str,
    sparse: Option<&[String]>,
    seed: Option<cow::Seed>,
) -> Result<Cloned> {
    if let Some(directories) = sparse {
        output(
            git(path)
                .args(["sparse-checkout", "set", "--cone", "--sparse-index", "--"])
                .args(directories),
        )?;
    }
    let Some(seed) = seed else {
        output(git(path).args(["read-tree", "-mu", oid]))?;
        return Ok(Cloned::default());
    };

    // Load the index without writing files. Merging the same tree with -u
    // applies skip-worktree bits even for an inherited non-sparse index.
    output(git(path).args(["read-tree", "-m", oid]))?;
    output(git(path).args(["read-tree", "-mu", oid]))?;
    let cloned = seed.install(repo, path, oid)?;
    if cloned.files > 0 {
        output(git(path).args(["update-index", "--ignore-missing", "--refresh"]))?;
    }
    // Git leaves refreshed clones in place and checks out all remaining paths.
    output(git(path).args(["checkout-index", "--all", "--index"]))?;
    if sparse.is_none() {
        // Match the post-checkout hook normally run by worktree add.
        output(git(path).args([
            "hook",
            "run",
            "--ignore-missing",
            "post-checkout",
            "--",
            &"0".repeat(oid.len()),
            oid,
            "1",
        ]))?;
    }
    Ok(cloned)
}
