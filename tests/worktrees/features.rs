use super::*;

#[test]
fn review_reads_commits_without_registering_or_materializing_a_checkout() {
    let repo = Repo::new();
    fs::write(repo.main.join("tracked"), "second\n").unwrap();
    repo.commit();
    fs::write(repo.main.join("tracked"), "uncommitted").unwrap();
    let before = git(&repo.main, &["worktree", "list", "--porcelain"]);
    assert_eq!(
        repo.run(&["review", "HEAD~1", "--file", "tracked"])["content"],
        "original"
    );
    assert_eq!(
        repo.run(&["review", "--file", "tracked"])["content"],
        "second\n"
    );
    assert!(
        repo.run(&["review", "--base", "HEAD~1"])["content"]
            .as_str()
            .unwrap()
            .contains("+second")
    );
    assert!(
        repo.run(&["review"])["content"]
            .as_str()
            .unwrap()
            .contains("tracked\n")
    );
    repo.reject(&["review", "--file", "../tracked"]);
    assert!(!repo.root.exists());
    assert_eq!(
        git(&repo.main, &["worktree", "list", "--porcelain"]),
        before
    );
}
