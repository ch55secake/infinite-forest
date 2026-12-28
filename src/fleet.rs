use std::{
    collections::BTreeMap,
    fs,
    io::ErrorKind,
    path::PathBuf,
    process::{Command, Stdio},
    sync::LazyLock,
};

use anyhow::{Context, Result, ensure};
use clap::Args;
use rmcp::schemars;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::git::Repository;
use crate::parallel;

mod discovery;
mod query;
mod registry;
mod search;
pub use discovery::{Fleet, Scan, ScanArgs};
pub use query::Query;
pub use registry::HostCommand;

#[derive(Args, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct List {
    /// Include matching clones on registered SSH hosts.
    #[arg(long)]
    #[serde(default)]
    pub all_hosts: bool,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub hosts: BTreeMap<String, Remote>,
    pub budget_gib: Option<u64>,
    pub min_free_gib: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Remote {
    repository: PathBuf,
    root: Option<PathBuf>,
}

impl Config {
    pub fn load(repo: &Repository) -> Result<Self> {
        let path = repo.common().join("infinite-forest-hosts.json");
        match fs::read(&path) {
            Ok(data) => {
                serde_json::from_slice(&data).with_context(|| format!("invalid {}", path.display()))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }
}

pub fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn check_alias(host: &str) -> Result<()> {
    ensure!(
        host != "local"
            && !host.is_empty()
            && !host.starts_with('-')
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
        "expected an SSH host alias"
    );
    Ok(())
}

impl Remote {
    pub fn call<T: DeserializeOwned>(
        &self,
        host: &str,
        args: &[&str],
        input: Option<fs::File>,
    ) -> Result<T> {
        ensure!(
            self.repository.is_absolute(),
            "remote repository must be absolute"
        );
        let mut parts = vec![
            "-C",
            self.repository.to_str().context("invalid remote path")?,
        ];
        if let Some(root) = &self.root {
            ensure!(root.is_absolute(), "remote worktree root must be absolute");
            parts.extend(["--root", root.to_str().context("invalid remote root")?]);
        }
        parts.extend(args);
        ssh(host, &parts, input)
    }
}

fn ssh<T: DeserializeOwned>(host: &str, args: &[&str], input: Option<fs::File>) -> Result<T> {
    check_alias(host)?;
    let command = ["inforest", "--json"]
        .into_iter()
        .chain(args.iter().copied())
        .map(quote)
        .collect::<Vec<_>>()
        .join(" ");
    let result = Command::new("ssh")
        .args([
            "-T",
            "-oBatchMode=yes",
            "-oConnectTimeout=10",
            "-oServerAliveInterval=15",
            "-oServerAliveCountMax=2",
            "--",
            host,
        ])
        .arg(command)
        .stdin(input.map(Stdio::from).unwrap_or_else(Stdio::null))
        .output()?;
    if !result.status.success() {
        #[derive(Deserialize)]
        struct Failure {
            error: String,
        }
        if let Ok(failure) = serde_json::from_slice::<Failure>(&result.stderr) {
            anyhow::bail!("{}", failure.error);
        }
        anyhow::bail!(
            "ssh {host} ({}): {}",
            result.status,
            String::from_utf8_lossy(&result.stderr).trim()
        );
    }
    serde_json::from_slice(&result.stdout).context("invalid remote inforest response")
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum Scope<T> {
    Local(T),
    Fleet { hosts: Vec<Host<T>> },
}

#[derive(Serialize)]
pub struct Host<T> {
    host: String,
    data: Option<T>,
    error: Option<String>,
}

impl<T> Host<T> {
    fn new(host: String, result: Result<T>) -> Self {
        let (data, error) = match result {
            Ok(data) => (Some(data), None),
            Err(e) => (None, Some(format!("{e:#}"))),
        };
        Self { host, data, error }
    }
}

impl<T: DeserializeOwned + Send> Scope<T> {
    pub fn collect(repo: &Repository, all_hosts: bool, local: T, args: &[&str]) -> Result<Self> {
        if !all_hosts {
            return Ok(Self::Local(local));
        }
        let mapped = Config::load(repo)?.hosts;
        let mut targets = registry::Registry::load()?.hosts;
        targets.remove("local");
        for alias in mapped.keys() {
            targets.entry(alias.clone()).or_default();
        }
        // Explicit paths also support local remotes and unrelated branch histories.
        // Only walk HEAD if at least one alias needs automatic discovery.
        let identity = LazyLock::new(|| query::Identity::read(repo));
        let mut hosts = vec![Host::new("local".into(), Ok(local))];
        hosts.extend(parallel::map(targets, |(host, entry)| {
            let result = match mapped.get(&host) {
                Some(remote) => remote.call(&host, args, None),
                None => identity
                    .as_ref()
                    .map_err(|e| anyhow::anyhow!("{e:#}"))
                    .and_then(|id| id.query(&host, &entry, args)),
            };
            Host::new(host, result)
        }));
        Ok(Self::Fleet { hosts })
    }

    pub fn print(self, render: impl Fn(T)) {
        match self {
            Self::Local(data) => render(data),
            Self::Fleet { hosts } => {
                for host in hosts {
                    println!("{}:", host.host);
                    if let Some(data) = host.data {
                        render(data);
                    }
                    if let Some(error) = host.error {
                        eprintln!("{} unavailable: {error}", host.host);
                    }
                }
            }
        }
    }
}
