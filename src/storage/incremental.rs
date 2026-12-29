use std::{
    collections::HashMap,
    fs::{self, File, Metadata},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use super::private;

const FILE: &str = "infinite-forest-storage-v1.json";
const MAX_BYTES: u64 = 32 << 20;
const MAX_FILES: usize = 100_000;
const MAX_AGE: Duration = Duration::from_secs(60);

// Never persist file names or contents. The device and checkout identity
// belong to the snapshot; every measured file is on that same device.
#[derive(Serialize, Deserialize, PartialEq, Hash)]
pub(super) struct Stamp {
    modified: (i64, i64),
    changed: (i64, i64),
    len: u64,
    blocks: u64,
    mode: u32,
    links: u64,
}

impl From<&Metadata> for Stamp {
    fn from(meta: &Metadata) -> Self {
        Self {
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
            len: meta.len(),
            blocks: meta.blocks(),
            mode: meta.mode(),
            links: meta.nlink(),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    root: (u64, u64),
    registrations: Option<SystemTime>,
    started: SystemTime,
    files: HashMap<u64, (Stamp, Option<u64>)>,
}

fn read(path: &Path) -> Option<Snapshot> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return None;
    }
    let mut data = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_BYTES).read_to_end(&mut data).ok()?;
    serde_json::from_slice(&data).ok()
}

pub(super) struct Cache {
    path: PathBuf,
    previous: HashMap<u64, (Stamp, Option<u64>)>,
    next: Snapshot,
    reused: u64,
}

impl Cache {
    pub fn open(admin: &Path, root: &Metadata, common: &Path, refresh: bool) -> Self {
        let path = admin.join(FILE);
        let root = (root.dev(), root.ino());
        let registrations = fs::metadata(common.join("worktrees"))
            .and_then(|m| m.modified())
            .ok();
        let mut next = Snapshot {
            root,
            registrations,
            started: SystemTime::now(),
            files: HashMap::new(),
        };
        let mut previous = HashMap::new();
        if !refresh
            && let Some(saved) = read(&path)
            && saved.root == root
            && saved.registrations == registrations
            && saved.started.elapsed().is_ok_and(|age| age < MAX_AGE)
        {
            // A busy checkout must not keep old samples alive indefinitely.
            next.started = saved.started;
            previous = saved.files;
        }
        Self {
            path,
            previous,
            next,
            reused: 0,
        }
    }

    pub fn bytes(&mut self, root: &Path, path: &Path, meta: &Metadata) -> Option<u64> {
        let stamp = Stamp::from(meta);
        let bytes = match self.previous.get(&meta.ino()) {
            Some((old, bytes)) if *old == stamp => {
                self.reused += 1;
                *bytes
            }
            _ => private::bytes(&root.join(path), meta),
        };
        if self.next.files.len() < MAX_FILES {
            self.next.files.insert(meta.ino(), (stamp, bytes));
        }
        bytes
    }

    pub fn finish(self) -> u64 {
        if self.previous.len() != self.next.files.len()
            || self.reused != self.next.files.len() as u64
        {
            // Cache writes are optional, including in read-only repositories.
            let _ = self.save();
        }
        self.reused
    }

    fn save(&self) -> anyhow::Result<()> {
        let data = serde_json::to_vec(&self.next)?;
        if data.len() as u64 <= MAX_BYTES {
            let mut tmp = NamedTempFile::new_in(self.path.parent().expect("Git admin directory"))?;
            tmp.write_all(&data)?;
            tmp.persist(&self.path)?;
        }
        Ok(())
    }
}
