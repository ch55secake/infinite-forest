use std::{fs, io::ErrorKind};

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::git::Repository;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub budget_gib: Option<u64>,
    pub min_free_gib: Option<u64>,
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
