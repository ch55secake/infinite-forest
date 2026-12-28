use std::os::unix::fs::{PermissionsExt, symlink};

use super::*;

fn cli(home: &Path) -> Command {
    let mut cmd = command(env!("CARGO_BIN_EXE_inforest"));
    cmd.current_dir(home).env("HOME", home).arg("--json");
    cmd
}

fn run(cmd: &mut Command) -> Value {
    serde_json::from_str(&success(cmd.output().unwrap())).unwrap()
}

#[test]
fn registry_is_machine_local_and_preserves_other_aliases() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let host = |args: &[&str]| run(cli(home).arg("host").args(args))["hosts"].clone();
    let default = host(&["list"]);
    assert_eq!(default, json!({"local":{"projects":[]}}));
    assert!(!home.join(".forest").exists());
    host(&["add", "local", "--projects", "/developer/repos"]);
    host(&[
        "add",
        "aegis",
        "--projects",
        "/remote/one",
        "--projects",
        "/remote/o'brien forks",
    ]);
    host(&["add", "other"]);
    let before = host(&["list"]);
    assert_eq!(
        before["aegis"]["projects"],
        json!(["/remote/o'brien forks", "/remote/one"])
    );
    for args in [
        &["add", "user@host"][..],
        &["add", "--", "-V"],
        &["add", "host", "--projects", "relative"],
    ] {
        assert!(
            !cli(home)
                .arg("host")
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    assert_eq!(host(&["list"]), before);
    host(&["remove", "aegis"]);
    host(&["remove", "local"]);
    assert_eq!(host(&["remove", "other"]), default);
    let path = home.join(".forest/hosts.json");
    fs::write(&path, "broken").unwrap();
    assert!(
        !cli(home)
            .args(["host", "add", "alias"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(fs::read(path).unwrap(), b"broken");
}

#[test]
fn fleet_groups_live_registrations_and_separates_unavailable_paths() {
    let repo = Repo::new();
    let home = repo.main.parent().unwrap();
    let projects = home.join("Projects");
    let team = projects.join("team");
    fs::create_dir_all(&team).unwrap();
    let linked = team.join("linked");
    git(
        &repo.main,
        &[
            "worktree",
            "add",
            "-b",
            "external",
            linked.to_str().unwrap(),
        ],
    );
    let missing = home.join("missing");
    git(
        &repo.main,
        &["worktree", "add", "-b", "gone", missing.to_str().unwrap()],
    );
    fs::rename(&missing, home.join("moved")).unwrap();
    git(
        &repo.main,
        &[
            "remote",
            "add",
            "origin",
            "https://user:secret@GitHub.com/Owner/APP.git?token=secret",
        ],
    );
    let claim = repo.run(ACQUIRE);
    git(&team, &["init", "-b", "main", "other"]);
    git(&team, &["init", "other/nested"]);
    git(home, &["init", "outside"]);
    symlink(home.join("outside"), projects.join("symlink")).unwrap();
    fs::create_dir(projects.join("broken")).unwrap();
    fs::write(projects.join("broken/.git"), "not a repository").unwrap();
    run(cli(home)
        .args(["host", "add", "local", "--projects"])
        .arg(&projects)
        .arg("--projects")
        .arg(&repo.main)
        .arg("--projects")
        .arg(home.join("absent")));
    let result = run(cli(home).args(["fleet", "--local"]));
    let data = &result["hosts"][0]["data"];
    assert_eq!(data["unavailable"].as_array().unwrap().len(), 2, "{data}");
    let repos = data["repositories"].as_array().unwrap();
    assert_eq!(repos.len(), 2, "{data}");
    let app = repos
        .iter()
        .find(|r| r["repository"] == json!(repo.main))
        .unwrap();
    assert_eq!(app["origin"], "github.com/owner/app");
    assert!(!result.to_string().contains("secret"));
    let rows = app["worktrees"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert!(
        rows.iter().any(|r| r["path"] == claim["path"]
            && r["session"] == "agent-a"
            && r["managed"] == true)
    );
    assert!(
        rows.iter()
            .any(|r| r["path"] == json!(linked) && r["managed"] == false)
    );
    assert_eq!(app["unavailable"][0]["path"], json!(missing));
    assert_eq!(app["unavailable"][0]["branch"], "gone");
    assert!(
        !result
            .to_string()
            .contains(claim["assignment"].as_str().unwrap())
    );
    let (mut server, mut call) = mcp(&repo);
    assert_eq!(
        call(3, "fleet", json!({"local":true}))["structuredContent"],
        result
    );
    drop(call);
    assert!(server.wait().unwrap().success());
}

struct FleetFixture {
    repo: Repo,
    remote: PathBuf,
    bin: PathBuf,
}

impl FleetFixture {
    fn new() -> Self {
        let repo = Repo::new();
        let home = repo.main.parent().unwrap();
        let bin = home.join("bin");
        let remote_home = home.join("other home");
        let projects = remote_home.join("team's projects");
        let remote = projects.join("renamed");
        fs::create_dir_all(&projects).unwrap();
        git(
            &repo.main,
            &["clone", "--no-local", ".", remote.to_str().unwrap()],
        );
        git(
            &repo.main,
            &["remote", "add", "origin", "git@github.com:owner/app.git"],
        );
        git(
            &remote,
            &[
                "remote",
                "set-url",
                "origin",
                "https://github.com/Owner/app",
            ],
        );
        fs::create_dir(&bin).unwrap();
        symlink(env!("CARGO_BIN_EXE_inforest"), bin.join("inforest")).unwrap();
        let ssh = bin.join("ssh");
        fs::write(
            &ssh,
            r#"#!/bin/sh
while [ "$1" != -- ]; do shift; done
echo "$2" >> "$HOME/calls"
[ "$2" = online ] || exit 255
export HOME="$HOME/other home"
exec sh -c "$3"
"#,
        )
        .unwrap();
        fs::set_permissions(ssh, fs::Permissions::from_mode(0o755)).unwrap();
        run(cli(home)
            .args(["host", "add", "local", "--projects"])
            .arg(&repo.main));
        run(cli(home)
            .args(["host", "add", "online", "--projects"])
            .arg(&projects));
        run(cli(&remote_home).args(["host", "add", "never-follow"]));
        Self { repo, remote, bin }
    }

    fn cli(&self) -> Command {
        let mut cmd = cli(self.repo.main.parent().unwrap());
        cmd.env(
            "PATH",
            format!("{}:{}", self.bin.display(), std::env::var("PATH").unwrap()),
        );
        cmd
    }

    fn inspect(&self, args: &[&str]) -> Value {
        run(self
            .cli()
            .arg("-C")
            .arg(&self.repo.main)
            .args(args)
            .arg("--all-hosts"))
    }
}

#[test]
fn inventory_batches_ssh_by_alias_without_recursing_or_losing_local_rows() {
    let fleet = FleetFixture::new();
    let home = fleet.repo.main.parent().unwrap();
    let extra = fleet.remote.with_file_name("second");
    git(home, &["init", extra.to_str().unwrap()]);
    run(fleet.cli().args(["host", "add", "offline"]));
    assert_eq!(
        run(fleet.cli().args(["fleet", "--local"]))["hosts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(!home.join("calls").exists());
    let result = run(fleet.cli().arg("fleet"));
    let hosts = result["hosts"].as_array().unwrap();
    assert_eq!(hosts.len(), 3);
    let projects = |i: usize| hosts[i]["data"]["repositories"].as_array().unwrap();
    assert_eq!(hosts[0]["host"], "local");
    assert_eq!(projects(0)[0]["origin"], "github.com/owner/app");
    assert_eq!(hosts[1]["host"], "offline");
    assert!(hosts[1]["error"].is_string());
    assert_eq!(hosts[2]["host"], "online");
    assert_eq!(projects(2).len(), 2);
    assert_eq!(projects(2)[0]["repository"], json!(fleet.remote));
    assert_eq!(projects(2)[0]["origin"], projects(0)[0]["origin"]);
    assert_eq!(
        fs::read_to_string(home.join("calls"))
            .unwrap()
            .lines()
            .count(),
        2
    );
}

#[test]
fn scoped_queries_use_live_origin_and_history_and_never_authorize_a_move() {
    let fleet = FleetFixture::new();
    let repo = &fleet.repo;
    fs::write(repo.main.join("tracked"), "only here").unwrap();
    repo.commit();
    git(&fleet.remote, &["switch", "-c", "remote-task"]);
    let report = fleet.inspect(&["list"]);
    let local = &report["hosts"][0]["data"]["worktrees"][0];
    let remote = &report["hosts"][1]["data"]["worktrees"][0];
    assert_eq!(remote["path"], json!(fleet.remote), "{report}");
    assert_eq!(remote["branch"], "remote-task");
    assert_ne!(local["head"], remote["head"]);
    let sizes = fleet.inspect(&["storage", "remote-task"]);
    assert_eq!(
        sizes["hosts"][1]["data"]["worktrees"][0]["path"],
        json!(fleet.remote)
    );
    let preview = fleet.inspect(&["optimize", "--preview", "--budget-gib", "0"]);
    assert!(
        preview["hosts"][1]["data"]["volumes"].is_object(),
        "{preview}"
    );
    let claim = repo.run(ACQUIRE);
    let rejected = fleet
        .cli()
        .arg("-C")
        .arg(&repo.main)
        .args([
            "move",
            "feature/test",
            "--host",
            "online",
            "--assignment",
            claim["assignment"].as_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("explicit repository mapping"));
    assert_eq!(repo.run(ACQUIRE)["assignment"], claim["assignment"]);
    git(
        &fleet.remote,
        &[
            "remote",
            "set-url",
            "origin",
            "git@github.com:another/app.git",
        ],
    );
    let missing = fleet.inspect(&["list"]);
    assert!(
        missing["hosts"][1]["error"]
            .as_str()
            .unwrap()
            .contains("no clone")
    );
    assert!(missing["hosts"][0]["data"].is_object());
    git(
        &fleet.remote,
        &[
            "remote",
            "set-url",
            "origin",
            "ssh://git@github.com/owner/app.git",
        ],
    );
    git(&fleet.remote, &["switch", "--orphan", "unrelated"]);
    git(
        &fleet.remote,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.org",
            "commit",
            "--allow-empty",
            "-m",
            "other history",
        ],
    );
    let unrelated = fleet.inspect(&["list"]);
    assert!(
        unrelated["hosts"][1]["error"]
            .as_str()
            .unwrap()
            .contains("matching Git history")
    );
    assert!(unrelated["hosts"][1]["data"].is_null());
}

#[test]
fn duplicate_clones_need_a_mapping_and_linked_checkouts_do_not() {
    let fleet = FleetFixture::new();
    let remote = &fleet.remote;
    git(remote, &["worktree", "add", "-b", "other", "../another"]);
    git(
        &remote.with_file_name("another"),
        &["switch", "--orphan", "orphan"],
    );
    let first = fleet.inspect(&["list"]);
    assert_eq!(
        first["hosts"][1]["data"]["worktrees"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    git(remote, &["clone", "--no-local", ".", "../duplicate"]);
    let duplicate = remote.with_file_name("duplicate");
    git(
        &duplicate,
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/owner/app.git",
        ],
    );
    let ambiguous = fleet.inspect(&["list"]);
    assert!(
        ambiguous["hosts"][1]["error"]
            .as_str()
            .unwrap()
            .contains("multiple clones")
    );
    let config = json!({"hosts":{"online":{"repository":duplicate}}});
    fs::write(
        fleet.repo.main.join(".git/infinite-forest-hosts.json"),
        config.to_string(),
    )
    .unwrap();
    let mapped = fleet.inspect(&["list"]);
    assert_eq!(mapped["hosts"].as_array().unwrap().len(), 2);
    assert_eq!(
        mapped["hosts"][1]["data"]["worktrees"][0]["path"],
        json!(duplicate)
    );
}

#[test]
fn worksets_follow_live_writers_across_different_repositories_and_hosts() {
    let fleet = FleetFixture::new();
    let repo = &fleet.repo;
    git(
        &fleet.remote,
        &[
            "remote",
            "set-url",
            "origin",
            "git@github.com:owner/backend.git",
        ],
    );
    let session = "alex's login fix";
    let acquire = |path: &Path, branch: &str| {
        run(fleet
            .cli()
            .arg("-C")
            .arg(path)
            .args(["acquire", branch, "--session", session]))
    };
    let ui = acquire(&repo.main, "ui/login");
    let backend = acquire(&fleet.remote, "api/login");
    let active = || run(fleet.cli().args(["fleet", "--session", session]));
    let rows = active();
    for (index, claim) in [ui, backend.clone()].iter().enumerate() {
        let project = &rows["hosts"][index]["data"]["repositories"][0];
        assert_eq!(project["worktrees"].as_array().unwrap().len(), 1);
        assert_eq!(project["worktrees"][0]["path"], claim["path"]);
        assert_eq!(project["worktrees"][0]["session"], session);
    }
    let scoped = run(fleet
        .cli()
        .args(["fleet", "--branch", "api/login", "--session", session]));
    assert_eq!(scoped["hosts"][0]["data"]["repositories"], json!([]));
    assert_eq!(scoped["hosts"][1], rows["hosts"][1]);
    let (mut server, mut call) = mcp(repo);
    let local = call(3, "fleet", json!({"session":session, "local":true}));
    assert_eq!(local["structuredContent"]["hosts"][0], rows["hosts"][0]);
    assert_eq!(
        call(4, "fleet", json!({"pr":"1", "branch":"main"}))["isError"],
        true
    );
    drop(call);
    assert!(server.wait().unwrap().success());
    let path = Path::new(backend["path"].as_str().unwrap());
    fs::rename(path, path.with_file_name("stale")).unwrap();
    assert_eq!(active()["hosts"][1]["data"]["repositories"], json!([]));
    let stale = run(fleet.cli().args(["fleet", "--branch", "api/login"]));
    let project = &stale["hosts"][1]["data"]["repositories"][0];
    assert_eq!(project["worktrees"], json!([]));
    assert_eq!(project["unavailable"][0]["path"], backend["path"]);
}

#[test]
fn pr_search_resolves_once_and_matches_the_head_repository_and_exact_branch() {
    let fleet = FleetFixture::new();
    let repo = &fleet.repo;
    git(&repo.main, &["switch", "-c", "fix/login"]);
    git(
        &fleet.remote,
        &["remote", "set-url", "origin", "git@github.com:fork/app.git"],
    );
    git(&fleet.remote, &["switch", "-c", "fix/login"]);
    git(
        &fleet.remote,
        &["worktree", "add", "-b", "fix/login-more", "../similar"],
    );
    let gh = fleet.bin.join("gh");
    fs::write(
        &gh,
        r#"#!/bin/sh
echo "$*" >> "$HOME/gh-calls"
[ "$*" = "api --hostname github.com repos/owner/app/pulls/7" ] || exit 1
echo '{"head":{"ref":"fix/login","repo":{"full_name":"Fork/App"}}}'
"#,
    )
    .unwrap();
    fs::set_permissions(gh, fs::Permissions::from_mode(0o755)).unwrap();
    let same_branch = run(fleet.cli().args(["fleet", "--branch", "fix/login"]));
    assert_eq!(
        same_branch["hosts"][0]["data"]["repositories"][0]["origin"],
        "github.com/owner/app"
    );
    for pr in ["7", "owner/app#7", "https://github.com/owner/app/pull/7"] {
        let result = run(fleet
            .cli()
            .arg("-C")
            .arg(&repo.main)
            .args(["fleet", "--pr", pr]));
        assert_eq!(result["hosts"][0]["data"]["repositories"], json!([]));
        assert_eq!(result["hosts"][1], same_branch["hosts"][1]);
        let project = &result["hosts"][1]["data"]["repositories"][0];
        assert_eq!(project["origin"], "github.com/fork/app");
        assert_eq!(project["worktrees"].as_array().unwrap().len(), 1);
        assert_eq!(project["worktrees"][0]["branch"], "fix/login");
    }
    for invalid in [
        "owner/app#0",
        "https://other.example/owner/app/pull/7",
        "../app#7",
    ] {
        assert!(
            !fleet
                .cli()
                .args(["fleet", "--pr", invalid])
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    let home = repo.main.parent().unwrap();
    assert_eq!(
        fs::read_to_string(home.join("gh-calls"))
            .unwrap()
            .lines()
            .count(),
        3
    );
    assert!(!home.join("other home/gh-calls").exists());
}
