use super::*;

#[test]
fn run_passes_arguments_and_exit_status_and_keeps_local_edits() {
    let repo = Repo::new();
    let pool = repo.run(&["prewarm", "--count", "1"]);
    let path = Path::new(pool["ready"][0].as_str().unwrap());
    let out = repo
        .cli(&repo.main)
        .env("GIT_DIR", repo.main.join(".git"))
        .env("FOREST_SESSION", "parent")
        .args([
            "run",
            "my/task",
            "--",
            "sh",
            "-ec",
            r#"test "$PWD" = "$(git rev-parse --show-toplevel)"
               test "$(git branch --show-current)" = my/task
               test -n "$FOREST_ASSIGNMENT"
               test "$FOREST_SESSION" != parent
               echo "$1" > tracked
               echo "$2"
               exit 17"#,
            "sh",
            "literal $(false)",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(17), "{out:?}");
    assert_eq!(out.stdout, b"--json\n");
    assert!(out.stderr.is_empty());
    assert_eq!(
        fs::read(path.join("tracked")).unwrap(),
        b"literal $(false)\n"
    );
    assert_eq!(fs::read(repo.main.join("tracked")).unwrap(), b"original");
    assert!(repo.run(&["list"])["worktrees"][1]["session"].is_null());
    let failed = repo
        .cli(&repo.main)
        .args(["run", "my/task", "--", "/missing/command"])
        .output()
        .unwrap();
    assert!(!failed.status.success());
    assert!(repo.run(&["list"])["worktrees"][1]["session"].is_null());
}

#[test]
fn run_protects_live_commands_and_allows_recovery_after_supervisor_loss() {
    let repo = Repo::new();
    let mut launcher = repo
        .cli(&repo.main)
        .args([
            "run",
            "feature/test",
            "--",
            "sh",
            "-c",
            r#"echo "$FOREST_SESSION"; read -r line"#,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut child_output = BufReader::new(launcher.stdout.take().unwrap());
    let mut session = String::new();
    child_output.read_line(&mut session).unwrap();
    let recovered = repo.run(&["recover", "feature/test", "--session", session.trim()]);
    let id = recovered["assignment"].as_str().unwrap();
    let resume = ["run", "feature/test", "--resume", id, "--", "true"];
    repo.reject(&["release", id]);
    repo.reject(COMPETE);
    let mut input = launcher.stdin.take().unwrap();
    launcher.kill().unwrap();
    launcher.wait().unwrap();
    repo.reject(&["release", id]);
    assert!(
        !repo
            .cli(&repo.main)
            .args(resume)
            .output()
            .unwrap()
            .status
            .success()
    );
    writeln!(input, "done").unwrap();
    assert!(child_output.fill_buf().unwrap().is_empty());
    success(repo.cli(&repo.main).args(resume).output().unwrap());
    assert!(repo.run(&["list"])["worktrees"][1]["session"].is_null());
    let other = repo.run(COMPETE);
    assert!(
        !repo
            .cli(&repo.main)
            .args(resume)
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(repo.run(COMPETE)["assignment"], other["assignment"]);
}

#[test]
fn run_forwards_termination_and_releases_only_after_exit() {
    let repo = Repo::new();
    let mut launcher = repo
        .cli(&repo.main)
        .args([
            "run",
            "feature/test",
            "--",
            "sh",
            "-c",
            "echo ready; exec cat",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    BufReader::new(launcher.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    assert_eq!(ready, "ready\n");
    assert_eq!(
        unsafe { libc::kill(launcher.id() as i32, libc::SIGTERM) },
        0
    );
    let _keep_open = launcher.stdin.take();
    assert_eq!(launcher.wait().unwrap().code(), Some(128 + libc::SIGTERM));
    assert!(repo.run(&["list"])["worktrees"][1]["session"].is_null());
}

#[test]
fn recovery_only_finds_the_current_live_writer_even_without_the_original_base() {
    let repo = Repo::new();
    let recover = ["recover", "feature/test", "--session", "agent-a"];
    repo.reject(&recover);
    assert!(git(&repo.main, &["branch", "--list", "feature/test"]).is_empty());
    let claim = repo.run(&[ACQUIRE, &["--base", "main"]].concat());
    let id = claim["assignment"].as_str().unwrap();
    repo.reject(&["recover", "feature/test", "--session", "agent-b"]);
    let path = claim["path"].as_str().unwrap();
    git(&repo.main, &["worktree", "lock", path]);
    repo.reject(&recover);
    git(&repo.main, &["worktree", "unlock", path]);
    let moved = repo.root.join("new location");
    git(
        &repo.main,
        &["worktree", "move", path, moved.to_str().unwrap()],
    );
    assert_eq!(
        repo.run(&recover),
        json!({
            "assignment": id, "path": moved, "session": "agent-a",
            "branch": "feature/test", "base": "main"
        })
    );
    repo.run(&["release", id]);
    repo.reject(&recover);
    let next = repo.run(COMPETE);
    repo.reject(&recover);
    repo.reject(&["release", id]);
    assert_eq!(repo.run(COMPETE)["assignment"], next["assignment"]);
}
