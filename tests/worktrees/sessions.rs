use super::*;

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
