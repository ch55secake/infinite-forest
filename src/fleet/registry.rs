use std::{
    collections::BTreeMap,
    env, fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use super::check_alias;

#[derive(Subcommand)]
pub enum HostCommand {
    /// Register or update an SSH alias, or set the roots for `local`.
    Add {
        host: String,
        /// Absolute projects directory on that machine (repeatable; default: ~/Projects).
        #[arg(long, value_name = "DIR")]
        projects: Vec<PathBuf>,
    },
    /// Show this machine's configured search roots and SSH aliases.
    List,
    /// Forget an alias or restore the default local search root.
    Remove { host: String },
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Registry {
    pub hosts: BTreeMap<String, Registration>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Registration {
    #[serde(default)]
    pub projects: Vec<PathBuf>,
}

impl Registration {
    pub fn append_roots<'a>(&'a self, args: &mut Vec<&'a str>) {
        for path in &self.projects {
            args.extend(["--projects", path.to_str().expect("validated project path")]);
        }
    }
}

fn home() -> Result<PathBuf> {
    let home = PathBuf::from(env::var_os("HOME").context("set HOME to locate the host registry")?);
    ensure!(home.is_absolute(), "HOME must be absolute");
    Ok(home)
}

fn file() -> Result<PathBuf> {
    Ok(home()?.join(".forest/hosts.json"))
}

fn validate(host: &str, projects: &[PathBuf]) -> Result<()> {
    if host != "local" {
        check_alias(host)?;
    }
    for path in projects {
        ensure!(
            path.is_absolute() && path.to_str().is_some_and(|s| !s.contains(char::is_control)),
            "expected an absolute projects directory on {host}"
        );
    }
    Ok(())
}

impl Registry {
    pub fn local_projects(&self) -> Result<Vec<PathBuf>> {
        if let Some(local) = self.hosts.get("local")
            && !local.projects.is_empty()
        {
            return Ok(local.projects.clone());
        }
        Ok(vec![home()?.join("Projects")])
    }

    pub fn load() -> Result<Self> {
        let path = file()?;
        let config: Self = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("invalid {}", path.display()))?,
            Err(err) if err.kind() == ErrorKind::NotFound => Self::default(),
            Err(err) => return Err(err.into()),
        };
        for (host, entry) in &config.hosts {
            validate(host, &entry.projects)?;
        }
        Ok(config)
    }

    fn save(&self, path: &Path) -> Result<()> {
        ensure!(!path.is_symlink(), "refusing to replace {}", path.display());
        let mut tmp = NamedTempFile::new_in(path.parent().context("missing registry directory")?)?;
        serde_json::to_writer_pretty(&mut tmp, self)?;
        writeln!(tmp)?;
        tmp.persist(path)?;
        Ok(())
    }
}

impl HostCommand {
    pub fn run(self, json: bool) -> Result<()> {
        let mut registry = if let Self::List = self {
            Registry::load()?
        } else {
            let path = file()?;
            fs::create_dir_all(path.parent().context("missing registry directory")?)?;
            let lock = fs::File::options()
                .create(true)
                .append(true)
                .open(path.with_extension("lock"))?;
            lock.lock()?;
            let mut registry = Registry::load()?;
            match self {
                Self::Add { host, mut projects } => {
                    validate(&host, &projects)?;
                    projects.sort();
                    projects.dedup();
                    registry.hosts.insert(host, Registration { projects });
                }
                Self::Remove { host } => {
                    ensure!(
                        registry.hosts.remove(&host).is_some(),
                        "no registration for {host}"
                    );
                }
                Self::List => unreachable!(),
            }
            registry.save(&path)?;
            registry
        };
        registry.hosts.entry("local".into()).or_default();
        if json {
            println!("{}", serde_json::to_string(&registry)?);
        } else {
            for (host, entry) in registry.hosts {
                if entry.projects.is_empty() {
                    println!("{host}\t(default)");
                }
                for path in entry.projects {
                    println!("{host}\t{}", path.display());
                }
            }
        }
        Ok(())
    }
}
