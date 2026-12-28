use std::{
    env, fs, io,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tempfile::NamedTempFile;
use uuid::Uuid;

use super::{Acquire, Record, Recover, Release, Workspaces, pool, run};
use crate::git::{git, output};

#[derive(Deserialize)]
struct Event {
    session_id: String,
    #[serde(flatten)]
    kind: Kind,
}

#[derive(Deserialize)]
#[serde(tag = "hook_event_name")]
enum Kind {
    SessionStart {
        cwd: PathBuf,
    },
    PostToolUse {
        tool_name: String,
        tool_input: Value,
        tool_response: Value,
    },
    SessionEnd,
}

#[derive(Deserialize, Serialize)]
struct Receipt {
    branch: String,
    path: PathBuf,
}

fn remember(dir: &Path, id: &str, receipt: &Receipt) -> Result<()> {
    let id = Uuid::parse_str(id)?;
    ensure!(
        receipt.path.is_absolute(),
        "expected an absolute checkout path"
    );
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let mut temp = NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut temp, receipt)?;
    temp.persist(dir.join(format!("{id}.json")))?;
    Ok(())
}

fn forget(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => Ok(result?),
    }
}

// SessionEnd may arrive after a manual release and a new assignment. Never
// acquire during cleanup, or use the session name as a substitute for the ID.
fn finish(file: &Path, session: &str) -> Result<()> {
    let id = file
        .file_stem()
        .and_then(|s| s.to_str())
        .context("invalid receipt")?;
    let receipt: Receipt = serde_json::from_slice(&fs::read(file)?)?;
    let workspaces = Workspaces::open(&receipt.path, None)?;
    let current = workspaces.recover(Recover {
        branch: receipt.branch,
        session: session.to_owned(),
    })?;
    ensure!(
        current.path == receipt.path && current.assignment == id,
        "assignment changed"
    );
    workspaces.release(Release {
        assignment: current.assignment,
    })?;
    forget(file)
}

fn context(message: &str) -> Value {
    json!({"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":message}})
}

fn stop(reason: &str) -> Value {
    json!({"continue":false,"stopReason":reason})
}

fn start(path: PathBuf, session: &str, dir: &Path) -> Result<Value> {
    let instructions = context(&format!(
        "For isolated work, use the inforest skill and call MCP acquire with session {session}. Use the returned path for every operation."
    ));
    if !path.join(".git").is_file() {
        return Ok(instructions);
    }
    let workspaces = Workspaces::open(&path, None)?;
    let _lock = workspaces.repo.lock()?;
    let trees = workspaces.repo.worktrees()?;
    let tree = trees
        .iter()
        .find(|t| t.path == path)
        .context("checkout moved")?;
    let admin = workspaces.repo.verify(tree)?;
    if pool::registered(tree, &admin) {
        return Ok(stop("This checkout is reserved for prewarming."));
    }
    let Some(record) = Record::load(tree, &admin)? else {
        return Ok(instructions);
    };
    if tree.locked {
        return Ok(stop("This checkout is locked."));
    }
    if let Some(writer) = record.writer {
        if env::var("FOREST_SESSION").as_ref() == Ok(&writer.session)
            && env::var("FOREST_ASSIGNMENT").as_ref() == Ok(&writer.id)
        {
            return Ok(context(
                "Work here and leave release to the Infinite Forest launcher.",
            ));
        }
        if writer.session != session {
            return Ok(stop(
                "This checkout belongs to another Infinite Forest session.",
            ));
        }
        run::check_stopped(&admin)?;
    } else {
        let claim = workspaces.acquire_locked(
            Acquire {
                branch: record.branch,
                session: session.to_owned(),
                base: None,
                sparse: None,
                no_copy_on_write: false,
                warm: false,
            },
            None,
            super::Client::Codex,
        )?;
        let receipt = Receipt {
            path: claim.path,
            branch: claim.branch,
        };
        if let Err(err) = (|| {
            ensure!(receipt.path == path, "checkout moved");
            remember(dir, &claim.assignment, &receipt)
        })() {
            workspaces.release_locked(Release {
                assignment: claim.assignment,
            })?;
            return Err(err);
        }
    }
    Ok(context(&format!(
        "This checkout is assigned to {session}. Work here until session end."
    )))
}

pub fn hook() -> Result<()> {
    let Event { session_id, kind } = serde_json::from_reader(io::stdin().lock())?;
    ensure!(
        !session_id.is_empty()
            && session_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)),
        "invalid Codex session ID"
    );
    let dir = PathBuf::from(env::var_os("HOME").context("set HOME")?)
        .join(".forest/codex")
        .join(&session_id);
    let session = format!("codex:{session_id}");
    match kind {
        Kind::SessionStart { cwd } => {
            // Global hooks also run outside repositories.
            if let Ok(root) = output(git(&cwd).args(["rev-parse", "--show-toplevel"])) {
                let message = start(PathBuf::from(root), &session, &dir).unwrap_or_else(|err| {
                    stop(&format!(
                        "Cannot verify the Infinite Forest checkout: {err}"
                    ))
                });
                println!("{message}");
            }
        }
        Kind::PostToolUse {
            tool_name,
            tool_input,
            tool_response,
        } => {
            let claim = &tool_response["structuredContent"];
            if tool_response["isError"] == true || !claim.is_object() {
                return Ok(());
            }
            if tool_name == "mcp__inforest__acquire"
                && tool_input["session"] == session
                && tool_input["branch"] == claim["branch"]
            {
                let id = claim["assignment"].as_str().context("missing assignment")?;
                remember(&dir, id, &serde_json::from_value(claim.clone())?)?;
            } else if tool_name == "mcp__inforest__release" {
                let id = Uuid::parse_str(
                    tool_input["assignment"]
                        .as_str()
                        .context("missing assignment")?,
                )?;
                forget(&dir.join(format!("{id}.json")))?;
            }
        }
        Kind::SessionEnd => {
            if dir.try_exists()? {
                for file in fs::read_dir(dir)? {
                    let file = file?;
                    if file.file_type()?.is_file()
                        && file.path().extension().is_some_and(|s| s == "json")
                        && let Err(err) = finish(&file.path(), &session)
                    {
                        eprintln!("inforest: retained {}: {err}", file.path().display());
                    }
                }
            }
        }
    }
    Ok(())
}
