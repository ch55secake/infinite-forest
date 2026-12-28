use std::{fs, path::Path, process::Command};

use serde_json::{Value, json};

fn cli(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_inforest"));
    command
        .current_dir(home)
        .env("HOME", home)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("--json");
    command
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
fn registry_is_machine_local_and_preserves_other_aliases() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let host = |args: &[&str]| run(cli(home).arg("host").args(args))["hosts"].clone();
    let default = host(&["list"]);
    assert_eq!(default, json!({"local":{"projects":[]}}));
    assert!(!home.join(".forest").exists());
    host(&["add", "local", "--projects", "/developer/repos"]);
    host(&[
        "add",
        "aegis",
        "--projects",
        "/remote/one",
        "--projects",
        "/remote/o'brien forks",
    ]);
    host(&["add", "other"]);
    let before = host(&["list"]);
    assert_eq!(
        before["aegis"]["projects"],
        json!(["/remote/o'brien forks", "/remote/one"])
    );
    for args in [
        &["add", "user@host"][..],
        &["add", "--", "-V"],
        &["add", "host", "--projects", "relative"],
    ] {
        assert!(
            !cli(home)
                .arg("host")
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    assert_eq!(host(&["list"]), before);
    host(&["remove", "aegis"]);
    host(&["remove", "local"]);
    assert_eq!(host(&["remove", "other"]), default);
    let path = home.join(".forest/hosts.json");
    fs::write(&path, "broken").unwrap();
    assert!(
        !cli(home)
            .args(["host", "add", "alias"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(fs::read(path).unwrap(), b"broken");
}
