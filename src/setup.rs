use std::{
    env, fs,
    io::{ErrorKind, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use clap::Args;
use serde_json::{Value, json};
use tempfile::NamedTempFile;
use toml_edit::{Array, DocumentMut, Item, Table, value};

const SKILL: &str = include_str!("../integrations/skills/inforest/SKILL.md");
const PLUGIN: &str = include_str!("../integrations/opencode/inforest.js");
const HOOKS: &str = include_str!("../integrations/codex/hooks.json");
// Upgrade only the command shipped by the original adapter.
const LEGACY_HOOK: &str = r#"python3 "${CODEX_HOME:-$HOME/.codex}/hooks/inforest.py""#;

#[derive(Args)]
pub struct Setup {
    /// Install the OpenCode V2 worktree strategy.
    #[arg(long)]
    opencode: bool,
    /// Register the Codex MCP server and lifecycle hooks.
    #[arg(long)]
    codex: bool,
    /// List changes without writing files.
    #[arg(long)]
    dry_run: bool,
}

fn installed(name: &str) -> bool {
    let Some(path) = env::var_os("PATH") else {
        return false;
    };
    env::split_paths(&path).any(|dir| {
        dir.join(name)
            .metadata()
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    })
}

fn config_dir(key: &str, default: PathBuf) -> Result<PathBuf> {
    let path = env::var_os(key)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or(default);
    ensure!(path.is_absolute(), "{key} must be an absolute path");
    Ok(path)
}

// Prepare every edit before writing anything. A malformed config or an
// unrelated file occupying an adapter path must not cause a partial install.
struct Edit {
    path: PathBuf,
    before: Option<String>,
    after: String,
}

fn read(path: &Path) -> Result<Option<String>> {
    if let Ok(meta) = fs::metadata(path) {
        ensure!(meta.is_file(), "expected a regular file");
    }
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

impl Edit {
    fn plan(
        edits: &mut Vec<Self>,
        path: PathBuf,
        merge: impl FnOnce(Option<&str>) -> Result<String>,
    ) -> Result<()> {
        let before = read(&path).with_context(|| format!("reading {}", path.display()))?;
        let after =
            merge(before.as_deref()).with_context(|| format!("configuring {}", path.display()))?;
        if before.as_ref() == Some(&after) {
            return Ok(());
        }
        ensure!(
            !path.is_symlink(),
            "refusing to replace symlink {}",
            path.display()
        );
        edits.push(Self {
            path,
            before,
            after,
        });
        Ok(())
    }

    fn apply(&self) -> Result<()> {
        let dir = self.path.parent().context("missing config directory")?;
        fs::create_dir_all(dir)?;
        let mut file = NamedTempFile::new_in(dir)?;
        file.write_all(self.after.as_bytes())?;
        if self.before.is_some() {
            let meta = self.path.symlink_metadata()?;
            ensure!(
                meta.is_file() && read(&self.path)? == self.before,
                "file changed during setup"
            );
            file.as_file().set_permissions(meta.permissions())?;
            file.persist(&self.path)?;
        } else {
            file.persist_noclobber(&self.path)?;
        }
        Ok(())
    }
}

fn asset(old: Option<&str>, content: &str) -> Result<String> {
    ensure!(
        old.is_none_or(|text| text == content
            || text.starts_with("// Managed by inforest setup.\n")
            || text.contains("\n<!-- Managed by inforest setup. -->\n")),
        "an unmanaged file already exists; move it aside before running setup"
    );
    Ok(content.to_owned())
}

fn mcp(old: Option<&str>) -> Result<String> {
    let old = old.unwrap_or_default();
    let mut doc = old
        .parse::<DocumentMut>()
        .map_err(|err| anyhow::anyhow!("invalid TOML: {}", err.message()))?;
    let servers = doc.entry("mcp_servers").or_insert_with(|| {
        let mut table = Table::new();
        table.set_implicit(true);
        Item::Table(table)
    });
    let servers = servers
        .as_table_like_mut()
        .context("expected an mcp_servers table")?;
    if let Some(server) = servers.get("inforest") {
        let command = server.get("command").and_then(Item::as_str);
        let args = server.get("args").and_then(Item::as_array);
        ensure!(
            command.is_some_and(|s| Path::new(s).ends_with("inforest"))
                && args.is_some_and(
                    |a| a.len() == 1 && a.get(0).and_then(|v| v.as_str()) == Some("mcp")
                ),
            "the inforest MCP name is already in use"
        );
        return Ok(old.to_owned());
    }
    let mut server = Table::new();
    server["command"] = value("inforest");
    server["args"] = value(Array::from_iter(["mcp"]));
    servers.insert("inforest", Item::Table(server));
    Ok(doc.to_string())
}

fn hooks(old: Option<&str>) -> Result<String> {
    let Some(old) = old else {
        return Ok(HOOKS.to_owned());
    };
    let mut config: Value = serde_json::from_str(old)?;
    let defaults: Value = serde_json::from_str(HOOKS)?;
    let hooks = config
        .as_object_mut()
        .context("expected a JSON object")?
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("expected a hooks object")?;
    let mut changed = false;
    for (event, required) in defaults["hooks"]
        .as_object()
        .context("invalid bundled hooks")?
    {
        let command = &required[0]["hooks"][0]["command"];
        let groups = hooks
            .entry(event)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .with_context(|| format!("expected an array for {event}"))?;
        let mut found = false;
        for group in &mut *groups {
            let handlers = group
                .get_mut("hooks")
                .and_then(Value::as_array_mut)
                .context("expected a hook group")?;
            for handler in handlers {
                if handler["type"] != "command" {
                    continue;
                }
                if handler["command"] == LEGACY_HOOK {
                    handler["command"] = command.clone();
                    changed = true;
                }
                found |= &handler["command"] == command;
            }
        }
        if !found {
            groups.push(required[0].clone());
            changed = true;
        }
    }
    if !changed {
        return Ok(old.to_owned());
    }
    Ok(serde_json::to_string_pretty(&config)? + "\n")
}

impl Setup {
    pub fn install(self, json_output: bool) -> Result<()> {
        let home = PathBuf::from(env::var_os("HOME").context("set HOME")?);
        ensure!(home.is_absolute(), "HOME must be an absolute path");
        let auto = !self.opencode && !self.codex;
        let opencode = self.opencode || (auto && installed("opencode"));
        let codex = self.codex || (auto && installed("codex"));
        ensure!(
            opencode || codex,
            "no supported client on PATH; specify --opencode or --codex"
        );
        let mut edits = Vec::new();
        Edit::plan(
            &mut edits,
            home.join(".agents/skills/inforest/SKILL.md"),
            |old| asset(old, SKILL),
        )?;
        if opencode {
            let dir = config_dir("XDG_CONFIG_HOME", home.join(".config"))?;
            Edit::plan(
                &mut edits,
                dir.join("opencode/plugins/inforest.js"),
                |old| asset(old, PLUGIN),
            )?;
        }
        if codex {
            let dir = config_dir("CODEX_HOME", home.join(".codex"))?;
            Edit::plan(&mut edits, dir.join("config.toml"), mcp)?;
            Edit::plan(&mut edits, dir.join("hooks.json"), hooks)?;
        }
        if !self.dry_run {
            for edit in &edits {
                edit.apply()
                    .with_context(|| format!("writing {}", edit.path.display()))?;
            }
        }
        let changed: Vec<_> = edits.iter().map(|edit| &edit.path).collect();
        if json_output {
            println!(
                "{}",
                json!({"opencode":opencode, "codex":codex, "dry_run":self.dry_run, "changed":changed})
            );
        } else if changed.is_empty() {
            println!("Agent integrations are up to date.");
        } else {
            let action = if self.dry_run {
                "Would update"
            } else {
                "Updated"
            };
            for path in changed {
                println!("{action} {}", path.display());
            }
            if !self.dry_run && codex {
                println!("Review the inforest hooks in Codex with /hooks.");
            }
        }
        Ok(())
    }
}
