use std::{path::Path, process::Command};

use anyhow::{Context, Result, ensure};
use clap::Args;
use serde::Deserialize;

use super::discovery::{origin, valid_part};
use crate::git::Repository;

// Resolve a PR once on the caller. SSH peers only need Git and inforest.
#[derive(Args)]
pub(super) struct Filter {
    #[arg(long)]
    pub origin: Option<String>,
    #[arg(long, allow_hyphen_values = true)]
    pub branch: Option<String>,
    #[arg(long, allow_hyphen_values = true)]
    pub session: Option<String>,
}

impl Filter {
    pub fn resolve(
        directory: &Path,
        branch: Option<String>,
        session: Option<String>,
        pr: Option<String>,
    ) -> Result<Self> {
        ensure!(
            pr.is_none() || branch.is_none(),
            "choose either a branch or a pull request"
        );
        for value in branch.iter().chain(&session) {
            ensure!(
                !value.trim().is_empty() && !value.contains(char::is_control),
                "expected a non-empty branch or session without control characters"
            );
        }
        let Some(pr) = pr else {
            return Ok(Self {
                origin: None,
                branch,
                session,
            });
        };
        let (origin, branch) = pull_request(directory, &pr)?;
        Ok(Self {
            origin: Some(origin),
            branch: Some(branch),
            session,
        })
    }

    pub fn append<'a>(&'a self, args: &mut Vec<&'a str>) {
        for (flag, value) in [
            ("--origin", &self.origin),
            ("--branch", &self.branch),
            ("--session", &self.session),
        ] {
            if let Some(value) = value {
                args.extend([flag, value]);
            }
        }
    }
}

fn pull_request(directory: &Path, pr: &str) -> Result<(String, String)> {
    const USAGE: &str =
        "expected a GitHub pull request URL, OWNER/REPO#NUMBER or a positive number";
    let current;
    let (project, number) = if let Some(path) = pr.strip_prefix("https://github.com/") {
        path.trim_end_matches('/')
            .split_once("/pull/")
            .context(USAGE)?
    } else if let Some(pair) = pr.split_once('#') {
        pair
    } else {
        ensure!(pr.bytes().all(|b| b.is_ascii_digit()), "{USAGE}");
        current =
            origin(&Repository::open(directory)?).context("no network origin for pull request")?;
        (
            current
                .strip_prefix("github.com/")
                .context("expected a GitHub origin")?,
            pr,
        )
    };
    let (owner, repo) = project.split_once('/').context(USAGE)?;
    ensure!(valid_part(owner) && valid_part(repo), "{USAGE}");
    let number = number.parse::<u64>().context(USAGE)?;
    ensure!(number > 0, "{USAGE}");
    let response = Command::new("gh")
        .env("GH_PROMPT_DISABLED", "1")
        .args([
            "api",
            "--hostname",
            "github.com",
            &format!("repos/{project}/pulls/{number}"),
        ])
        .output()
        .context("install and authenticate the GitHub CLI (gh) to search by pull request")?;
    ensure!(
        response.status.success(),
        "could not read {project}#{number}: {}",
        String::from_utf8_lossy(&response.stderr).trim()
    );
    #[derive(Deserialize)]
    struct Pull {
        head: Head,
    }
    #[derive(Deserialize)]
    struct Head {
        r#ref: String,
        repo: Option<Repo>,
    }
    #[derive(Deserialize)]
    struct Repo {
        full_name: String,
    }
    let head = serde_json::from_slice::<Pull>(&response.stdout)
        .context("invalid pull request response from gh")?
        .head;
    let repo = head
        .repo
        .context("pull request head repository is unavailable")?;
    Ok((
        format!("github.com/{}", repo.full_name.to_ascii_lowercase()),
        head.r#ref,
    ))
}
