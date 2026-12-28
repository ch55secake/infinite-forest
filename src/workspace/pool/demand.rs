use std::{
    collections::HashSet,
    fs,
    io::ErrorKind,
    os::unix::fs::MetadataExt,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::{git::Repository, workspace::Acquired};

const FILE: &str = "infinite-forest-demand-v1.json";
const HISTORY: usize = 64;
const WINDOW: u64 = 30 * 60;
const BURST: u64 = 2 * 60;

#[derive(Deserialize, Serialize)]
struct Sample {
    device: u64,
    inode: u64,
    head: String,
    at: u64,
    hit: bool,
}

#[derive(Default, PartialEq, Serialize)]
pub struct Demand {
    pub recent: usize,
    pub burst: usize,
    pub hits: usize,
    pub limit: usize,
    #[serde(skip)]
    active: HashSet<String>,
}

fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

fn recent(repo: &Repository, now: u64) -> Result<Vec<Sample>> {
    let data = match fs::read(repo.common().join(FILE)) {
        Ok(data) => data,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut samples: Vec<Sample> =
        serde_json::from_slice(&data).with_context(|| format!("invalid {FILE}"))?;
    samples.retain(|s| now.checked_sub(s.at).is_some_and(|age| age < WINDOW));
    Ok(samples)
}

// Only new, pool-compatible assignments reach here, under the writer lock.
// Directory identity scopes demand without storing paths or client identifiers.
pub(crate) fn record(repo: &Repository, claim: &Acquired) -> Result<()> {
    let root = claim
        .path
        .parent()
        .context("missing worktree root")?
        .metadata()?;
    let at = now()?;
    let mut samples = recent(repo, at)?;
    samples.push(Sample {
        device: root.dev(),
        inode: root.ino(),
        head: claim.head.clone(),
        at,
        hit: claim.prewarmed,
    });
    samples.drain(..samples.len().saturating_sub(HISTORY));
    let mut temp = NamedTempFile::new_in(repo.common())?;
    serde_json::to_writer(&mut temp, &samples)?;
    temp.persist(repo.common().join(FILE))?;
    Ok(())
}

impl Demand {
    pub fn read(repo: &Repository, root: &Path, head: &str, limit: usize) -> Result<Self> {
        let mut demand = Self {
            limit,
            ..Self::default()
        };
        if !root.try_exists()? {
            return Ok(demand);
        }
        let root = root.metadata()?;
        let now = now()?;
        for s in recent(repo, now)? {
            if s.device != root.dev() || s.inode != root.ino() {
                continue;
            }
            if s.head == head {
                demand.recent += 1;
                demand.burst += usize::from(now - s.at < BURST);
                demand.hits += usize::from(s.hit);
            }
            demand.active.insert(s.head);
        }
        Ok(demand)
    }

    pub fn target(&self) -> usize {
        self.burst.max(usize::from(self.recent > 0)).min(self.limit)
    }

    pub fn active(&self, head: &str) -> bool {
        self.active.contains(head)
    }
}
