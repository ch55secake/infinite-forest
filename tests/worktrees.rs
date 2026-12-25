use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use serde_json::{Value, json};
use tempfile::TempDir;

fn command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    cmd
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn git(dir: &Path, args: &[&str]) -> String {
    success(command("git").current_dir(dir).args(args).output().unwrap())
}

struct Repo {
    _temp: TempDir,
    main: PathBuf,
    root: PathBuf,
}

impl Repo {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let main = dir.join("main repo");
        git(&dir, &["init", "-b", "main", "main repo"]);
        fs::write(main.join(".gitignore"), "ignored\n").unwrap();
        fs::write(main.join("tracked"), "original").unwrap();
        git(&main, &["add", "."]);
        git(
            &main,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "commit",
                "-m",
                "initial",
            ],
        );
        Self {
            _temp: temp,
            main,
            root: dir.join("agent checkouts"),
        }
    }

    fn forest(&self, dir: &Path) -> Command {
        let mut cmd = command(env!("CARGO_BIN_EXE_forest"));
        cmd.arg("-C").arg(dir).arg("--root").arg(&self.root);
        cmd
    }

    fn run(&self, args: &[&str]) -> Value {
        let out = self
            .forest(&self.main)
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        serde_json::from_str(&success(out)).unwrap()
    }

    fn reject(&self, args: &[&str]) {
        let out = self
            .forest(&self.main)
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?}");
        assert!(out.stdout.is_empty());
        assert!(serde_json::from_slice::<Value>(&out.stderr).unwrap()["error"].is_string());
    }
}

const ACQUIRE: &[&str] = &["acquire", "feature/test", "--session", "agent-a"];
const COMPETE: &[&str] = &["acquire", "feature/test", "--session", "agent-b"];

#[test]
fn git_sees_the_same_checkout_before_and_after_release() {
    let repo = Repo::new();
    let claim = repo.run(ACQUIRE);
    let path = Path::new(claim["path"].as_str().unwrap());
    assert!(path.is_absolute() && path.starts_with(&repo.root));
    assert_eq!(claim["created"], true);
    assert_eq!(claim["branch"], "feature/test");
    let head = git(&repo.main, &["rev-parse", "HEAD"]);
    assert_eq!(claim["head"], head.trim());
    let registration = format!(
        "worktree {}\0HEAD {}\0branch refs/heads/feature/test\0\0",
        path.display(),
        head.trim()
    );
    let porcelain = || git(&repo.main, &["worktree", "list", "--porcelain", "-z"]);
    let before = porcelain();
    assert!(before.ends_with(&registration), "{before:?}");
    let linked = success(repo.forest(path).args(["--json", "list"]).output().unwrap());
    let inventory = serde_json::from_str::<Value>(&linked).unwrap();
    assert_eq!(inventory, repo.run(&["list"]));
    assert_eq!(inventory["worktrees"][1]["session"], "agent-a");
    let retry = repo.run(ACQUIRE);
    assert_eq!(retry["assignment"], claim["assignment"]);
    assert_eq!(retry["created"], false);
    repo.reject(COMPETE);

    let files = ["tracked", "untracked", "ignored"];
    for file in files {
        fs::write(path.join(file), "keep me").unwrap();
    }
    let release = ["release", claim["assignment"].as_str().unwrap()];
    assert_eq!(repo.run(&release)["path"], claim["path"]);
    assert_eq!(porcelain(), before);
    for file in files {
        assert_eq!(fs::read_to_string(path.join(file)).unwrap(), "keep me");
    }
    let next = repo.run(COMPETE);
    assert_eq!(next["path"], claim["path"]);
    assert_ne!(next["assignment"], claim["assignment"]);
    repo.reject(&release);
    assert_eq!(repo.run(COMPETE)["assignment"], next["assignment"]);
}

