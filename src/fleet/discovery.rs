use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use clap::Args;
use rmcp::schemars;
use serde::{Deserialize, Serialize};

use super::{Host, Scope, registry::Registry, search::Filter, ssh};
use crate::{
    git::{Repository, git, output},
    parallel,
    workspace::Entry,
};

#[derive(Args, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Fleet {
    /// Only inspect this machine's project roots.
    #[arg(long)]
    #[serde(default)]
    local: bool,
    /// Exact local branch name across repositories.
    #[arg(long, conflicts_with = "pr")]
    branch: Option<String>,
    /// Active writer session shared by related checkouts.
    #[arg(long, allow_hyphen_values = true)]
    session: Option<String>,
    /// GitHub pull request URL, OWNER/REPO#NUMBER or number in the current repository.
    #[arg(long)]
    pr: Option<String>,
}

// One request per SSH alias. A scan never follows another machine's aliases.
#[derive(Args)]
pub struct ScanArgs {
    #[command(flatten)]
    roots: Roots,
    #[command(flatten)]
    filter: Filter,
}

#[derive(Args)]
pub(super) struct Roots {
    #[arg(long)]
    projects: Vec<PathBuf>,
}

#[derive(Serialize, Deserialize)]
pub struct Scan {
    pub repositories: Vec<Project>,
    pub unavailable: Vec<Unavailable>,
}

#[derive(Serialize, Deserialize)]
pub struct Project {
    pub repository: PathBuf,
    pub origin: Option<String>,
    pub worktrees: Vec<Entry>,
    pub unavailable: Vec<Unavailable>,
}

#[derive(Serialize, Deserialize)]
pub struct Unavailable {
    pub path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub error: String,
}

impl Unavailable {
    fn new(path: &Path, error: anyhow::Error) -> Self {
        Self {
            path: path.to_string_lossy().into_owned().into(),
            branch: None,
            error: format!("{error:#}"),
        }
    }
}

// Never return a raw remote URL: credentials can appear in the authority,
// query or fragment. Local paths and unsupported transports have no fleet ID.
fn network_origin(url: &str) -> Option<String> {
    let (host, path) = if let Some((scheme, rest)) = url.split_once("://") {
        if !matches!(scheme, "https" | "http" | "ssh" | "git") {
            return None;
        }
        let (authority, path) = rest.split_once('/')?;
        (authority.rsplit('@').next()?, path)
    } else {
        let (authority, path) = url.split_once(':')?;
        if authority.contains('/') {
            return None;
        }
        (authority.rsplit('@').next()?, path)
    };
    let path = path.split(['?', '#']).next()?.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    if !host.split(':').all(valid_part) || !path.split('/').all(valid_part) {
        return None;
    }
    let host = host.to_ascii_lowercase();
    let mut id = format!("{host}/{path}");
    if host == "github.com" {
        id.make_ascii_lowercase();
    }
    Some(id)
}

