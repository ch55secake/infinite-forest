use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use serde_json::{Value, json};
use tempfile::TempDir;

#[path = "worktrees/codex.rs"]
mod codex;
#[path = "worktrees/features.rs"]
mod features;
#[path = "worktrees/fleet.rs"]
mod fleet;
#[path = "worktrees/pool.rs"]
mod pool;
#[path = "worktrees/reclaim.rs"]
mod reclaim;
#[path = "worktrees/sessions.rs"]
mod sessions;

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
        let repo = Self {
            _temp: temp,
            main,
            root: dir.join("agent checkouts"),
        };
        repo.commit();
        repo
    }

    fn commit(&self) {
        git(&self.main, &["add", "."]);
        git(
            &self.main,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "commit",
                "-m",
                "fixture",
            ],
        );
    }

    fn with_directories() -> Self {
        let repo = Self::new();
        for dir in ["apps/my service", "apps/other", "docs"] {
            fs::create_dir_all(repo.main.join(dir)).unwrap();
            fs::write(repo.main.join(dir).join("file"), "original").unwrap();
        }
        fs::write(repo.main.join("apps/manifest"), "manifest").unwrap();
        fs::write(repo.main.join("apps/other/large"), vec![7; 1024 * 1024]).unwrap();
        repo.commit();
        repo
    }

    fn cli(&self, dir: &Path) -> Command {
        let mut cmd = command(env!("CARGO_BIN_EXE_inforest"));
        cmd.env("HOME", self.main.parent().unwrap())
            .arg("-C")
            .arg(dir)
            .arg("--root")
            .arg(&self.root);
        cmd
    }

    fn run(&self, args: &[&str]) -> Value {
        let out = self
            .cli(&self.main)
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        serde_json::from_str(&success(out)).unwrap()
    }

    fn reject(&self, args: &[&str]) {
        let out = self
            .cli(&self.main)
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?}");
        assert!(out.stdout.is_empty());
        assert!(serde_json::from_slice::<Value>(&out.stderr).unwrap()["error"].is_string());
    }

    fn can_clone(&self) -> bool {
        // Exercise the positive path on capable volumes and the Git fallback
        // on, for example, ext4. Probe independently of the reported result.
        let source = fs::File::open(self.main.join(".gitignore")).unwrap();
        let dir = tempfile::tempdir_in(&self.root).unwrap();
        let probe = dir.path().join("probe");
        #[cfg(target_os = "macos")]
        let supported = rustix::fs::fclonefileat(
            source,
            rustix::fs::CWD,
            probe,
            rustix::fs::CloneFlags::empty(),
        )
        .is_ok();
        #[cfg(target_os = "linux")]
        let supported = rustix::fs::ioctl_ficlone(fs::File::create(probe).unwrap(), source).is_ok();
        supported
    }

    fn assert_cloned(&self, claim: &Value, expected: &[&str]) {
        let files = if self.can_clone() { expected } else { &[] };
        let bytes: u64 = files
            .iter()
            .map(|p| self.main.join(p).metadata().unwrap().len())
            .sum();
        assert_eq!(claim["cloned"]["files"], files.len());
        assert_eq!(claim["cloned"]["logical_bytes"], bytes);
        if !files.is_empty() {
            assert_eq!(claim["cloned"]["source"], self.main.to_str().unwrap());
        }
    }
}

const ACQUIRE: &[&str] = &["acquire", "feature/test", "--session", "agent-a"];
const COMPETE: &[&str] = &["acquire", "feature/test", "--session", "agent-b"];