#[test]
fn concurrent_clients_from_different_checkouts_have_one_winner() {
    let repo = Repo::new();
    git(&repo.main, &["worktree", "add", "--detach", "../observer"]);
    let spawn = |dir: &Path, args: &[&str]| {
        repo.forest(dir)
            .arg("--json")
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let a = spawn(&repo.main, ACQUIRE);
    let b = spawn(&repo.main.join("../observer"), COMPETE);
    let a = a.wait_with_output().unwrap();
    let b = b.wait_with_output().unwrap();
    assert_ne!(a.status.success(), b.status.success());
    let loser = if a.status.success() { b } else { a };
    assert!(String::from_utf8(loser.stderr).unwrap().contains("busy"));
    assert_eq!(
        repo.run(&["list"])["worktrees"].as_array().unwrap().len(),
        3
    );
}

#[test]
fn external_detached_locked_and_missing_checkouts_are_not_available() {
    let repo = Repo::new();
    git(
        &repo.main,
        &["worktree", "add", "-b", "other", "../external"],
    );
    git(&repo.main, &["worktree", "add", "--detach", "../detached"]);
    repo.reject(&["acquire", "other", "--session", "a"]);
    repo.reject(&["acquire", "main", "--session", "a"]);
    let claim = repo.run(ACQUIRE);
    let path = claim["path"].as_str().unwrap();
    git(&repo.main, &["worktree", "lock", path]);
    repo.reject(ACQUIRE);
    fs::remove_dir_all(path).unwrap();
    let list = repo.run(&["list"]);
    let trees = list["worktrees"].as_array().unwrap();
    assert_eq!(trees.len(), 4);
    assert!(trees.iter().all(|tree| tree["managed"] == false));
    assert!(
        trees
            .iter()
            .any(|tree| tree["branch"].is_null() && tree["head"].is_string())
    );
    let missing = trees.iter().find(|tree| tree["path"] == path).unwrap();
    assert_eq!(missing["locked"], true);
    assert_eq!(missing["missing"], true);
    git(&repo.main, &["worktree", "unlock", path]);
    repo.reject(ACQUIRE);
    assert!(
        repo.run(&["list"])["worktrees"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["path"] == path && t["prunable"] == true)
    );
}

#[test]
fn changed_branch_and_same_path_replacement_invalidate_the_claim() {
    let repo = Repo::new();
    let claim = repo.run(ACQUIRE);
    let release = ["release", claim["assignment"].as_str().unwrap()];
    let path = claim["path"].as_str().unwrap();
    git(Path::new(path), &["switch", "-c", "different"]);
    repo.reject(&release);
    repo.reject(&["acquire", "different", "--session", "agent-a"]);
    git(&repo.main, &["worktree", "remove", path]);
    git(&repo.main, &["worktree", "add", path, "feature/test"]);
    repo.reject(&release);
    repo.reject(ACQUIRE);
    assert_eq!(repo.run(&["list"])["worktrees"][1]["managed"], false);
}

#[test]
fn copied_git_pointer_does_not_transfer_an_assignment() {
    let repo = Repo::new();
    let claim = repo.run(ACQUIRE);
    let path = Path::new(claim["path"].as_str().unwrap());
    let original = repo.root.join("original");
    fs::rename(path, &original).unwrap();
    fs::create_dir(path).unwrap();
    fs::copy(original.join(".git"), path.join(".git")).unwrap();
    repo.reject(ACQUIRE);
    repo.reject(&["release", claim["assignment"].as_str().unwrap()]);
}

#[test]
fn base_is_only_used_for_new_branches_and_matching_retries() {
    let repo = Repo::new();
    git(&repo.main, &["branch", "existing"]);
    repo.reject(&["acquire", "existing", "--session", "a", "--base", "HEAD"]);
    let existing = repo.run(&["acquire", "existing", "--session", "a"]);
    assert_eq!(existing["branch"], "existing");
    let args = [
        "acquire",
        "feature/test",
        "--session",
        "agent-a",
        "--base",
        "existing",
    ];
    let claim = repo.run(&args);
    assert_eq!(claim["head"], existing["head"]);
    assert_eq!(claim["assignment"], repo.run(&args)["assignment"]);
    repo.reject(ACQUIRE);
}

#[test]
fn mcp_and_cli_share_assignments_across_disconnects() {
    let repo = Repo::new();
    let mut server = repo
        .forest(&repo.main)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    let mut output = BufReader::new(server.stdout.take().unwrap());
    let mut rpc = |id: Option<u32>, method: &str, params: Value| {
        let mut request = json!({"jsonrpc":"2.0","method":method,"params":params});
        if let Some(id) = id {
            request["id"] = json!(id);
        }
        writeln!(input, "{request}").unwrap();
        let Some(id) = id else { return Value::Null };
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["id"], id);
        assert!(response["error"].is_null(), "{response}");
        response["result"].clone()
    };
    let init = rpc(
        Some(1),
        "initialize",
        json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}),
    );
    assert!(init["capabilities"]["tools"].is_object());
    rpc(None, "notifications/initialized", json!({}));
    let tools = rpc(Some(2), "tools/list", json!({}));
    for name in ["inspect", "acquire", "release"] {
        assert!(
            tools["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == name)
        );
    }
    let mut call = |id, name: &str, arguments| {
        rpc(
            Some(id),
            "tools/call",
            json!({"name":name,"arguments":arguments}),
        )
    };
    let args = json!({"branch":"feature/test","session":"agent-a"});
    let claim = call(3, "acquire", args.clone());
    assert_eq!(
        claim["structuredContent"]["assignment"],
        repo.run(ACQUIRE)["assignment"]
    );
    assert_eq!(
        call(4, "inspect", json!({}))["structuredContent"],
        repo.run(&["list"])
    );
    let conflict = call(
        5,
        "acquire",
        json!({"branch":"feature/test","session":"agent-b"}),
    );
    assert_eq!(conflict["isError"], true);
    assert!(
        conflict["structuredContent"]["error"]
            .as_str()
            .unwrap()
            .contains("busy")
    );
    let released = call(
        6,
        "release",
        json!({"assignment":claim["structuredContent"]["assignment"]}),
    );
    assert_eq!(released["structuredContent"]["branch"], "feature/test");
    let next = call(7, "acquire", args);
    drop(input);
    assert!(server.wait().unwrap().success());
    assert_eq!(
        repo.run(ACQUIRE)["assignment"],
        next["structuredContent"]["assignment"]
    );
}
