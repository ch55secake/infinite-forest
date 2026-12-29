use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};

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
fn donor_search_prefers_clean_exact_revisions_across_batches() {
    let repo = Repo::new();
    fs::write(repo.main.join("extra"), "new").unwrap();
    repo.commit();
    fs::write(repo.main.join("tracked"), "caller edit").unwrap();
    // The first checkout matches every requested blob but is at a different
    // revision. The first four exact-revision checkouts have local edits.
    for i in 0..7 {
        let path = repo.root.join(format!("donor-{i}"));
        let base = if i == 0 { "HEAD" } else { "HEAD~1" };
        git(
            &repo.main,
            &["worktree", "add", "--detach", path.to_str().unwrap(), base],
        );
        if (1..=4).contains(&i) {
            fs::write(path.join("tracked"), "other local edit").unwrap();
        }
    }
    let claim = repo.run(&["acquire", "task", "--session", "a", "--base", "HEAD~1"]);
    let path = Path::new(claim["path"].as_str().unwrap());
    assert_eq!(fs::read(path.join("tracked")).unwrap(), b"original");
    assert!(!path.join("extra").exists());
    if repo.can_clone() {
        assert_eq!(claim["cloned"]["files"], 2);
        assert_eq!(claim["cloned"]["source"], json!(repo.root.join("donor-5")));
    }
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

#[test]
fn cache_exports_share_downloads_but_not_build_directories() {
    let repo = Repo::new();
    let base = repo.root.join("cache's location");
    let script = success(
        repo.cli(&repo.main)
            .arg("cache")
            .env("FOREST_CACHE_ROOT", &base)
            .env_remove("UV_CACHE_DIR")
            .env_remove("pnpm_config_store_dir")
            .env_remove("PNPM_CONFIG_STORE_DIR")
            .env("CARGO_HOME", repo.main.join("../cargo"))
            .output()
            .unwrap(),
    );
    let text = success(
        command("sh")
            .args([
                "-c",
                &format!("{script}\nprintf '%s\\n' \"$UV_CACHE_DIR\" \"$CARGO_HOME\" \"$pnpm_config_store_dir\""),
            ])
            .output()
            .unwrap(),
    );
    assert_eq!(
        text,
        format!(
            "{}/uv\n{}/../cargo\n{}/pnpm\n",
            base.display(),
            repo.main.display(),
            base.display()
        )
    );
    assert!(!script.contains("CARGO_TARGET_DIR"));
}

pub(super) fn cargo(dir: &Path, args: &[&str]) {
    success(
        command("cargo")
            .current_dir(dir)
            .args(args)
            .arg("--offline")
            // The fixture needs rustc's own incremental files. A builder's
            // compiler cache can reject incremental compilation entirely.
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("CARGO_BUILD_RUSTC_WRAPPER")
            .env_remove("CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER")
            .env("CARGO_INCREMENTAL", "1")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_BUILD_DIR")
            .env_remove("CARGO_CACHE_RUSTC_INFO")
            .output()
            .unwrap(),
    );
}

#[test]
fn warm_build_is_independent_and_skips_busy_or_incompatible_sources() {
    let repo = Repo::new();
    fs::write(repo.main.join(".gitignore"), "/target/\n").unwrap();
    fs::write(
        repo.main.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='1.0.0'\nedition='2024'\n",
    )
    .unwrap();
    fs::create_dir(repo.main.join("src")).unwrap();
    fs::write(
        repo.main.join("src/main.rs"),
        "fn main() {}\n#[test] fn runs(){main()}\n",
    )
    .unwrap();
    cargo(&repo.main, &["generate-lockfile"]);
    repo.commit();
    cargo(&repo.main, &["build", "--locked"]);
    let profile = repo.main.join("target/debug");
    fs::write(profile.join("notes"), "private").unwrap();
    let extra = profile.join("incremental/large");
    fs::create_dir_all(&extra).unwrap();
    for i in 0..300 {
        fs::write(extra.join(i.to_string()), format!("data-{i}")).unwrap();
    }
    let lock = fs::File::open(profile.join(".cargo-lock")).unwrap();
    lock.lock().unwrap();
    let acquire = |branch: &str| repo.run(&["acquire", branch, "--session", "a", "--warm"]);
    let busy = acquire("busy");
    assert!(
        busy["warm"]["cold"].as_str().unwrap().contains("busy"),
        "{busy}"
    );
    drop(lock);
    let pool = repo.run(&["prewarm", "--count", "1"]);
    let claim = acquire("warm");
    assert_eq!(claim["path"], pool["ready"][0]);
    assert_eq!(claim["prewarmed"], true);
    let path = Path::new(claim["path"].as_str().unwrap());
    let debug = path.join("target/debug");
    assert!(!debug.join("notes").exists());
    assert!(!debug.join("fixture").exists());
    if repo.can_clone() {
        assert!(
            claim["warm"]["cloned"]["files"]
                .as_u64()
                .is_some_and(|n| n > 0),
            "{claim}"
        );
        for i in 0..300 {
            let file = debug.join("incremental/large").join(i.to_string());
            assert_eq!(fs::read_to_string(&file).unwrap(), format!("data-{i}"));
            assert_eq!(
                file.metadata().unwrap().modified().unwrap(),
                extra
                    .join(i.to_string())
                    .metadata()
                    .unwrap()
                    .modified()
                    .unwrap()
            );
        }
        let outputs = if debug.join("deps").is_dir() {
            debug.join("deps")
        } else {
            fs::read_dir(debug.join("build/fixture"))
                .unwrap()
                .find_map(|dir| {
                    let out = dir.unwrap().path().join("out");
                    out.is_dir().then_some(out)
                })
                .unwrap()
        };
        let storage = repo.run(&["storage", "warm"]);
        assert_eq!(
            storage["worktrees"][0]["usage"]["cargo_cache"]["files"],
            claim["warm"]["cloned"]["files"]
        );
        let entry = fs::read_dir(outputs)
            .unwrap()
            .map(Result::unwrap)
            .find(|entry| entry.path().extension().is_some_and(|ext| ext == "d"))
            .unwrap();
        let original = profile.join(entry.path().strip_prefix(&debug).unwrap());
        let bytes = fs::read(&original).unwrap();
        fs::write(entry.path(), b"independent").unwrap();
        assert_eq!(fs::read(&original).unwrap(), bytes);
        fs::write(entry.path(), bytes).unwrap();
    } else {
        assert!(!debug.exists());
    }
    cargo(path, &["test", "--locked"]);
    assert!(git(path, &["status", "--porcelain"]).is_empty());
    symlink(repo.main.join("tracked"), extra.join("link")).unwrap();
    let invalid = acquire("invalid");
    assert!(
        invalid["warm"]["cold"]
            .as_str()
            .unwrap()
            .contains("symlink"),
        "{invalid}"
    );
    assert!(
        !Path::new(invalid["path"].as_str().unwrap())
            .join("target")
            .exists()
    );
    fs::remove_file(extra.join("link")).unwrap();
    fs::write(
        repo.main.join("target/.rustc_info.json"),
        r#"{"outputs":{}}"#,
    )
    .unwrap();
    assert_eq!(
        acquire("incompatible")["warm"]["cold"],
        "different Rust toolchain"
    );
    fs::write(repo.main.join("tracked"), "dirty").unwrap();
    assert_eq!(
        acquire("dirty")["warm"]["cold"],
        "checkout has local changes"
    );
    assert!(acquire("warm")["warm"].is_null());
}

#[test]
fn incremental_scans_reuse_only_unchanged_samples_and_check_live_state() {
    let repo = Repo::new();
    fs::write(repo.main.join(".gitignore"), "/target/\n").unwrap();
    repo.commit();
    let claim = repo.run(ACQUIRE);
    let path = Path::new(claim["path"].as_str().unwrap());
    let profile = path.join("target/debug");
    fs::create_dir_all(profile.join("deps")).unwrap();
    fs::create_dir(profile.join(".fingerprint")).unwrap();
    fs::write(profile.join("deps/cache"), b"cache").unwrap();
    let lock = fs::File::create(profile.join(".cargo-lock")).unwrap();
    let scan = |flag| repo.run(&["storage", "feature/test", flag])["worktrees"][0]["usage"].clone();
    let first = scan("--incremental");
    assert_eq!(first["reused_files"], 0);
    assert_eq!(first["total"]["files"], 4);
    let next = scan("--incremental");
    assert_eq!(next["reused_files"], 4);
    assert_eq!(next["total"], first["total"]);

    fs::write(path.join("tracked"), "resized file").unwrap();
    fs::write(path.join("local"), "data").unwrap();
    fs::hard_link(path.join("local"), path.join("alias")).unwrap();
    lock.lock().unwrap();
    let edited = scan("--incremental");
    assert_eq!(edited["reused_files"], 3);
    assert_eq!(edited["total"]["files"], 5);
    assert_eq!(edited["cargo_activity"], "locked");
    assert_eq!(
        edited["total"],
        repo.run(&["storage", "feature/test"])["total"]
    );
    git(path, &["add", "local"]);
    fs::remove_file(profile.join("deps/cache")).unwrap();
    let reclassified = scan("--incremental");
    assert_eq!(reclassified["tracked"]["files"], 3);
    assert_eq!(reclassified["untracked"]["files"], 0);
    assert_eq!(reclassified["cargo_cache"]["files"], 0);
    assert_eq!(reclassified["reused_files"], 4);
    assert_eq!(scan("--refresh")["reused_files"], 0);
    assert_eq!(repo.run(&["optimize", "--incremental"])["reused_files"], 4);
    repo.reject(&["storage", "--incremental", "--refresh"]);

    let admin = git(path, &["rev-parse", "--absolute-git-dir"]);
    let saved = Path::new(admin.trim()).join("infinite-forest-storage-v1.json");
    fs::write(&saved, b"broken").unwrap();
    assert_eq!(scan("--incremental")["reused_files"], 0);
    assert_eq!(scan("--incremental")["reused_files"], 4);
    repo.run(&["acquire", "another", "--session", "b"]);
    assert_eq!(scan("--incremental")["reused_files"], 0);
}

#[test]
fn budget_preview_ignores_assignments_and_locked_profiles_and_preserves_files() {
    let repo = Repo::new();
    fs::write(repo.main.join(".gitignore"), "/target/\n").unwrap();
    repo.commit();
    let claim = repo.run(ACQUIRE);
    let profile = Path::new(claim["path"].as_str().unwrap()).join("target/debug");
    for dir in ["deps", ".fingerprint"] {
        fs::create_dir_all(profile.join(dir)).unwrap();
    }
    fs::write(profile.join("deps/lib"), b"cache").unwrap();
    for (id, kind) in [
        ("abcdef1234567890", "compiler"),
        ("0123456789abcdef", "script"),
        ("manual", "notes"),
    ] {
        let unit = profile.join("build/sample").join(id);
        fs::create_dir_all(unit.join("fingerprint")).unwrap();
        fs::create_dir_all(unit.join("out")).unwrap();
        fs::write(unit.join("out/data"), kind).unwrap();
        if kind == "script" {
            fs::create_dir(unit.join("run")).unwrap();
        }
    }
    fs::write(profile.join("notes"), b"keep").unwrap();
    let lock = fs::File::create(profile.join(".cargo-lock")).unwrap();
    fs::write(
        repo.main.join(".git/infinite-forest-hosts.json"),
        r#"{"budget_gib":0}"#,
    )
    .unwrap();
    let preview = || repo.run(&["optimize", "--preview"]);
    assert_eq!(preview()["candidates"], json!([]));
    repo.run(&["release", claim["assignment"].as_str().unwrap()]);
    lock.lock().unwrap();
    assert_eq!(preview()["candidates"], json!([]));
    drop(lock);
    let result = preview();
    let candidate = &result["candidates"][0];
    let volume = &result["volumes"][candidate["device"].to_string()];
    assert_eq!(candidate["over_budget"], true);
    assert_eq!(volume["excess_allocated_bytes"], volume["allocated_bytes"]);
    assert!(volume["allocated_bytes"].as_u64().unwrap() > 0);
    let override_limits = repo.run(&["optimize", "--budget-gib", "1", "--min-free-gib", "0"]);
    assert_eq!(override_limits["candidates"][0]["over_budget"], false);
    assert_eq!(candidate["cache"]["logical_bytes"], 5 + 8);
    assert_eq!(fs::read(profile.join("deps/lib")).unwrap(), b"cache");
    assert_eq!(fs::read(profile.join("notes")).unwrap(), b"keep");
}

// Exercise the real command, quoting and stdin protocol against a separate
// clone. Only the SSH connection itself is replaced.
#[test]
fn ssh_inventory_and_handoff_preserve_git_state_and_survive_a_lost_receipt() {
    let repo = Repo::new();
    let remote = repo.main.with_file_name("remote's repo");
    git(
        &repo.main,
        &["clone", "--no-local", ".", remote.to_str().unwrap()],
    );
    let bin = repo.main.with_file_name("bin");
    fs::create_dir(&bin).unwrap();
    symlink(env!("CARGO_BIN_EXE_inforest"), bin.join("inforest")).unwrap();
    let ssh = bin.join("ssh");
    fs::write(
        &ssh,
        r#"#!/bin/sh
while [ "$1" != -- ]; do shift; done
[ "$2" = online ] || exit 255
case "$3:$DROP_ACK" in
  *receive*:1) sh -c "$3" >/dev/null; exit 1 ;;
esac
exec sh -c "$3"
"#,
    )
    .unwrap();
    fs::set_permissions(ssh, fs::Permissions::from_mode(0o755)).unwrap();
    let config = json!({"hosts":{
        "online":{"repository":remote,"root":remote.with_file_name("remote tasks")},
        "offline":{"repository":remote}
    }});
    fs::write(
        repo.main.join(".git/infinite-forest-hosts.json"),
        config.to_string(),
    )
    .unwrap();
    let run = |args: &[&str], drop_ack: bool| {
        repo.cli(&repo.main)
            .arg("--json")
            .args(args)
            .env(
                "PATH",
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            )
            .env("DROP_ACK", if drop_ack { "1" } else { "0" })
            .output()
            .unwrap()
    };
    for cmd in ["list", "storage", "optimize"] {
        let report: Value =
            serde_json::from_str(&success(run(&[cmd, "--all-hosts"], false))).unwrap();
        assert_eq!(report["hosts"][0]["host"], "local");
        assert!(report["hosts"][1]["error"].is_string());
        assert!(report["hosts"][2]["data"].is_object(), "{report}");
    }
    let claim = repo.run(ACQUIRE);
    let src = Path::new(claim["path"].as_str().unwrap());
    fs::write(src.join("tracked"), "new commit").unwrap();
    git(
        src,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.org",
            "commit",
            "-am",
            "local",
        ],
    );
    fs::write(src.join("tracked"), "staged").unwrap();
    git(src, &["add", "tracked"]);
    fs::write(src.join("tracked"), "working").unwrap();
    fs::write(src.join("new file"), [0, 1, 255]).unwrap();
    fs::write(src.join("ignored"), "keep local").unwrap();
    let args = [
        "move",
        "feature/test",
        "--assignment",
        claim["assignment"].as_str().unwrap(),
        "--host",
        "online",
    ];
    let status = git(src, &["status", "--porcelain"]);
    git(&remote, &["switch", "-c", "feature/test"]);
    let conflict = run(&args, false);
    assert!(!conflict.status.success());
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("already has this branch"));
    assert_eq!(fs::read(remote.join("tracked")).unwrap(), b"original");
    git(&remote, &["switch", "main"]);
    git(&remote, &["branch", "-d", "feature/test"]);
    assert!(!run(&args, true).status.success());
    let entries: Value = serde_json::from_str(&success(
        repo.cli(&remote).args(["--json", "list"]).output().unwrap(),
    ))
    .unwrap();
    assert_eq!(entries["worktrees"][1]["session"], "agent-a");
    let received = Path::new(entries["worktrees"][1]["path"].as_str().unwrap());
    fs::write(received.join("tracked"), "changed during handoff").unwrap();
    assert!(!run(&args, false).status.success());
    assert_eq!(
        fs::read(received.join("tracked")).unwrap(),
        b"changed during handoff"
    );
    fs::write(received.join("tracked"), "working").unwrap();
    assert_eq!(repo.run(ACQUIRE)["assignment"], claim["assignment"]);
    let result: Value = serde_json::from_str(&success(run(&args, false))).unwrap();
    let dst = Path::new(result["path"].as_str().unwrap());
    assert_eq!(
        git(src, &["rev-parse", "HEAD"]),
        git(dst, &["rev-parse", "HEAD"])
    );
    assert_eq!(git(dst, &["status", "--porcelain"]), status);
    assert_eq!(git(dst, &["show", ":tracked"]), "staged");
    assert_eq!(fs::read(dst.join("tracked")).unwrap(), b"working");
    assert_eq!(fs::read(dst.join("new file")).unwrap(), [0, 1, 255]);
    assert!(!dst.join("ignored").exists());
    assert_eq!(git(src, &["status", "--porcelain"]), status);
    assert_eq!(fs::read(src.join("ignored")).unwrap(), b"keep local");
    repo.reject(&["release", claim["assignment"].as_str().unwrap()]);
    assert!(
        success(
            repo.cli(&remote)
                .args(["release", result["assignment"].as_str().unwrap()])
                .output()
                .unwrap()
        )
        .contains("Released")
    );
    let sparse = repo.run(&["acquire", "sparse", "--session", "s", "--sparse"]);
    let args = [
        "move",
        "sparse",
        "--assignment",
        sparse["assignment"].as_str().unwrap(),
        "--host",
        "online",
    ];
    let src = Path::new(sparse["path"].as_str().unwrap());
    fs::write(src.join("tracked"), "sparse edit").unwrap();
    assert!(!run(&args, false).status.success());
    git(src, &["restore", "tracked"]);
    let result: Value = serde_json::from_str(&success(run(&args, false))).unwrap();
    assert_eq!(result["state"]["sparse"], json!([]));
    assert_eq!(
        git(
            Path::new(result["path"].as_str().unwrap()),
            &["config", "--bool", "core.sparsecheckout"]
        ),
        "true\n"
    );
}
