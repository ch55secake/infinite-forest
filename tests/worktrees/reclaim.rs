use std::os::unix::fs::symlink;

use rustix::fs::{FlockOperation, fcntl_lock};

use super::{features::cargo, *};

fn project() -> Repo {
    let repo = Repo::new();
    fs::write(repo.main.join(".gitignore"), "/target/\n").unwrap();
    fs::write(
        repo.main.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='1.0.0'\nedition='2024'\n",
    )
    .unwrap();
    fs::create_dir(repo.main.join("src")).unwrap();
    fs::write(repo.main.join("src/main.rs"), "fn main() {}\n").unwrap();
    cargo(&repo.main, &["generate-lockfile"]);
    repo.commit();
    repo
}

#[test]
fn reclaim_keeps_a_buildable_registered_checkout_and_final_binary() {
    let repo = project();
    let claim = repo.run(ACQUIRE);
    let path = Path::new(claim["path"].as_str().unwrap());
    let profile = path.join("target/debug");
    cargo(path, &["build", "--locked"]);
    let binary = fs::read(profile.join("fixture")).unwrap();
    fs::write(profile.join("notes"), "local").unwrap();
    repo.run(&["release", claim["assignment"].as_str().unwrap()]);
    let registrations = || git(&repo.main, &["worktree", "list", "--porcelain", "-z"]);
    let before = registrations();
    let usage = || repo.run(&["storage", "feature/test"])["total"].clone();
    let original = usage();
    let preview = repo.run(&["optimize", "--preview", "--incremental"]);
    let plan = &preview["candidates"][0]["reclaim"];
    assert!(plan["sessions"].as_u64().unwrap_or(0) > 0, "{preview}");
    assert_eq!(usage()["files"], original["files"]);
    let (mut server, mut call) = mcp(&repo);
    let result = call(3, "reclaim", json!({"plan":plan["id"]}));
    let receipt = &result["structuredContent"];
    assert_eq!(receipt["removed"]["id"], plan["id"], "{result}");
    assert_eq!(receipt["path"], claim["path"]);
    assert!(receipt["free_before"].is_u64());
    assert!(receipt["free_after"].is_u64());
    assert_eq!(
        original["logical_bytes"].as_u64().unwrap() - usage()["logical_bytes"].as_u64().unwrap(),
        plan["size"]["logical_bytes"]
    );
    repo.reject(&["reclaim", plan["id"].as_str().unwrap()]);
    assert_eq!(registrations(), before);
    assert_eq!(fs::read(profile.join("fixture")).unwrap(), binary);
    assert_eq!(fs::read(profile.join("notes")).unwrap(), b"local");
    assert!(profile.join(".cargo-lock").is_file());
    assert_eq!(repo.run(ACQUIRE)["path"], claim["path"]);
    fs::write(
        path.join("src/main.rs"),
        "fn main() { println!(\"ok\"); }\n",
    )
    .unwrap();
    cargo(path, &["build", "--locked"]);
    assert_eq!(
        success(Command::new(profile.join("fixture")).output().unwrap()),
        "ok\n"
    );
    drop(call);
    assert!(server.wait().unwrap().success());
}

const SESSION: &str = "s-hpf8p5w3kw-0dupq97-coc2glgs9a7prdxft3beh1f72";
const LOCK: &str = "s-hpf8p5w3kw-0dupq97.lock";

fn fixture() -> (Repo, PathBuf, PathBuf) {
    let repo = project();
    let claim = repo.run(ACQUIRE);
    let path = PathBuf::from(claim["path"].as_str().unwrap());
    let profile = path.join("target/debug");
    let session = profile
        .join("incremental/fixture-0vdmspddquqj9")
        .join(SESSION);
    fs::create_dir_all(&session).unwrap();
    fs::create_dir(profile.join("deps")).unwrap();
    fs::create_dir(profile.join(".fingerprint")).unwrap();
    for name in [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"] {
        fs::write(profile.join(name), b"").unwrap();
    }
    fs::write(session.with_file_name(LOCK), b"").unwrap();
    for name in ["dep-graph.bin", "work-products.bin", "query-cache.bin"] {
        fs::write(session.join(name), b"RSIC\0\0sample").unwrap();
    }
    repo.run(&["release", claim["assignment"].as_str().unwrap()]);
    (repo, path, session)
}

