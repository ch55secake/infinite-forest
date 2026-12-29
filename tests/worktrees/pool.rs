use super::*;

#[test]
fn automatic_refills_are_local_nonblocking_and_follow_the_resolved_base() {
    use std::time::{Duration, Instant};
    let repo = Repo::with_directories();
    let home = repo.main.parent().unwrap();
    let auto = |action: &str| {
        let result = command(env!("CARGO_BIN_EXE_inforest"))
            .env("HOME", home)
            .current_dir(home)
            .args(["--json", "prewarm", "--auto", action])
            .output()
            .unwrap();
        serde_json::from_str::<Value>(&success(result)).unwrap()["enabled"].clone()
    };
    assert_eq!(auto("status"), false);
    assert!(!home.join(".forest").exists());
    let conflict = repo
        .cli(&repo.main)
        .args(["prewarm", "--auto", "on", "--preview"])
        .output()
        .unwrap();
    assert_eq!(conflict.status.code(), Some(2));
    assert_eq!(auto("status"), false);
    assert_eq!(auto("on"), true);
    fs::write(
        repo.main.join(".git/infinite-forest-hosts.json"),
        r#"{"min_free_gib":0}"#,
    )
    .unwrap();
    let lock = fs::File::options()
        .create(true)
        .append(true)
        .open(repo.main.join(".git/infinite-forest-prewarm.lock"))
        .unwrap();
    lock.lock().unwrap();
    // An acquisition must return its receipt even while another refiller
    // holds the lock. A worker must not inherit the JSON output pipe.
    let mut child = repo
        .cli(&repo.main)
        .args([
            "--json",
            "acquire",
            "first",
            "--base",
            "HEAD~1",
            "--session",
            "a",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    let mut output = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut output, &mut text).unwrap();
        let _ = send.send(text);
    });
    let result = receive.recv_timeout(Duration::from_secs(15));
    // An unrelated base must not lose its refill to the first waiter.
    if result.is_ok() {
        repo.run(ACQUIRE);
    }
    drop(lock);
    reader.join().unwrap();
    assert!(child.wait().unwrap().success());
    let first: Value = serde_json::from_str(&result.unwrap()).unwrap();
    let wait_for_slots = |base: &str, count: usize| {
        let start = Instant::now();
        loop {
            let result = repo.run(&["prewarm", "--adaptive", "--base", base, "--preview"]);
            if result["ready"].as_array().unwrap().len() == count {
                return result;
            }
            assert!(start.elapsed() < Duration::from_secs(15), "{result}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let ready = wait_for_slots("HEAD~1", 1);
    assert_eq!(ready["head"], first["head"]);
    assert_ne!(wait_for_slots("HEAD", 1)["head"], first["head"]);
    let (mut server, mut call) = mcp(&repo);
    let hit = call(
        3,
        "acquire",
        json!({"branch":"hit","session":"b","base":"HEAD~1"}),
    );
    assert_eq!(hit["structuredContent"]["path"], ready["ready"][0]);
    let next = wait_for_slots("HEAD~1", 2);
    assert_eq!(next["adaptive"]["hits"], 1);
    assert_eq!(auto("off"), false);
    let last = call(
        4,
        "acquire",
        json!({"branch":"last","session":"c","base":"HEAD~1"}),
    );
    assert_eq!(last["structuredContent"]["prewarmed"], true);
    drop(call);
    assert!(server.wait().unwrap().success());
    assert_eq!(wait_for_slots("HEAD~1", 1)["planned"], 1);
    fs::write(home.join(".forest/prewarm.json"), "broken").unwrap();
    let again = ["acquire", "another", "--session", "d"];
    let kept = repo.run(&again);
    assert_eq!(kept["assignment"], repo.run(&again)["assignment"]);
    repo.reject(&["prewarm", "--auto", "on"]);
}

#[test]
fn adaptive_refills_skip_gitlinks_before_allocating_a_slot() {
    let repo = Repo::new();
    let oid = git(&repo.main, &["rev-parse", "HEAD"]);
    let entry = format!("160000,{},vendor/library", oid.trim());
    git(
        &repo.main,
        &["update-index", "--add", "--cacheinfo", &entry],
    );
    git(
        &repo.main,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.org",
            "commit",
            "-m",
            "gitlink",
        ],
    );
    repo.run(ACQUIRE);
    let before = git(&repo.main, &["worktree", "list", "--porcelain"]);
    let plan = repo.run(&["prewarm", "--adaptive", "--preview"]);
    assert_eq!(plan["planned"], 0);
    assert!(plan["paused"].as_str().unwrap().contains("submodules"));
    let report = repo.run(&["prewarm", "--adaptive"]);
    assert_eq!(report["paused"], plan["paused"]);
    assert_eq!(
        git(&repo.main, &["worktree", "list", "--porcelain"]),
        before
    );
}

#[test]
fn a_failed_adaptive_checkout_stops_further_allocations_until_inspected() {
    use std::os::unix::fs::PermissionsExt;

    let repo = Repo::new();
    repo.run(ACQUIRE);
    let hook = repo.main.join(".git/hooks/post-checkout");
    fs::write(&hook, "#!/bin/sh\necho keep >ignored\nexit 1\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    repo.reject(&["prewarm", "--adaptive"]);
    fs::remove_file(hook).unwrap();
    let listing = git(&repo.main, &["worktree", "list", "--porcelain"]);
    let slot = fs::read_dir(&repo.root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.join("ignored").exists())
        .unwrap();
    let stopped = repo.run(&["prewarm", "--adaptive"]);
    assert_eq!(stopped["created"], 0);
    assert!(
        stopped["paused"]
            .as_str()
            .unwrap()
            .contains(slot.to_str().unwrap())
    );
    assert_eq!(
        git(&repo.main, &["worktree", "list", "--porcelain"]),
        listing
    );
    assert_eq!(fs::read(slot.join("ignored")).unwrap(), b"keep\n");
    fs::remove_file(slot.join("ignored")).unwrap();
    git(&repo.main, &["worktree", "remove", slot.to_str().unwrap()]);
    assert_eq!(repo.run(&["prewarm", "--adaptive"])["created"], 1);
}

#[test]
fn storage_pressure_pauses_adaptive_work_but_never_blocks_a_claim() {
    let repo = Repo::new();
    let config = repo.main.join(".git/infinite-forest-hosts.json");
    let preview = || repo.run(&["prewarm", "--adaptive", "--preview"]);
    let refill = || repo.run(&["prewarm", "--adaptive"]);
    repo.run(ACQUIRE);
    fs::write(&config, r#"{"min_free_gib":18446744073709551615}"#).unwrap();
    let low = preview();
    assert_eq!(low["requested"], 1);
    assert_eq!(low["planned"], 0);
    assert!(low["paused"].as_str().unwrap().contains("free space"));
    assert_eq!(refill()["created"], 0);
    fs::write(&config, r#"{"min_free_gib":0}"#).unwrap();
    assert_eq!(preview()["planned"], 1);
    let first = refill();
    let old = first["head"].as_str().unwrap();
    let slot = Path::new(first["ready"][0].as_str().unwrap());
    expire_demand(&repo, old);
    fs::write(repo.main.join("tracked"), "next").unwrap();
    repo.commit();
    repo.run(&["acquire", "next", "--session", "b"]);
    fs::write(&config, r#"{"budget_gib":0,"min_free_gib":0}"#).unwrap();
    let over = preview();
    assert!(over["would_refresh"].is_null());
    assert!(refill()["paused"].as_str().unwrap().contains("budget"));
    assert_eq!(git(slot, &["rev-parse", "HEAD"]).trim(), old);
    let hit = repo.run(&["acquire", "previous", "--session", "c", "--base", old]);
    assert_eq!(hit["path"], json!(slot));
    assert_eq!(hit["prewarmed"], true);
}

fn expire_demand(repo: &Repo, head: &str) {
    let path = repo.main.join(".git/infinite-forest-demand-v1.json");
    let mut samples: Vec<Value> = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for s in &mut samples {
        if s["head"] == head {
            s["at"] = json!(0);
        }
    }
    fs::write(path, serde_json::to_vec(&samples).unwrap()).unwrap();
}

#[test]
fn adaptive_refresh_only_switches_quiet_clean_adaptive_slots() {
    let repo = Repo::new();
    for n in 0..6 {
        repo.run(&["acquire", &format!("start-{n}"), "--session", "a"]);
    }
    let pool = repo.run(&["prewarm", "--adaptive", "--count", "6"]);
    let old = pool["head"].as_str().unwrap();
    let slots: Vec<_> = pool["ready"]
        .as_array()
        .unwrap()
        .iter()
        .map(|path| Path::new(path.as_str().unwrap()))
        .collect();
    let fixed = repo.run(&["prewarm", "--count", "8"]);
    assert_eq!(fixed["created"], 2);
    fs::write(slots[0].join("ignored"), "cache").unwrap();
    fs::write(slots[1].join("tracked"), "user edits").unwrap();
    git(
        &repo.main,
        &["worktree", "lock", slots[2].to_str().unwrap()],
    );
    git(slots[3], &["update-index", "--skip-worktree", "tracked"]);
    fs::write(slots[3].join("tracked"), "hidden").unwrap();
    fs::write(slots[4].join("notes"), "untracked").unwrap();
    fs::write(repo.main.join("tracked"), "next").unwrap();
    repo.commit();
    repo.run(ACQUIRE);
    let preview = || repo.run(&["prewarm", "--adaptive", "--preview"]);
    let active = preview();
    assert_eq!(active["planned"], 0);
    assert!(active["would_refresh"].is_null());
    expire_demand(&repo, old);
    let plan = preview();
    assert_eq!(plan["would_refresh"], json!([slots[5]]));
    assert_eq!(git(slots[5], &["rev-parse", "HEAD"]).trim(), old);
    let report = repo.run(&["prewarm", "--adaptive"]);
    assert_eq!(report["created"], 0);
    assert_eq!(report["refreshed"], plan["would_refresh"]);
    assert_eq!(report["ready"], report["refreshed"]);
    assert_eq!(report["unavailable"].as_array().unwrap().len(), 7);
    assert_eq!(fs::read(slots[0].join("ignored")).unwrap(), b"cache");
    assert_eq!(fs::read(slots[1].join("tracked")).unwrap(), b"user edits");
    assert_eq!(fs::read(slots[3].join("tracked")).unwrap(), b"hidden");
    assert_eq!(fs::read(slots[4].join("notes")).unwrap(), b"untracked");
    let claim = repo.run(&["acquire", "fresh", "--session", "b"]);
    assert_eq!(claim["path"], json!(slots[5]));
    assert_eq!(fs::read(slots[5].join("tracked")).unwrap(), b"next");
}

#[test]
fn interrupted_refresh_stays_unavailable_even_after_local_data_is_removed() {
    use std::os::unix::fs::PermissionsExt;
    let repo = Repo::new();
    repo.run(ACQUIRE);
    let first = repo.run(&["prewarm", "--adaptive"]);
    let slot = Path::new(first["ready"][0].as_str().unwrap());
    expire_demand(&repo, first["head"].as_str().unwrap());
    fs::write(repo.main.join("tracked"), "next").unwrap();
    repo.commit();
    repo.run(&["acquire", "next", "--session", "a"]);
    let hook = repo.main.join(".git/hooks/post-checkout");
    fs::write(&hook, "#!/bin/sh\necho hook >ignored\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    repo.reject(&["prewarm", "--adaptive"]);
    fs::remove_file(hook).unwrap();
    assert_eq!(fs::read(slot.join("ignored")).unwrap(), b"hook\n");
    fs::remove_file(slot.join("ignored")).unwrap();
    let next = repo.run(&["prewarm", "--adaptive"]);
    assert_eq!(next["unavailable"], json!([slot]));
    assert_eq!(next["created"], 1);
    let claim = repo.run(&["acquire", "after", "--session", "a"]);
    assert_ne!(claim["path"], json!(slot));
    assert!(git(slot, &["branch", "--show-current"]).is_empty());
}

#[test]
fn previews_leave_git_and_the_worktree_root_untouched() {
    let repo = Repo::new();
    let listing = || git(&repo.main, &["worktree", "list", "--porcelain"]);
    let before = listing();
    let plan = repo.run(&["prewarm", "--preview"]);
    assert_eq!(plan["planned"], 2);
    assert_eq!(plan["created"], 0);
    let (mut server, mut call) = mcp(&repo);
    let adaptive = call(3, "prewarm", json!({"adaptive":true, "preview":true}));
    assert_eq!(adaptive["structuredContent"]["planned"], 0);
    assert_eq!(adaptive["structuredContent"]["requested"], 0);
    drop(call);
    assert!(server.wait().unwrap().success());
    assert!(!repo.root.exists());
    assert_eq!(listing(), before);
    assert!(!fs::read_dir(repo.main.join(".git")).unwrap().any(|e| {
        e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("infinite-forest")
    }));
}

#[test]
fn adaptive_targets_follow_eligible_starts_at_the_same_commit_and_root() {
    let repo = Repo::with_directories();
    let preview = || repo.run(&["prewarm", "--adaptive", "--preview", "--count", "4"]);
    repo.run(&["acquire", "sparse", "--session", "a", "--sparse", "docs"]);
    repo.run(&["acquire", "full", "--session", "b", "--no-copy-on-write"]);
    repo.run(&["acquire", "old", "--session", "c", "--base", "HEAD~1"]);
    assert_eq!(preview()["requested"], 0);
    assert_eq!(
        repo.run(&["prewarm", "--adaptive", "--preview", "--base", "HEAD~1"])["requested"],
        1
    );
    let claim = repo.run(ACQUIRE);
    repo.run(ACQUIRE);
    repo.reject(COMPETE);
    repo.run(&["release", claim["assignment"].as_str().unwrap()]);
    repo.run(COMPETE);
    assert_eq!(
        preview()["adaptive"],
        json!({"recent":1,"burst":1,"hits":0,"limit":4})
    );
    let first = repo.run(&["prewarm", "--adaptive"]);
    assert_eq!(first["created"], 1);
    let hit = repo.run(&["acquire", "next", "--session", "opencode:private"]);
    assert_eq!(hit["path"], first["ready"][0]);
    assert_eq!(
        preview()["adaptive"],
        json!({"recent":2,"burst":2,"hits":1,"limit":4})
    );
    repo.run(&["acquire", "third", "--session", "a"]);
    assert_eq!(preview()["requested"], 3);
    assert_eq!(repo.run(&["prewarm", "--adaptive"])["created"], 2);
    let other = repo.root.with_file_name("other root");
    let out = command(env!("CARGO_BIN_EXE_inforest"))
        .arg("-C")
        .arg(&repo.main)
        .arg("--root")
        .arg(&other)
        .args(["--json", "prewarm", "--adaptive", "--preview"])
        .output()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&success(out)).unwrap()["requested"],
        0
    );
    assert!(!other.exists());
    let path = repo.main.join(".git/infinite-forest-demand-v1.json");
    let data = fs::read_to_string(&path).unwrap();
    assert!(
        !data.contains("private")
            && !data.contains("feature/test")
            && !data.contains("agent checkouts")
    );
    let mut samples = serde_json::from_str::<Vec<Value>>(&data).unwrap();
    let now = samples.last().unwrap()["at"].as_u64().unwrap();
    for s in &mut samples {
        s["at"] = json!(now - 300);
    }
    fs::write(&path, serde_json::to_vec(&samples).unwrap()).unwrap();
    assert_eq!(preview()["requested"], 1);
    for s in &mut samples {
        s["at"] = json!(now - 3600);
    }
    fs::write(&path, serde_json::to_vec(&samples).unwrap()).unwrap();
    let quiet = repo.run(&["prewarm", "--adaptive"]);
    assert_eq!(quiet["requested"], 0);
    assert_eq!(quiet["ready"].as_array().unwrap().len(), 2);
    fs::write(&path, "broken").unwrap();
    let another = repo.run(&["acquire", "after", "--session", "c"]);
    assert_eq!(another["prewarmed"], true);
    assert_eq!(fs::read(path).unwrap(), b"broken");
}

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
fn a_hook_moving_the_tip_during_a_pool_claim_cannot_publish_an_assignment() {
    use std::os::unix::fs::PermissionsExt;

    let repo = Repo::with_directories();
    let pool = repo.run(&["prewarm", "--count", "1"]);
    let slot = Path::new(pool["ready"][0].as_str().unwrap());
    let hook = repo.main.join(".git/hooks/post-checkout");
    fs::write(&hook, "#!/bin/sh\ngit update-ref HEAD HEAD~1\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    repo.reject(ACQUIRE);
    assert_eq!(
        git(slot, &["rev-parse", "HEAD"]),
        git(&repo.main, &["rev-parse", "HEAD~1"])
    );
    let changed = &repo.run(&["list"])["worktrees"][1];
    assert_eq!(changed["branch"], "feature/test");
    assert_eq!(changed["managed"], false);
    assert!(changed["session"].is_null());
    repo.reject(COMPETE);
}

#[test]
fn a_hook_cannot_turn_a_full_pool_claim_into_a_sparse_assignment() {
    use std::os::unix::fs::PermissionsExt;

    let repo = Repo::with_directories();
    repo.run(&["prewarm", "--count", "1"]);
    let hook = repo.main.join(".git/hooks/post-checkout");
    fs::write(&hook, "#!/bin/sh\ngit sparse-checkout set --cone docs\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    repo.reject(ACQUIRE);
    let changed = &repo.run(&["list"])["worktrees"][1];
    assert_eq!(changed["checkout"]["mode"], "sparse");
    assert!(changed["session"].is_null());
    repo.reject(COMPETE);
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
