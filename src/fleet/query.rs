use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use serde::de::DeserializeOwned;

use super::{discovery, registry::Registration, ssh};
use crate::{
    git::{Repository, git, output},
    parallel,
    storage::{self, Optimize, Storage},
    workspace::Inventory,
};

// Keep lookup and inspection in the same process on the repository's host.
// A discovered path is never a destination for an assignment or a transfer.
#[derive(Args)]
pub struct Query {
    #[command(flatten)]
    roots: discovery::Roots,
    #[arg(long)]
    origin: String,
    #[arg(long)]
    ancestor: String,
    #[command(subcommand)]
    operation: Operation,
}

#[derive(Subcommand)]
enum Operation {
    List,
    Storage(Storage),
    Optimize(Optimize),
}

pub(super) struct Identity {
    origin: String,
    ancestor: String,
}

// Different tips and branch names are normal. Require the same observed
// first-parent root; if shallow or unrelated histories disagree, fail closed.
fn ancestor(repo: &Repository) -> Result<String> {
    // The first linked checkout found in a root can be on an orphan branch.
    // Always compare the primary HEAD in the common Git directory.
    let root = output(git(repo.common()).env("GIT_NO_LAZY_FETCH", "1").args([
        "--no-replace-objects",
        "rev-list",
        "--first-parent",
        "--max-parents=0",
        "HEAD",
    ]))?;
    ensure!(!root.is_empty(), "cannot establish Git history");
    Ok(root)
}

impl Identity {
    pub fn read(repo: &Repository) -> Result<Self> {
        Ok(Self {
            origin: discovery::origin(repo)
                .context("no network origin; configure a repository mapping")?,
            ancestor: ancestor(repo)?,
        })
    }

    pub fn query<T: DeserializeOwned>(
        &self,
        host: &str,
        entry: &Registration,
        args: &[&str],
    ) -> Result<T> {
        let mut parts = vec![
            "query",
            "--origin",
            &self.origin,
            "--ancestor",
            &self.ancestor,
        ];
        entry.append_roots(&mut parts);
        parts.extend(args);
        ssh(host, &parts, None)
    }
}

impl Query {
    pub fn run(self) -> Result<String> {
        let (repos, unavailable) = discovery::discover(&self.roots.resolve()?);
        let matches = parallel::map(repos, |repo| {
            if discovery::origin(&repo).as_ref() == Some(&self.origin)
                && ancestor(&repo).as_ref().ok() == Some(&self.ancestor)
            {
                Some(repo)
            } else {
                None
            }
        });
        let mut matches = matches.into_iter().flatten();
        let repo = matches.next().with_context(|| format!(
            "no clone of {} with matching Git history ({} unavailable paths); configure a repository mapping",
            self.origin, unavailable.len()
        ))?;
        ensure!(
            matches.next().is_none(),
            "multiple clones of {}; configure a repository mapping",
            self.origin
        );
        Ok(match self.operation {
            Operation::List => serde_json::to_string(&Inventory::read(&repo)?)?,
            Operation::Storage(request) => {
                serde_json::to_string(&storage::report(&repo, &request)?)?
            }
            Operation::Optimize(request) => {
                ensure!(request.preview, "expected a storage preview");
                serde_json::to_string(&storage::preview(&repo, &request)?)?
            }
        })
    }
}