#[test]
fn copy_on_write_isolates_edits_and_never_seeds_local_changes() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let repo = Repo::new();
    let name = "data\twith\nspaces";
    let original = vec![42; 1024 * 1024];
    fs::write(repo.main.join(name), &original).unwrap();
    fs::write(repo.main.join("run"), "#!/bin/sh\n").unwrap();
    fs::set_permissions(repo.main.join("run"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(repo.main.join("staged"), "committed").unwrap();
    repo.commit();
    // Even a clean-looking index is not proof of the working bytes.
    git(
        &repo.main,
        &["update-index", "--assume-unchanged", "tracked"],
    );
    fs::write(repo.main.join("tracked"), "modified").unwrap();
    fs::write(repo.main.join("staged"), "uncommitted").unwrap();
    git(&repo.main, &["add", "staged"]);
    for file in ["untracked", "ignored"] {
        fs::write(repo.main.join(file), "local only").unwrap();
    }
    let claim = repo.run(ACQUIRE);
    let path = Path::new(claim["path"].as_str().unwrap());
    repo.assert_cloned(&claim, &[".gitignore", name, "run"]);
    assert!(git(path, &["status", "--porcelain", "--ignored"]).is_empty());
    assert_eq!(fs::read(path.join("tracked")).unwrap(), b"original");
    assert_eq!(fs::read(path.join("staged")).unwrap(), b"committed");
    assert_ne!(path.join("run").metadata().unwrap().mode() & 0o100, 0);
    let source = repo.main.join(name);
    let linked = path.join(name);
    assert_ne!(
        source.metadata().unwrap().ino(),
        linked.metadata().unwrap().ino()
    );
    assert_eq!(fs::read(&linked).unwrap(), original);
    fs::write(&linked, "task edit").unwrap();
    assert_eq!(fs::read(&source).unwrap(), original);
    fs::write(&source, "main edit").unwrap();
    let retry = repo.run(ACQUIRE);
    assert_eq!(retry["cloned"], json!({"files":0,"logical_bytes":0}));
    assert_eq!(fs::read(&linked).unwrap(), b"task edit");
    assert_eq!(fs::read(repo.main.join("tracked")).unwrap(), b"modified");
    assert_eq!(fs::read(repo.main.join("staged")).unwrap(), b"uncommitted");
}

#[test]
fn large_checkouts_verify_snapshots_across_shared_parent_directories() {
    let repo = Repo::new();
    fs::create_dir_all(repo.main.join("src/common")).unwrap();
    let mut files = vec![String::from(".gitignore"), String::from("tracked")];
    for i in 0..540 {
        let name = format!("src/common/file {i:03}");
        fs::write(repo.main.join(&name), format!("version {i}")).unwrap();
        files.push(name);
    }
    repo.commit();
    let changed = "src/common/file 432";
    git(&repo.main, &["update-index", "--assume-unchanged", changed]);
    fs::write(repo.main.join(changed), "local edits").unwrap();

    let claim = repo.run(ACQUIRE);
    let path = Path::new(claim["path"].as_str().unwrap());
    let expected: Vec<_> = files
        .iter()
        .map(String::as_str)
        .filter(|&name| name != changed)
        .collect();
    repo.assert_cloned(&claim, &expected);
    assert_eq!(fs::read(path.join(changed)).unwrap(), b"version 432");
    assert!(git(path, &["status", "--porcelain"]).is_empty());
}

#[test]
fn copy_on_write_respects_the_requested_tree_filters_links_and_hooks() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let repo = Repo::new();
    fs::write(
        repo.main.join(".gitattributes"),
        "filtered filter=example\nline text eol=crlf\n",
    )
    .unwrap();
    fs::write(repo.main.join("filtered"), "raw\n").unwrap();
    fs::write(repo.main.join("line"), "one\n").unwrap();
    symlink("tracked", repo.main.join("link")).unwrap();
    fs::create_dir(repo.main.join("dir")).unwrap();
    fs::write(repo.main.join("dir/file"), "same bytes").unwrap();
    repo.commit();
    fs::write(repo.main.join("tracked"), "later").unwrap();
    repo.commit();
    let outside = repo.main.with_file_name("outside");
    fs::rename(repo.main.join("dir"), &outside).unwrap();
    symlink(&outside, repo.main.join("dir")).unwrap();
    git(
        &repo.main,
        &["config", "filter.example.smudge", "sed s/raw/converted/"],
    );
    git(
        &repo.main,
        &["config", "filter.example.clean", "sed s/converted/raw/"],
    );
    let hook = repo.main.join(".git/hooks/post-checkout");
    fs::write(&hook, "#!/bin/sh\ncat tracked >> ignored\n").unwrap();
    fs::set_permissions(hook, fs::Permissions::from_mode(0o755)).unwrap();

    for branch in ["automatic", "ordinary"] {
        let mut args = vec!["acquire", branch, "--session", "a", "--base", "HEAD~1"];
        if branch == "ordinary" {
            args.push("--no-copy-on-write");
        }
        let claim = repo.run(&args);
        let path = Path::new(claim["path"].as_str().unwrap());
        if branch == "ordinary" {
            assert_eq!(claim["cloned"]["files"], 0);
        } else {
            repo.assert_cloned(&claim, &[".gitignore", ".gitattributes"]);
        }
        assert!(git(path, &["status", "--porcelain"]).is_empty());
        assert_eq!(fs::read(path.join("ignored")).unwrap(), b"original");
        assert_eq!(fs::read(path.join("filtered")).unwrap(), b"converted\n");
        assert_eq!(fs::read(path.join("line")).unwrap(), b"one\r\n");
        assert_eq!(
            fs::read_link(path.join("link")).unwrap(),
            Path::new("tracked")
        );
        assert!(path.join("dir").symlink_metadata().unwrap().is_dir());
        assert_eq!(fs::read(path.join("dir/file")).unwrap(), b"same bytes");
    }
}

