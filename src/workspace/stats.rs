use std::{collections::BTreeMap, fs, io::ErrorKind, time::Duration};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use super::{Acquired, Workspaces};
use crate::cache::Warm;

const FILE: &str = "infinite-forest-stats-v1.json";

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Client {
    Cli,
    Mcp,
    Run,
    Handoff,
    Opencode,
    Codex,
}

impl Client {
    // Keep only fixed categories, never arbitrary session IDs or executable names.
    pub(super) fn for_session(self, session: &str) -> Self {
        match (self, session.split_once(':')) {
            (Self::Cli | Self::Mcp, Some(("opencode", _))) => Self::Opencode,
            (Self::Cli | Self::Mcp, Some(("codex", _))) => Self::Codex,
            (client, _) => client,
        }
    }
}

#[derive(Default, Deserialize, Serialize)]
pub struct Counts {
    pub assignments: u64,
    pub checkout_us: u64,
    pub prewarmed: u64,
    pub reused: u64,
    pub cloned: u64,
    pub cargo_hits: u64,
}

type Stats = BTreeMap<Client, Counts>;

impl Workspaces {
    pub fn stats(&self) -> Result<Stats> {
        match fs::read(self.repo.common().join(FILE)) {
            Ok(data) => Ok(serde_json::from_slice(&data)?),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Stats::new()),
            Err(error) => Err(error.into()),
        }
    }

    // Serialized by the assignment lock. Readers only see complete snapshots.
    pub(super) fn observe(
        &self,
        client: Client,
        claim: &Acquired,
        elapsed: Duration,
    ) -> Result<()> {
        let mut stats = self.stats()?;
        let counts = stats.entry(client).or_default();
        let add = |n: &mut u64, delta| *n = n.saturating_add(delta);
        add(&mut counts.assignments, 1);
        add(&mut counts.checkout_us, elapsed.as_micros() as u64);
        add(&mut counts.prewarmed, claim.prewarmed.into());
        add(
            &mut counts.reused,
            (!claim.created && !claim.prewarmed).into(),
        );
        add(&mut counts.cloned, (claim.cloned.files > 0).into());
        add(
            &mut counts.cargo_hits,
            matches!(claim.warm, Some(Warm::Cloned(_))).into(),
        );
        let mut temp = NamedTempFile::new_in(self.repo.common())?;
        serde_json::to_writer(&mut temp, &stats)?;
        temp.persist(self.repo.common().join(FILE))?;
        Ok(())
    }
}
