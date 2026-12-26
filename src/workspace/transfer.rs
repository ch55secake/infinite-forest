use std::{
    fs::{self, File},
    io::{self, BufRead, Seek, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use clap::Args;
use rmcp::schemars;
use serde::{Deserialize, Serialize};
use tempfile::tempfile;

use super::{Acquire, Inventory, Workspaces};
use crate::{
    fleet::Config,
    git::{Checkout, bytes, checkout, git, output},
};

#[derive(Args, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Move {
    /// Assigned branch to resume on the destination host.
    branch: String,
    /// SSH alias configured for this repository.
    #[arg(long)]
    host: String,
    /// Current assignment ID.
    #[arg(long, env = "FOREST_ASSIGNMENT")]
    assignment: String,
}

#[derive(Serialize, Deserialize, PartialEq)]
struct State {
    head: String,
    index: String,
    files: String,
    sparse: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Transfer {
    pub(super) assignment: String,
    session: String,
    branch: String,
    state: State,
}

#[derive(Serialize, Deserialize)]
pub struct Receipt {
    pub path: PathBuf,
    pub assignment: String,
    state: State,
}

fn oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

// Capture two Git trees without staging anything in the caller's real index.
// A second capture after transport detects edits by non-cooperating clients.
fn capture(path: &Path) -> Result<State> {
    let admin = PathBuf::from(output(git(path).args(["rev-parse", "--absolute-git-dir"]))?);
    for name in [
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
            "finish the Git operation in progress before moving"
        );
    }
    let head = output(git(path).args(["rev-parse", "HEAD"]))?;
    match checkout(path)? {
        Checkout::Patterns => anyhow::bail!("custom sparse patterns cannot be moved"),
        Checkout::Sparse { directories } => {
            ensure!(
                bytes(git(path).args(["status", "--porcelain", "--untracked-files=all", "-z"]))?
                    .is_empty(),
                "expand a modified sparse checkout before moving"
            );
            let index = output(git(path).args(["rev-parse", "HEAD^{tree}"]))?;
            return Ok(State {
                head,
                files: index.clone(),
                index,
                sparse: Some(directories),
            });
        }
        Checkout::Full => {}
    }
    let scratch = tempfile::tempdir()?;
    let temporary = scratch.path().join("index");
    fs::copy(admin.join("index"), &temporary)?;
    let run = |args: &[&str]| output(git(path).env("GIT_INDEX_FILE", &temporary).args(args));
    let check_index = || -> Result<()> {
        let entries = bytes(
            git(path)
                .env("GIT_INDEX_FILE", &temporary)
                .args(["ls-files", "-v", "--stage", "-z"]),
        )?;
        ensure!(
            entries
                .split(|&b| b == 0)
                .all(|e| e.is_empty() || e.starts_with(b"H 100") || e.starts_with(b"H 120000 ")),
            "cannot move submodules, unmerged entries or hidden index entries"
        );
        Ok(())
    };
    check_index()?;
    let staged = |visibility: &str| {
        bytes(git(path).env("GIT_INDEX_FILE", &temporary).args([
            "diff",
            "--cached",
            "--no-ext-diff",
            "--name-only",
            "-z",
            visibility,
        ]))
    };
    ensure!(
        staged("--ita-visible-in-index")? == staged("--ita-invisible-in-index")?,
        "stage or unstage intent-to-add entries before moving"
    );
    let index = run(&["write-tree"])?;
    run(&["add", "--all", "--"])?;
    check_index()?;
    let files = run(&["write-tree"])?;
    Ok(State {
        head,
        index,
        files,
        sparse: None,
    })
}

impl Transfer {
    fn pack(&self, path: &Path, inventory: Inventory) -> Result<File> {
        let state = &self.state;
        // A retry may find the writer whose acknowledgement was lost.
        // Reject known conflicts before sending any working files.
        for entry in &inventory.worktrees {
            if entry.tree.branch.as_ref() == Some(&self.branch) {
                ensure!(
                    entry.managed
                        && !entry.tree.locked
                        && entry.session.as_ref() == Some(&self.session),
                    "destination already has this branch checked out"
                );
            }
        }
        let base = inventory
            .worktrees
            .iter()
            .filter_map(|item| item.tree.head.as_deref())
            .filter(|head| oid(head))
            .find_map(|head| output(git(path).args(["merge-base", &state.head, head])).ok())
            .context("no shared Git revision; fetch the destination branch locally first")?;
        // One JSON header line followed by a standard pack containing only
        // the missing history and staged/working trees. No ref updates.
        let mut message = tempfile()?;
        serde_json::to_writer(&mut message, self)?;
        writeln!(message)?;
        let mut revisions = tempfile()?;
        writeln!(
            revisions,
            "{}\n{}\n{}\n^{base}",
            state.head, state.index, state.files
        )?;
        revisions.rewind()?;
        bytes(
            git(path)
                .args(["pack-objects", "--stdout", "--revs", "--quiet"])
                .stdin(revisions)
                .stdout(message.try_clone()?),
        )?;
        message.rewind()?;
        Ok(message)
    }

    pub(super) fn restore(&self, path: &Path) -> Result<()> {
        let state = &self.state;
        ensure!(
            output(git(path).args(["rev-parse", "HEAD"]))? == state.head,
            "destination branch moved"
        );
        if state.sparse.is_none() {
            ensure!(
                matches!(checkout(path)?, Checkout::Full),
                "destination inherited sparse rules"
            );
            ensure!(
                bytes(git(path).args([
                    "status",
                    "--porcelain",
                    "--ignored",
                    "--untracked-files=all",
                    "-z"
                ]))?
                .is_empty(),
                "destination has local data; refusing to overwrite it"
            );
            output(git(path).args(["read-tree", "-mu", &state.head, &state.files]))?;
            output(git(path).args(["read-tree", &state.index]))?;
        }
        Ok(())
    }

    pub(super) fn verify(&self, path: &Path) -> Result<()> {
        ensure!(
            capture(path)? == self.state
                && output(git(path).args(["symbolic-ref", "HEAD"]))?
                    == format!("refs/heads/{}", self.branch),
            "checkout changed during handoff; inspect both copies"
        );
        Ok(())
    }
}

impl Workspaces {
    pub fn move_to(&self, request: Move) -> Result<Receipt> {
        let config = Config::load(&self.repo)?;
        let remote = config.hosts.get(&request.host).context("unknown host")?;
        let _lock = self.repo.lock()?;
        let (tree, admin, mut record) = self.assigned(&request.assignment)?;
        ensure!(
            record.branch == request.branch && !tree.locked,
            "assignment does not own this unlocked branch"
        );
        let transfer = Transfer {
            assignment: request.assignment,
            branch: request.branch,
            session: record.writer.as_ref().context("no writer")?.session.clone(),
            state: capture(&tree.path)?,
        };
        let inventory: Inventory = remote.call(&request.host, &["list"], None)?;
        let pack = transfer.pack(&tree.path, inventory)?;
        let receipt: Receipt = remote.call(&request.host, &["receive"], Some(pack))?;
        ensure!(
            receipt.state == transfer.state
                && receipt.path.is_absolute()
                && uuid::Uuid::parse_str(&receipt.assignment).is_ok(),
            "invalid destination receipt; source assignment retained"
        );
        let (live, _, _) = self.assigned(&transfer.assignment)?;
        ensure!(
            !live.locked && live.path == tree.path,
            "source registration changed"
        );
        transfer.verify(&live.path)?;
        record.writer = None;
        record.save(&admin)?;
        Ok(receipt)
    }

    pub fn receive(&self) -> Result<Receipt> {
        let mut input = io::stdin().lock();
        let mut line = String::new();
        input.read_line(&mut line)?;
        let transfer: Transfer = serde_json::from_str(&line)?;
        let state = &transfer.state;
        let dir = self.repo.directory();
        ensure!(
            uuid::Uuid::parse_str(&transfer.assignment).is_ok()
                && oid(&state.head)
                && oid(&state.index)
                && oid(&state.files),
            "invalid assignment or Git object ID"
        );
        let mut pack = tempfile()?;
        io::copy(&mut input, &mut pack)?;
        pack.rewind()?;
        let lock = self.repo.lock_file()?;
        lock.try_lock().context("destination repository is busy")?;
        bytes(
            git(dir)
                .args(["index-pack", "--stdin", "--strict"])
                .stdin(pack),
        )?;
        for (id, kind) in [
            (&state.head, "commit"),
            (&state.index, "tree"),
            (&state.files, "tree"),
        ] {
            ensure!(
                output(git(dir).args(["cat-file", "-t", id]))? == kind,
                "incorrect object type"
            );
        }
        let acquired = self.acquire_locked(
            Acquire {
                branch: transfer.branch.clone(),
                session: transfer.session.clone(),
                base: Some(state.head.clone()),
                sparse: state.sparse.clone(),
                no_copy_on_write: false,
                warm: false,
            },
            Some(&transfer),
        )?;
        Ok(Receipt {
            path: acquired.path,
            assignment: acquired.assignment,
            state: transfer.state,
        })
    }
}
