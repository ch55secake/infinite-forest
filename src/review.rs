use anyhow::{Result, ensure};
use clap::Args;
use rmcp::schemars;
use serde::{Deserialize, Serialize};

use crate::git::{Repository, git, output};

#[derive(Args, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Review {
    /// Commit to inspect (default HEAD).
    revision: Option<String>,
    /// Show a repository-relative UTF-8 file from this commit.
    #[arg(long, conflicts_with = "base")]
    file: Option<String>,
    /// Show the patch from this base to the selected commit.
    #[arg(long)]
    base: Option<String>,
}

#[derive(Serialize)]
pub struct Reviewed {
    head: String,
    pub content: String,
}

pub fn review(repo: &Repository, request: Review) -> Result<Reviewed> {
    let command = || git(repo.directory());
    let resolve = |name: &str| {
        output(command().args([
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{name}^{{commit}}"),
        ]))
    };
    let head = resolve(request.revision.as_deref().unwrap_or("HEAD"))?;
    ensure!(
        request.file.is_none() || request.base.is_none(),
        "choose a file or a base"
    );
    let mut cmd = command();
    if let Some(file) = request.file {
        ensure!(
            file.split('/').all(|part| !matches!(part, "" | "." | "..")),
            "expected a repository-relative file"
        );
        let spec = format!("{head}:{file}");
        ensure!(
            output(command().args(["cat-file", "-t", &spec]))? == "blob",
            "expected a file"
        );
        cmd.args(["cat-file", "blob", &spec]);
    } else if let Some(base) = request.base {
        cmd.args([
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            &resolve(&base)?,
            &head,
            "--",
        ]);
    } else {
        cmd.args(["ls-tree", "--full-tree", "-r", "--name-only", &head]);
    }
    let content = String::from_utf8(crate::git::bytes(&mut cmd)?)?;
    Ok(Reviewed { head, content })
}