#[test]
fn git_sees_the_same_checkout_before_and_after_release() {
    let repo = Repo::new();
    let claim = repo.run(ACQUIRE);
    let path = Path::new(claim["path"].as_str().unwrap());
    assert!(path.is_absolute() && path.starts_with(&repo.root));
    assert_eq!(claim["created"], true);
    assert_eq!(claim["branch"], "feature/test");
    assert_eq!(claim["checkout"]["mode"], "full");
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
    let linked = success(repo.cli(path).args(["--json", "list"]).output().unwrap());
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
fn sparse_checkout_never_materializes_unrequested_files() {
    let repo = Repo::with_directories();
    fs::write(
        repo.main.join(".gitattributes"),
        "apps/other/large filter=fail\n",
    )
    .unwrap();
    repo.commit();
    git(&repo.main, &["config", "filter.fail.smudge", "false"]);
    git(&repo.main, &["config", "filter.fail.required", "true"]);
    let args = [
        "acquire",
        "small",
        "--session",
        "a",
        "--sparse",
        "apps/my service/",
        "--sparse",
        "docs",
    ];
    let claim = repo.run(&args);
    let path = Path::new(claim["path"].as_str().unwrap());
    repo.assert_cloned(
        &claim,
        &[
            ".gitignore",
            ".gitattributes",
            "tracked",
            "apps/manifest",
            "apps/my service/file",
            "docs/file",
        ],
    );
    assert!(path.join("apps/my service/file").is_file());
    assert!(path.join("apps/manifest").is_file());
    assert!(path.join("docs/file").is_file());
    assert!(!path.join("apps/other").exists());
    assert!(git(path, &["status", "--porcelain"]).is_empty());
    assert!(git(path, &["ls-files", "-t", "--sparse"]).contains("S apps/other/"));
    assert!(
        git(&repo.main, &["worktree", "list", "--porcelain", "-z"]).contains(&format!(
            "worktree {}\0HEAD {}\0branch refs/heads/small\0",
            path.display(),
            claim["head"].as_str().unwrap()
        ))
    );
    assert!(repo.main.join("apps/other/large").is_file());
    assert_eq!(
        claim["checkout"],
        json!({"mode":"sparse","directories":["apps/my service","docs"]})
    );
    assert_eq!(repo.run(&args)["assignment"], claim["assignment"]);
    assert_eq!(
        repo.run(&["list"])["worktrees"][1]["checkout"],
        claim["checkout"]
    );
    repo.run(&["release", claim["assignment"].as_str().unwrap()]);
    let next = repo.run(&["acquire", "small", "--session", "b"]);
    assert_eq!(next["checkout"], claim["checkout"]);
    assert_eq!(next["path"], claim["path"]);
}

#[test]
fn root_only_can_grow_in_place_without_discarding_work() {
    let repo = Repo::with_directories();
    let claim = repo.run(&["acquire", "small", "--session", "a", "--sparse"]);
    let path = Path::new(claim["path"].as_str().unwrap());
    let id = claim["assignment"].as_str().unwrap();
    assert_eq!(claim["checkout"], json!({"mode":"sparse","directories":[]}));
    assert!(path.join("tracked").is_file());
    assert!(!path.join("apps").exists());
    assert!(!path.join("docs").exists());
    for file in ["tracked", "ignored", "untracked"] {
        fs::write(path.join(file), "keep").unwrap();
    }
    repo.reject(&["expand", id]);
    repo.reject(&["expand", id, "tracked"]);
    repo.reject(&["expand", id, "../docs"]);
    repo.reject(&["acquire", "small", "--session", "a", "--sparse", "docs"]);
    git(&repo.main, &["worktree", "lock", path.to_str().unwrap()]);
    repo.reject(&["expand", id, "docs"]);
    git(&repo.main, &["worktree", "unlock", path.to_str().unwrap()]);
    let expanded = repo.run(&["expand", id, "docs"]);
    assert_eq!(expanded["checkout"]["directories"], json!(["docs"]));
    assert_eq!(repo.run(&["expand", id, "docs"]), expanded);
    assert!(path.join("docs/file").is_file());
    assert!(!path.join("apps").exists());
    git(path, &["sparse-checkout", "add", "apps/my service"]);
    let live = &repo.run(&["list"])["worktrees"][1]["checkout"];
    assert_eq!(live["directories"], json!(["apps/my service", "docs"]));
    assert_eq!(
        repo.run(&["expand", id, "--all"])["checkout"]["mode"],
        "full"
    );
    assert!(path.join("apps/other/large").is_file());
    for file in ["tracked", "ignored", "untracked"] {
        assert_eq!(fs::read_to_string(path.join(file)).unwrap(), "keep");
    }
}

#[test]
fn invalid_sparse_paths_leave_no_branch_or_registration() {
    let repo = Repo::new();
    for dir in ["", ".", "..", "missing", "tracked", "/tmp", "*", ".git"] {
        repo.reject(&["acquire", "bad", "--session", "a", "--sparse", dir]);
    }
    assert!(git(&repo.main, &["branch", "--list", "bad"]).is_empty());
    assert_eq!(
        repo.run(&["list"])["worktrees"].as_array().unwrap().len(),
        1
    );
}

#[test]
fn expanding_rejects_stale_assignments_and_protects_ignored_files_outside_the_cone() {
    let repo = Repo::with_directories();
    let claim = repo.run(&["acquire", "small", "--session", "a", "--sparse"]);
    let path = Path::new(claim["path"].as_str().unwrap());
    let old = claim["assignment"].as_str().unwrap();
    repo.run(&["release", old]);
    let next = repo.run(&["acquire", "small", "--session", "b"]);
    repo.reject(&["expand", old, "docs"]);
    assert!(!path.join("docs").exists());
    fs::create_dir(path.join("docs")).unwrap();
    fs::write(path.join("docs/ignored"), "precious").unwrap();
    let id = next["assignment"].as_str().unwrap();
    repo.reject(&["expand", id, "apps/my service"]);
    assert_eq!(
        fs::read_to_string(path.join("docs/ignored")).unwrap(),
        "precious"
    );
    assert!(!path.join("apps").exists());
    git(path, &["switch", "-c", "different"]);
    repo.reject(&["expand", id, "--all"]);
}

#[test]
fn storage_measures_materialized_files_and_deduplicates_links_across_checkouts() {
    let repo = Repo::with_directories();
    let claim = repo.run(&["acquire", "small", "--session", "a", "--sparse"]);
    let path = Path::new(claim["path"].as_str().unwrap());
    let small = repo.run(&["storage", "small"]);
    let full = repo.run(&["storage", "main"]);
    assert_eq!(small["total"]["files"], 2);
    assert!(
        full["total"]["logical_bytes"].as_u64().unwrap()
            > small["total"]["logical_bytes"].as_u64().unwrap() + 1024 * 1024
    );
    let initial = repo.run(&["storage"]);
    fs::write(path.join("untracked"), b"local").unwrap();
    fs::hard_link(path.join("untracked"), path.join("alias")).unwrap();
    fs::hard_link(path.join("untracked"), repo.main.join("alias")).unwrap();
    fs::write(path.join("ignored"), b"notes").unwrap();
    std::os::unix::fs::symlink(&repo.main, path.join("link")).unwrap();
    let before = git(path, &["status", "--porcelain", "--ignored"]);
    let report = repo.run(&["storage"]);
    let usage = &report["worktrees"][1]["usage"];
    assert_eq!(usage["untracked"]["files"], 2);
    assert_eq!(usage["ignored"]["logical_bytes"], 5);
    assert_eq!(usage["cargo_activity"], "unknown");
    assert_eq!(
        report["total"]["files"],
        initial["total"]["files"].as_u64().unwrap() + 3
    );
    let device = report["worktrees"][0]["device"].to_string();
    assert_eq!(
        report["volumes"][device]["allocated_bytes"],
        report["total"]["allocated_bytes"]
    );
    assert_eq!(git(path, &["status", "--porcelain", "--ignored"]), before);
    repo.reject(&["storage", "absent"]);
}

#[test]
fn storage_recognizes_cargo_outputs_and_a_live_lock_without_trusting_target_names() {
    use std::os::unix::fs::MetadataExt;

    let repo = Repo::new();
    fs::write(repo.main.join(".gitignore"), "target/\n").unwrap();
    let profile = repo.main.join("target/debug");
    for dir in ["deps", ".fingerprint", "incremental"] {
        fs::create_dir_all(profile.join(dir)).unwrap();
    }
    fs::write(profile.join("incremental/cache"), b"123").unwrap();
    fs::write(profile.join("libsample.rlib"), b"library").unwrap();
    fs::hard_link(profile.join("libsample.rlib"), profile.join("deps/library")).unwrap();
    fs::write(profile.join("notes"), b"manual").unwrap();
    let scan = || repo.run(&["storage", "main"])["worktrees"][0]["usage"].clone();
    let unclassified = scan();
    assert_eq!(unclassified["cargo_cache"]["files"], 0);
    assert_eq!(unclassified["cargo_artifacts"]["files"], 0);
    assert_eq!(unclassified["ignored"]["logical_bytes"], 16);
    let lock = fs::File::create(profile.join(".cargo-lock")).unwrap();
    lock.lock().unwrap();
    let busy = scan();
    assert_eq!(busy["cargo_activity"], "locked");
    assert_eq!(busy["cargo_cache"]["logical_bytes"], 3);
    assert_eq!(busy["cargo_artifacts"]["logical_bytes"], 7);
    assert_eq!(busy["ignored"]["logical_bytes"], 6);
    assert_eq!(
        busy["cargo_artifacts"]["allocated_bytes"],
        fs::metadata(profile.join("libsample.rlib"))
            .unwrap()
            .blocks()
            * 512
    );
    drop(lock);
    assert_eq!(scan()["cargo_activity"], "no_lock_observed");
}

#[test]
fn unavailable_checkouts_have_no_usage_estimate() {
    let repo = Repo::new();
    let claim = repo.run(ACQUIRE);
    let path = Path::new(claim["path"].as_str().unwrap());
    fs::rename(path, repo.root.join("moved")).unwrap();
    let report = repo.run(&["storage"]);
    assert!(report["worktrees"][0]["usage"].is_object());
    assert!(report["worktrees"][1]["usage"].is_null());
    assert!(report["worktrees"][1]["error"].is_string());
    assert!(!path.exists());
}

#[test]
fn concurrent_clients_from_different_checkouts_have_one_winner() {
    let repo = Repo::new();
    git(&repo.main, &["worktree", "add", "--detach", "../observer"]);
    let pool = repo.run(&["prewarm", "--count", "1"]);
    let spawn = |dir: &Path, args: &[&str]| {
        repo.cli(dir)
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
    let winner = if a.status.success() { &a } else { &b };
    let claim: Value = serde_json::from_slice(&winner.stdout).unwrap();
    assert_eq!(claim["path"], pool["ready"][0]);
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
fn assignment_lookup_follows_git_moves_and_rejects_obsolete_records() {
    let repo = Repo::new();
    let other = repo.run(&["acquire", "another", "--session", "other"]);
    let claim = repo.run(ACQUIRE);
    let moved = repo.root.join("renamed checkout");
    git(
        &repo.main,
        &[
            "worktree",
            "move",
            claim["path"].as_str().unwrap(),
            moved.to_str().unwrap(),
        ],
    );
    let release = ["release", claim["assignment"].as_str().unwrap()];
    assert_eq!(repo.run(&release)["path"], moved.to_str().unwrap());

    let next = repo.run(COMPETE);
    git(&moved, &["switch", "-c", "changed"]);
    repo.reject(&["release", next["assignment"].as_str().unwrap()]);
    git(&moved, &["switch", "feature/test"]);
    repo.reject(&release);
    assert_eq!(repo.run(COMPETE)["assignment"], next["assignment"]);
    assert_eq!(
        repo.run(&["acquire", "another", "--session", "other"])["assignment"],
        other["assignment"]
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

fn mcp(repo: &Repo) -> (std::process::Child, impl FnMut(u32, &str, Value) -> Value) {
    let mut server = repo
        .cli(&repo.main)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    let mut output = BufReader::new(server.stdout.take().unwrap());
    let mut rpc = move |id: Option<u32>, method: &str, params: Value| {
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
    for name in [
        "inspect",
        "fleet",
        "prewarm",
        "acquire",
        "expand",
        "release",
        "storage",
        "review",
        "cache",
        "optimize",
        "reclaim",
        "move_worktree",
    ] {
        assert!(
            tools["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == name)
        );
    }
    let call = move |id, name: &str, arguments| {
        rpc(
            Some(id),
            "tools/call",
            json!({"name":name,"arguments":arguments}),
        )
    };
    (server, call)
}

#[test]
fn mcp_and_cli_share_assignments_across_disconnects() {
    let repo = Repo::with_directories();
    let (mut server, mut call) = mcp(&repo);
    let args = json!({"branch":"feature/test","session":"agent-a","sparse":[]});
    let claim = call(3, "acquire", args.clone());
    let recovered = call(
        17,
        "recover",
        json!({"branch":"feature/test","session":"agent-a"}),
    );
    assert_eq!(
        recovered["structuredContent"]["assignment"],
        claim["structuredContent"]["assignment"]
    );
    repo.assert_cloned(&claim["structuredContent"], &[".gitignore", "tracked"]);
    assert_eq!(
        claim["structuredContent"]["checkout"]["directories"],
        json!([])
    );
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
    assert_eq!(repo.run(&["stats"])["mcp"]["assignments"], 2);
    let expanded = call(
        8,
        "expand",
        json!({"assignment":next["structuredContent"]["assignment"],"directories":["docs"]}),
    );
    assert_eq!(
        expanded["structuredContent"]["checkout"]["directories"],
        json!(["docs"])
    );
    let storage = call(9, "storage", json!({"branch":"feature/test"}));
    assert_eq!(
        storage["structuredContent"]["worktrees"],
        repo.run(&["storage", "feature/test"])["worktrees"]
    );
    let args = json!({"branch":"feature/test","incremental":true});
    let first = call(13, "storage", args.clone());
    let again = call(14, "storage", args);
    assert_eq!(
        first["structuredContent"]["worktrees"][0]["usage"]["reused_files"],
        0
    );
    assert_eq!(
        again["structuredContent"]["worktrees"][0]["usage"]["reused_files"],
        storage["structuredContent"]["total"]["files"]
    );
    assert_eq!(
        call(10, "review", json!({"file":"tracked"}))["structuredContent"]["content"],
        "original"
    );
    assert!(call(11, "cache", json!({}))["structuredContent"]["UV_CACHE_DIR"].is_string());
    assert_eq!(
        call(12, "optimize", json!({"preview":true}))["structuredContent"]["candidates"],
        json!([])
    );
    let pool = call(15, "prewarm", json!({"count":1}));
    assert_eq!(pool["structuredContent"]["created"], 1);
    let claimed = call(16, "acquire", json!({"branch":"pooled","session":"b"}));
    assert_eq!(claimed["structuredContent"]["prewarmed"], true);
    assert_eq!(
        claimed["structuredContent"]["path"],
        pool["structuredContent"]["ready"][0]
    );
    drop(call);
    assert!(server.wait().unwrap().success());
    assert_eq!(
        repo.run(ACQUIRE)["assignment"],
        next["structuredContent"]["assignment"]
    );
}