pub(super) fn valid_part(part: &str) -> bool {
    !matches!(part, "" | "." | "..")
        && part
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

pub(super) fn origin(repo: &Repository) -> Option<String> {
    let url = output(git(repo.common()).args(["config", "--get", "remote.origin.url"])).ok()?;
    network_origin(&url)
}

// Inspect the root itself, projects and one level of organisation directories.
// Stop at repository boundaries rather than walking checkouts or build output.
fn visit(
    path: &Path,
    depth: u8,
    paths: &mut BTreeSet<PathBuf>,
    unavailable: &mut Vec<Unavailable>,
) -> Result<()> {
    ensure!(
        path.symlink_metadata()?.is_dir(),
        "expected a project directory"
    );
    if path.join(".git").try_exists()?
        || (path.join("HEAD").is_file()
            && path.join("objects").is_dir()
            && path.join("refs").is_dir())
    {
        paths.insert(path.to_owned());
    } else if depth > 0 {
        for child in fs::read_dir(path)? {
            let child = child?;
            if child.file_name().as_encoded_bytes().starts_with(b".")
                || !child.file_type()?.is_dir()
            {
                continue;
            }
            let dir = child.path();
            if let Err(error) = visit(&dir, depth - 1, paths, unavailable) {
                unavailable.push(Unavailable::new(&dir, error));
            }
        }
    }
    Ok(())
}

pub(super) fn discover(roots: &[PathBuf]) -> (Vec<Repository>, Vec<Unavailable>) {
    let mut paths = BTreeSet::new();
    let mut unavailable = Vec::new();
    for root in roots {
        if let Err(error) = visit(root, 2, &mut paths, &mut unavailable) {
            unavailable.push(Unavailable::new(root, error));
        }
    }
    let mut repos = BTreeMap::new();
    for result in parallel::map(paths, |path| {
        Repository::open(&path).map_err(|error| Unavailable::new(&path, error))
    }) {
        match result {
            Ok(repo) => {
                repos.entry(repo.common().to_owned()).or_insert(repo);
            }
            Err(problem) => unavailable.push(problem),
        }
    }
    (repos.into_values().collect(), unavailable)
}

impl Project {
    fn inspect(repo: &Repository, filter: &Filter) -> Result<Option<Self>> {
        let origin = origin(repo);
        if filter.origin.is_some() && filter.origin != origin {
            return Ok(None);
        }
        let trees = repo.worktrees()?;
        let repository = trees
            .first()
            .context("no primary registration")?
            .path
            .clone();
        let mut project = Self {
            repository,
            origin,
            worktrees: Vec::new(),
            unavailable: Vec::new(),
        };
        // Already parallel across repositories. Keep Git order within each one.
        for tree in trees {
            if tree.bare
                || (filter.branch.is_some() && tree.branch != filter.branch)
                || (filter.session.is_some() && (tree.primary || tree.branch.is_none()))
            {
                continue;
            }
            let path = tree.path.clone();
            let branch = tree.branch.clone();
            let error = match Entry::inspect(repo, tree) {
                Ok(entry) if entry.checkout.is_some() => {
                    if filter.session.is_none() || entry.session == filter.session {
                        project.worktrees.push(entry);
                    }
                    continue;
                }
                Ok(entry) if entry.tree.missing => "missing checkout".to_string(),
                Ok(entry) if entry.tree.prunable => "prunable registration".to_string(),
                Ok(_) => "cannot verify checkout".to_string(),
                Err(error) => format!("{error:#}"),
            };
            // A stale registration can name a branch but cannot identify a writer.
            if filter.session.is_none() {
                project.unavailable.push(Unavailable {
                    path,
                    branch,
                    error,
                });
            }
        }
        if (filter.session.is_some() || filter.branch.is_some())
            && project.worktrees.is_empty()
            && project.unavailable.is_empty()
        {
            return Ok(None);
        }
        Ok(Some(project))
    }
}

impl Scan {
    fn local(roots: &[PathBuf], filter: &Filter) -> Self {
        let (repos, mut unavailable) = discover(roots);
        let mut repositories = Vec::new();
        for result in parallel::map(repos, |repo| {
            Project::inspect(&repo, filter).map_err(|e| Unavailable::new(repo.directory(), e))
        }) {
            match result {
                Ok(Some(project)) => repositories.push(project),
                Ok(None) => {}
                Err(error) => unavailable.push(error),
            }
        }
        repositories.sort_by(|a, b| a.repository.cmp(&b.repository));
        unavailable.sort_by(|a, b| a.path.cmp(&b.path));
        Self {
            repositories,
            unavailable,
        }
    }
}

impl Roots {
    pub(super) fn resolve(self) -> Result<Vec<PathBuf>> {
        if self.projects.is_empty() {
            Registry::load()?.local_projects()
        } else {
            ensure!(
                self.projects.iter().all(|path| path.is_absolute()),
                "expected absolute project roots"
            );
            Ok(self.projects)
        }
    }
}

impl ScanArgs {
    pub fn run(self) -> Result<Scan> {
        Ok(Scan::local(&self.roots.resolve()?, &self.filter))
    }
}

impl Fleet {
    pub fn inspect(self, directory: &Path) -> Result<Scope<Scan>> {
        let filter = Filter::resolve(directory, self.branch, self.session, self.pr)?;
        let mut registry = Registry::load()?;
        let local = Scan::local(&registry.local_projects()?, &filter);
        let mut hosts = vec![Host::new("local".into(), Ok(local))];
        if !self.local {
            registry.hosts.remove("local");
            hosts.extend(parallel::map(registry.hosts, |(host, entry)| {
                let mut args = vec!["scan"];
                entry.append_roots(&mut args);
                filter.append(&mut args);
                let result = ssh(&host, &args, None);
                Host::new(host, result)
            }));
        }
        Ok(Scope::Fleet { hosts })
    }
}
