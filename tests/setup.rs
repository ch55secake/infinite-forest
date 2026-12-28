use std::{
    fs,
    os::unix::fs::{MetadataExt, symlink},
    path::Path,
    process::Command,
};

use serde_json::{Value, json};
use toml_edit::DocumentMut;

fn setup(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_inforest"));
    cmd.current_dir(home)
        .env_clear()
        .env("HOME", home)
        .env("PATH", home.join("bin"))
        .args(["--json", "setup"]);
    cmd
}

fn run(cmd: &mut Command) -> Value {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn detects_clients_and_previews_without_writing_outside_a_repo() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    assert!(!setup(home).output().unwrap().status.success());
    fs::create_dir(home.join("bin")).unwrap();
    symlink(env!("CARGO_BIN_EXE_inforest"), home.join("bin/opencode")).unwrap();
    let config = home.join("my config");
    let cmd = || {
        let mut cmd = setup(home);
        cmd.env("XDG_CONFIG_HOME", &config);
        cmd
    };
    let preview = run(cmd().arg("--dry-run"));
    assert_eq!(preview["opencode"], true);
    assert_eq!(preview["codex"], false);
    assert!(!config.exists());
    assert!(!home.join(".agents").exists());
    assert_eq!(run(&mut cmd())["changed"], preview["changed"]);
    let plugin = config.join("opencode/plugins/inforest.js");
    assert!(
        fs::read_to_string(&plugin)
            .unwrap()
            .contains("ctx.worktree.transform")
    );
    assert!(home.join(".agents/skills/inforest/SKILL.md").is_file());
    assert!(!home.join(".codex").exists());
    let inode = plugin.metadata().unwrap().ino();
    assert_eq!(run(&mut cmd())["changed"], json!([]));
    assert_eq!(plugin.metadata().unwrap().ino(), inode);

    symlink(env!("CARGO_BIN_EXE_inforest"), home.join("bin/codex")).unwrap();
    assert_eq!(run(cmd().arg("--opencode"))["changed"], json!([]));
    let all = run(&mut cmd());
    assert_eq!(all["codex"], true);
    assert!(home.join(".codex/config.toml").is_file());
    assert!(home.join(".codex/hooks.json").is_file());
}

#[test]
fn merges_codex_settings_and_migrates_only_the_old_inforest_command() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let codex = home.join("codex config");
    fs::create_dir(&codex).unwrap();
    let config = codex.join("config.toml");
    let hooks = codex.join("hooks.json");
    let existing =
        "# keep this comment\n[features]\nhooks = true\n[mcp_servers.other]\ncommand = 'other'\n";
    fs::write(&config, existing).unwrap();
    let custom = json!({"matcher":"startup","hooks":[{"type":"command","command":"my-command"}]});
    let old = json!({"type":"command","command":r#"python3 "${CODEX_HOME:-$HOME/.codex}/hooks/inforest.py""#,"timeout":5});
    fs::write(
        &hooks,
        json!({"hooks":{"SessionStart":[custom,{"hooks":[old]}],"Stop":[custom]}}).to_string(),
    )
    .unwrap();
    let install = || run(setup(home).env("CODEX_HOME", &codex).arg("--codex"));
    install();
    assert!(!home.join(".config").exists());
    assert!(!home.join(".codex").exists());
    let text = fs::read_to_string(&config).unwrap();
    assert!(text.starts_with(existing));
    let doc = text.parse::<DocumentMut>().unwrap();
    let server = &doc["mcp_servers"]["inforest"];
    assert_eq!(server["command"].as_str(), Some("inforest"));
    assert_eq!(server["args"][0].as_str(), Some("mcp"));
    let merged: Value = serde_json::from_slice(&fs::read(&hooks).unwrap()).unwrap();
    let events = &merged["hooks"];
    assert_eq!(events["Stop"], json!([custom]));
    assert_eq!(events["SessionStart"][0], custom);
    assert_eq!(events["SessionStart"].as_array().unwrap().len(), 2);
    assert_eq!(
        events["PostToolUse"][0]["matcher"],
        "^mcp__inforest__(acquire|release)$"
    );
    for (event, index) in [("SessionStart", 1), ("PostToolUse", 0), ("SessionEnd", 0)] {
        assert_eq!(
            events[event][index]["hooks"][0]["command"],
            "inforest codex-hook"
        );
    }
    let custom_path = text.replace(
        "command = \"inforest\"",
        "command = \"/opt/homebrew/bin/inforest\"",
    );
    fs::write(&config, &custom_path).unwrap();
    assert_eq!(install()["changed"], json!([]));
    assert_eq!(fs::read_to_string(config).unwrap(), custom_path);
}

#[test]
fn invalid_config_and_name_collisions_fail_before_installing_either_adapter() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    fs::create_dir(home.join(".codex")).unwrap();
    let config = home.join(".codex/config.toml");
    let hooks = home.join(".codex/hooks.json");
    for (toml, json) in [
        ("invalid =", "{}"),
        ("[mcp_servers.inforest]\ncommand = 'other'", "{}"),
        ("", "invalid"),
        ("", r#"{"hooks":{"SessionEnd":[42]}}"#),
    ] {
        fs::write(&config, toml).unwrap();
        fs::write(&hooks, json).unwrap();
        let out = setup(home)
            .args(["--opencode", "--codex"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(serde_json::from_slice::<Value>(&out.stderr).unwrap()["error"].is_string());
        assert_eq!(fs::read_to_string(&config).unwrap(), toml);
        assert_eq!(fs::read_to_string(&hooks).unwrap(), json);
        assert!(!home.join(".config").exists());
        assert!(!home.join(".agents").exists());
    }
    let plugin = home.join(".config/opencode/plugins/inforest.js");
    fs::create_dir_all(plugin.parent().unwrap()).unwrap();
    fs::write(&plugin, "custom plugin").unwrap();
    assert!(
        !setup(home)
            .arg("--opencode")
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(fs::read_to_string(plugin).unwrap(), "custom plugin");
    assert!(!home.join(".agents").exists());
}

#[test]
fn respects_managed_config_links_and_preserves_inline_mcp_tables() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let settings = home.join("settings");
    fs::write(
        &settings,
        "mcp_servers = { other = { command = 'example' } }\n",
    )
    .unwrap();
    fs::create_dir(home.join(".codex")).unwrap();
    let config = home.join(".codex/config.toml");
    symlink(&settings, &config).unwrap();
    assert!(
        !setup(home)
            .arg("--codex")
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(config.is_symlink());
    assert!(!home.join(".agents").exists());
    fs::remove_file(&config).unwrap();
    fs::rename(settings, &config).unwrap();
    run(setup(home).arg("--codex"));
    let doc = fs::read_to_string(config)
        .unwrap()
        .parse::<DocumentMut>()
        .unwrap();
    let servers = &doc["mcp_servers"];
    assert_eq!(servers["inforest"]["command"].as_str(), Some("inforest"));
    assert_eq!(servers["other"]["command"].as_str(), Some("example"));
    assert_eq!(run(setup(home).arg("--codex"))["changed"], json!([]));
}