fn plan(repo: &Repo) -> String {
    let preview = repo.run(&["optimize", "--preview"]);
    preview["candidates"][0]["reclaim"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{preview}"))
        .to_owned()
}

#[test]
fn stale_plans_cannot_cross_assignments_or_build_and_git_locks() {
    let (repo, path, session) = fixture();
    let id = plan(&repo);
    let apply = ["reclaim", &id];
    let busy = fs::File::open(path.join("target/debug/.cargo-build-lock")).unwrap();
    busy.lock().unwrap();
    repo.reject(&apply);
    drop(busy);
    let reader = fs::File::open(session.with_file_name(LOCK)).unwrap();
    fcntl_lock(&reader, FlockOperation::NonBlockingLockShared).unwrap();
    repo.reject(&apply);
    drop(reader);
    git(&repo.main, &["worktree", "lock", path.to_str().unwrap()]);
    repo.reject(&apply);
    git(&repo.main, &["worktree", "unlock", path.to_str().unwrap()]);
    let claim = repo.run(COMPETE);
    repo.reject(&apply);
    repo.run(&["release", claim["assignment"].as_str().unwrap()]);
    repo.reject(&apply);
    let fresh = plan(&repo);
    assert_ne!(id, fresh);
    git(
        &path,
        &["add", "-f", session.join("dep-graph.bin").to_str().unwrap()],
    );
    git(&path, &["reset", "HEAD", "--", "target"]);
    repo.reject(&["reclaim", &fresh]);
    let fresh = plan(&repo);
    fs::write(session.join("dep-graph.bin"), b"RSIC\0\0changed").unwrap();
    repo.reject(&["reclaim", &fresh]);
    assert_eq!(
        fs::read(session.join("dep-graph.bin")).unwrap(),
        b"RSIC\0\0changed"
    );
}

#[test]
fn unknown_files_links_and_edits_block_cleanup() {
    let (repo, path, session) = fixture();
    let index = session.join("query-cache.bin");
    let protected = || {
        let preview = repo.run(&["optimize", "--preview"]);
        assert!(preview["candidates"][0]["reclaim"].is_null(), "{preview}");
    };
    let id = plan(&repo);
    fs::write(session.join("notes"), "private").unwrap();
    protected();
    repo.reject(&["reclaim", &id]);
    assert_eq!(fs::read(session.join("notes")).unwrap(), b"private");
    fs::remove_file(session.join("notes")).unwrap();
    let outside = repo.main.join("personal");
    fs::rename(&index, &outside).unwrap();
    symlink(&outside, &index).unwrap();
    protected();
    fs::remove_file(&index).unwrap();
    fs::hard_link(&outside, &index).unwrap();
    protected();
    fs::remove_file(&index).unwrap();
    fs::write(&index, "notes").unwrap();
    protected();
    fs::write(&index, "RSIC\0\0new").unwrap();
    let object = session.join("02q78jtwpgeucn56lwuycllgf.o");
    let mut executable = [0; 18];
    executable[..6].copy_from_slice(b"\x7fELF\x02\x01");
    executable[16] = 2;
    fs::write(&object, executable).unwrap();
    protected();
    fs::remove_file(object).unwrap();
    let id = plan(&repo);
    fs::write(path.join("tracked"), "editing").unwrap();
    repo.reject(&["reclaim", &id]);
    assert_eq!(fs::read(path.join("tracked")).unwrap(), b"editing");
    fs::write(path.join("tracked"), "original").unwrap();
    git(&path, &["add", "-f", index.to_str().unwrap()]);
    protected();
    assert_eq!(fs::read(outside).unwrap(), b"RSIC\0\0sample");
    assert!(index.is_file());
}

#[test]
fn reclaim_counts_links_between_sessions_once_and_rejects_unknown_activity() {
    let (repo, path, session) = fixture();
    let other = session.with_file_name("s-hpf8q03bxk-0qvv7zy-final");
    fs::create_dir(&other).unwrap();
    fs::write(session.with_file_name("s-hpf8q03bxk-0qvv7zy.lock"), b"").unwrap();
    for entry in fs::read_dir(&session).unwrap() {
        let entry = entry.unwrap();
        fs::hard_link(entry.path(), other.join(entry.file_name())).unwrap();
    }
    let debug_output = path.join("target/debug/deps/fixture.o");
    let mut object = [0; 18];
    object[..6].copy_from_slice(b"\x7fELF\x02\x01");
    object[16] = 1;
    fs::write(&debug_output, object).unwrap();
    fs::hard_link(&debug_output, session.join("02q78jtwpgeucn56lwuycllgf.o")).unwrap();
    let id = plan(&repo);
    let artifact = path.join("target/debug/.cargo-artifact-lock");
    fs::remove_file(&artifact).unwrap();
    symlink(&session, &artifact).unwrap();
    repo.reject(&["reclaim", &id]);
    let scan = repo.run(&["storage", "feature/test"]);
    assert_eq!(scan["worktrees"][0]["usage"]["cargo_activity"], "unknown");
    fs::remove_file(&artifact).unwrap();
    fs::write(artifact, b"").unwrap();
    let result = repo.run(&["reclaim", &plan(&repo)]);
    assert_eq!(result["removed"]["sessions"], 2);
    assert_eq!(result["removed"]["size"]["files"], 3);
    assert_eq!(result["removed"]["retained_objects"], 1);
    assert_eq!(fs::read(debug_output).unwrap(), object);
    assert!(!session.exists());
    assert!(!other.exists());
}

#[test]
fn reclaim_rechecks_limits_and_honors_only_the_reviewed_overrides() {
    let (repo, _, session) = fixture();
    let config = repo.main.join(".git/infinite-forest-hosts.json");
    let unrestricted = plan(&repo);
    fs::write(&config, r#"{"budget_gib":0}"#).unwrap();
    let over = plan(&repo);
    repo.reject(&["reclaim", &unrestricted]);
    fs::write(&config, r#"{"budget_gib":10,"min_free_gib":0}"#).unwrap();
    let within = repo.run(&["optimize", "--preview"]);
    let candidate = &within["candidates"][0];
    assert!(candidate["reclaim"].is_null());
    assert_eq!(candidate["protected"], "volume is within storage limits");
    repo.reject(&["reclaim", &over]);
    let constrained = repo.run(&["optimize", "--preview", "--budget-gib", "0"]);
    let id = constrained["candidates"][0]["reclaim"]["id"]
        .as_str()
        .unwrap();
    repo.reject(&["reclaim", id]);
    repo.reject(&["reclaim", id, "--budget-gib", "0", "--min-free-gib", "1"]);
    let held = fs::File::open(repo.main.join(".git/infinite-forest-reclaim.lock")).unwrap();
    held.lock().unwrap();
    repo.reject(&["reclaim", id, "--budget-gib", "0"]);
    drop(held);
    assert!(session.is_dir());
    let (mut server, mut call) = mcp(&repo);
    let result = call(3, "reclaim", json!({"plan":id,"budget_gib":0}));
    assert_eq!(result["structuredContent"]["removed"]["id"], id, "{result}");
    assert!(!session.exists());
    drop(call);
    assert!(server.wait().unwrap().success());
}
