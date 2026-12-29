use std::{
    env, fs,
    io::{ErrorKind, Write},
    os::unix::fs::MetadataExt,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
};

use anyhow::{Context, Result, ensure};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use super::{Prewarm, Workspaces};
use crate::{git, workspace::Acquired};

#[derive(Clone, Copy, ValueEnum)]
pub enum Automatic {
    On,
    Off,
    Status,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    enabled: bool,
}

impl Settings {
    fn path() -> Result<PathBuf> {
        let home =
            PathBuf::from(env::var_os("HOME").context("set HOME to locate prewarm settings")?);
        ensure!(home.is_absolute(), "HOME must be absolute");
        Ok(home.join(".forest/prewarm.json"))
    }

    fn load() -> Result<Self> {
        let path = Self::path()?;
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("invalid {}", path.display())),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }
}

impl Automatic {
    pub fn configure(self, json: bool) -> Result<()> {
        let mut settings = Settings::load()?;
        let enabled = match self {
            Self::On => true,
            Self::Off => false,
            Self::Status => settings.enabled,
        };
        if settings.enabled != enabled {
            let path = Settings::path()?;
            ensure!(!path.is_symlink(), "refusing to replace {}", path.display());
            let dir = path.parent().context("missing settings directory")?;
            fs::create_dir_all(dir)?;
            settings.enabled = enabled;
            let mut tmp = NamedTempFile::new_in(dir)?;
            serde_json::to_writer(&mut tmp, &settings)?;
            writeln!(tmp)?;
            tmp.persist(path)?;
        }
        if json {
            println!("{}", serde_json::to_string(&settings)?);
        } else {
            println!(
                "Automatic local prewarming: {}",
                if enabled { "on" } else { "off" }
            );
        }
        Ok(())
    }
}

impl Workspaces {
    // Never wait for a refill on the acquisition path. The CLI may exit
    // immediately, while a long-lived MCP server must reap its children.
    pub(crate) fn schedule_refill(&self, claim: &Acquired) -> Result<()> {
        if env::var_os("FOREST_REFILL").is_some() || !Settings::load()?.enabled {
            return Ok(());
        }
        let root = claim.path.parent().context("missing worktree root")?;
        let mut cmd = Command::new(env::current_exe()?);
        git::clear_environment(&mut cmd);
        let mut child = cmd
            .arg("-C")
            .arg(self.repo.directory())
            .arg("--root")
            .arg(root)
            .arg("refill")
            .arg(self.repo.common())
            .arg(&claim.head)
            .env("FOREST_REFILL", "1")
            .env_remove("FOREST_SESSION")
            .env_remove("FOREST_ASSIGNMENT")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()?;
        thread::Builder::new().spawn(move || {
            let _ = child.wait();
        })?;
        Ok(())
    }

    pub fn background_refill(&self, common: &Path, head: String) -> Result<()> {
        ensure!(
            self.repo.common() == common,
            "repository changed before refill"
        );
        // Coalesce bursts for one target without dropping requests for
        // other roots or commits. Replan after the active refill finishes.
        ensure!(
            matches!(head.len(), 40 | 64) && head.bytes().all(|b| b.is_ascii_hexdigit()),
            "expected a resolved commit"
        );
        let root = self
            .root
            .as_ref()
            .context("missing worktree root")?
            .metadata()?;
        let path = common.join(format!(
            "infinite-forest-queued-{}-{}-{head}.lock",
            root.dev(),
            root.ino()
        ));
        let queued = fs::File::options().create(true).append(true).open(&path)?;
        if queued.try_lock().is_err() {
            return Ok(());
        }
        let _refill = self.refill_lock()?;
        fs::remove_file(path)?;
        drop(queued);
        if Settings::load()?.enabled {
            self.refill(&Prewarm {
                base: Some(head),
                count: None,
                adaptive: true,
                preview: false,
            })?;
        }
        Ok(())
    }
}
