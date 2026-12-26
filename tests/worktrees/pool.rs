use super::*;

#[test]
fn a_refill_allows_claims_and_only_publishes_completed_slots() {
    use std::os::unix::fs::PermissionsExt;

    let repo = Repo::new();
    let first = repo.run(&["prewarm", "--count", "1"]);
    let hook = repo.main.join(".git/hooks/post-checkout");
    let claim = repo.main.with_file_name("claim.json");
    // Claim the existing slot from inside the next checkout. Guard against
    // recursive hooks and bound the wait if the refiller holds the writer lock.
    fs::write(
        &hook,
        r#"#!/bin/sh
if mkdir "$CLAIM.once" 2>/dev/null; then
    "$BIN" -C "$MAIN" --root "$ROOT" --json acquire during --session agent > "$CLAIM" &
    pid=$!
    n=0
    while kill -0 "$pid" 2>/dev/null; do
        if [ "$n" -ge 100 ]; then kill "$pid"; exit 1; fi
        n=$((n+1))
        sleep 0.1
    done
    wait "$pid"
fi
"#,
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let out = repo
        .cli(&repo.main)
        .env("BIN", env!("CARGO_BIN_EXE_inforest"))
        .env("MAIN", &repo.main)
        .env("ROOT", &repo.root)
        .env("CLAIM", &claim)
        .args(["--json", "prewarm", "--count", "2"])
        .output()
        .unwrap();
    fs::remove_file(hook).unwrap();
    let refill: Value = serde_json::from_str(&success(out)).unwrap();
    let acquired: Value = serde_json::from_slice(&fs::read(claim).unwrap()).unwrap();
    assert_eq!(acquired["path"], first["ready"][0]);
    assert_eq!(refill["created"], 1);
    assert_eq!(refill["ready"].as_array().unwrap().len(), 1);
    assert_ne!(refill["ready"][0], acquired["path"]);
    assert_eq!(repo.run(ACQUIRE)["path"], refill["ready"][0]);
}

#[test]
fn concurrent_refillers_share_one_target() {
    let repo = Repo::new();
    let start = || {
        repo.cli(&repo.main)
            .args(["--json", "prewarm", "--count", "3"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let results = [start(), start()].map(|child| {
        serde_json::from_str::<Value>(&success(child.wait_with_output().unwrap())).unwrap()
    });
    assert_eq!(results[0]["ready"], results[1]["ready"]);
    assert_eq!(results[0]["ready"].as_array().unwrap().len(), 3);
    assert_eq!(
        results
            .iter()
            .map(|r| r["created"].as_u64().unwrap())
            .sum::<u64>(),
        3
    );
}

#[test]
fn prewarming_tops_up_detached_slots_and_hands_them_out_once() {
    let repo = Repo::with_directories();
    repo.reject(&["prewarm", "--count", "0"]);
    repo.reject(&["prewarm", "--count", "9"]);
    repo.reject(&["prewarm", "--base", "does-not-exist"]);
    let branches = git(&repo.main, &["branch", "--list"]);
    let pool = repo.run(&["prewarm"]);
    assert_eq!(pool["created"], 2);
    assert_eq!(pool["ready"].as_array().unwrap().len(), 2);
    assert_eq!(git(&repo.main, &["branch", "--list"]), branches);
    let slots = repo.run(&["list"]);
    for tree in &slots["worktrees"].as_array().unwrap()[1..] {
        assert_eq!(tree["pooled"], true);
        assert!(tree["branch"].is_null() && tree["session"].is_null());
        assert_eq!(tree["head"], pool["head"]);
    }
    assert_eq!(repo.run(&["prewarm"])["created"], 0);

    let claim = repo.run(ACQUIRE);
    assert_eq!(claim["prewarmed"], true);
    assert_eq!(claim["created"], false);
    assert_eq!(claim["cloned"]["files"], 0);
    assert!(pool["ready"].as_array().unwrap().contains(&claim["path"]));
    let path = Path::new(claim["path"].as_str().unwrap());
    assert_eq!(git(path, &["branch", "--show-current"]), "feature/test\n");
    assert_eq!(repo.run(ACQUIRE)["assignment"], claim["assignment"]);
    repo.reject(COMPETE);
    fs::write(path.join("tracked"), "keep edits").unwrap();
    repo.run(&["release", claim["assignment"].as_str().unwrap()]);
    let refill = repo.run(&["prewarm"]);
    assert_eq!(refill["created"], 1);
    assert!(!refill["ready"].as_array().unwrap().contains(&claim["path"]));
    assert_eq!(repo.run(COMPETE)["path"], claim["path"]);
    assert_eq!(fs::read(path.join("tracked")).unwrap(), b"keep edits");
    git(&repo.main, &["branch", "existing"]);
    repo.reject(&["acquire", "existing", "--session", "c", "--base", "HEAD"]);
    let existing = repo.run(&["acquire", "existing", "--session", "c"]);
    assert_eq!(existing["prewarmed"], true);
    assert_eq!(existing["head"], pool["head"]);
}

#[test]
fn pool_requires_an_exact_revision_root_and_full_checkout() {
    let repo = Repo::with_directories();
    let pool = repo.run(&["prewarm", "--base", "HEAD~1", "--count", "1"]);
    let slot = &pool["ready"][0];
    let other = repo.run(ACQUIRE);
    assert_ne!(other["path"], *slot);
    let acquire = |branch| ["acquire", branch, "--base", "HEAD~1", "--session", "a"];
    for (branch, flag) in [("sparse", "--sparse"), ("regular", "--no-copy-on-write")] {
        let mut args = acquire(branch).to_vec();
        args.push(flag);
        assert_eq!(repo.run(&args)["created"], true);
    }
    let other = repo.root.with_file_name("other root");
    let out = command(env!("CARGO_BIN_EXE_inforest"))
        .arg("-C")
        .arg(&repo.main)
        .arg("--root")
        .arg(&other)
        .arg("--json")
        .args(acquire("elsewhere"))
        .output()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&success(out)).unwrap()["created"],
        true
    );
    let claim = repo.run(&acquire("from-base"));
    assert_eq!(claim["path"], *slot);
    assert_eq!(claim["head"], pool["head"]);
    assert_eq!(
        repo.run(&acquire("from-base"))["assignment"],
        claim["assignment"]
    );
}

#[test]
fn pool_skips_hidden_dirty_locked_and_replaced_slots_and_external_worktrees() {
    let repo = Repo::new();
    let pool = repo.run(&["prewarm", "--count", "6"]);
    let slots: Vec<_> = pool["ready"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| Path::new(p.as_str().unwrap()))
        .collect();
    fs::write(slots[0].join("ignored"), "local cache").unwrap();
    fs::write(slots[1].join("untracked"), "local notes").unwrap();
    git(slots[2], &["update-index", "--assume-unchanged", "tracked"]);
    fs::write(slots[2].join("tracked"), "hidden").unwrap();
    git(
        &repo.main,
        &["worktree", "lock", slots[3].to_str().unwrap()],
    );
    let backup = repo.root.join("saved");
    fs::rename(slots[4], &backup).unwrap();
    fs::create_dir(slots[4]).unwrap();
    fs::copy(backup.join(".git"), slots[4].join(".git")).unwrap();
    fs::write(slots[5].join("tracked"), "staged").unwrap();
    git(slots[5], &["add", "tracked"]);
    let external = repo.root.join("external");
    git(
        &repo.main,
        &["worktree", "add", "--detach", external.to_str().unwrap()],
    );

    let claim = repo.run(ACQUIRE);
    assert_eq!(claim["created"], true);
    for path in slots.iter().chain([external.as_path()].iter()) {
        assert!(git(path, &["branch", "--show-current"]).is_empty());
    }
    assert_eq!(fs::read(slots[0].join("ignored")).unwrap(), b"local cache");
    assert_eq!(
        fs::read(slots[1].join("untracked")).unwrap(),
        b"local notes"
    );
    assert_eq!(fs::read(slots[2].join("tracked")).unwrap(), b"hidden");
    assert_eq!(git(slots[5], &["show", ":tracked"]), "staged");
    let top_up = repo.run(&["prewarm", "--count", "8"]);
    assert_eq!(
        top_up["unavailable"],
        json!([slots[0], slots[1], slots[2], slots[3], slots[5]])
    );
    assert_eq!(top_up["created"], 3);
    let again = repo.run(&["prewarm", "--count", "8"]);
    assert_eq!(again["created"], 0);
    assert_eq!(again["ready"], top_up["ready"]);
    assert_eq!(again["unavailable"], top_up["unavailable"]);
}
