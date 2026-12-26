use super::*;

#[test]
fn closest_checkout_shares_data_but_reports_independent_private_writes() {
    let repo = Repo::with_directories();
    let donor = repo.root.join("donor");
    git(
        &repo.main,
        &["worktree", "add", "--detach", donor.to_str().unwrap()],
    );
    fs::write(repo.main.join("apps/other/large"), "different").unwrap();
    repo.commit();
    let claim = repo.run(&["acquire", "task", "--session", "a", "--base", "HEAD~1"]);
    let path = Path::new(claim["path"].as_str().unwrap());
    let private = || repo.run(&["storage", "task"])["total"]["private_bytes"].as_u64();
    assert_eq!(
        fs::read(path.join("apps/other/large")).unwrap(),
        vec![7; 1024 * 1024]
    );
    if repo.can_clone() {
        assert_eq!(claim["cloned"]["source"], donor.to_str().unwrap());
        if let Some(before) = private() {
            assert_eq!(before, 0);
            fs::write(path.join("apps/other/large"), vec![1; 1024 * 1024]).unwrap();
            if let Some(after) = private() {
                assert!(after > before);
            }
        }
    }
    assert_eq!(
        fs::read(donor.join("apps/other/large")).unwrap(),
        vec![7; 1024 * 1024]
    );
}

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
