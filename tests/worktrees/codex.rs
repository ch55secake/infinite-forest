use super::*;

fn hook(repo: &Repo, mut event: Value) -> Value {
    let mut process = repo
        .cli(&repo.main)
        .arg("codex-hook")
        .env("HOME", repo.main.parent().unwrap())
        .env_remove("FOREST_SESSION")
        .env_remove("FOREST_ASSIGNMENT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    event["session_id"] = json!("one");
    writeln!(process.stdin.take().unwrap(), "{event}").unwrap();
    let output = success(process.wait_with_output().unwrap());
    if output.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&output).unwrap()
    }
}

#[test]
fn thread_releases_its_mcp_assignments_and_keeps_the_files() {
    let repo = Repo::new();
    let start = hook(
        &repo,
        json!({"hook_event_name":"SessionStart","cwd":repo.main}),
    );
    assert!(
        start["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .contains("codex:one")
    );
    let (mut server, mut call) = mcp(&repo);
    let mut tool = |id, name: &str, input: Value| {
        let response = call(id, name, input.clone());
        hook(
            &repo,
            json!({
                "hook_event_name":"PostToolUse", "tool_name":format!("mcp__inforest__{name}"),
                "tool_input":input, "tool_response":response
            }),
        );
        response["structuredContent"].clone()
    };
    let claim = tool(3, "acquire", json!({"session":"codex:one","branch":"task"}));
    let file = Path::new(claim["path"].as_str().unwrap()).join("untracked");
    fs::write(&file, "keep").unwrap();
    let other = tool(
        4,
        "acquire",
        json!({"session":"codex:two","branch":"other"}),
    );
    let early = tool(
        5,
        "acquire",
        json!({"session":"codex:one","branch":"early"}),
    );
    tool(6, "release", json!({"assignment":early["assignment"]}));
    drop(call);
    assert!(server.wait().unwrap().success());
    let receipts = repo.main.parent().unwrap().join(".forest/codex/one");
    assert_eq!(fs::read_dir(&receipts).unwrap().count(), 1);
    hook(&repo, json!({"hook_event_name":"SessionEnd"}));
    assert_eq!(fs::read_dir(receipts).unwrap().count(), 0);
    repo.reject(&["recover", "task", "--session", "codex:one"]);
    assert_eq!(
        repo.run(&["recover", "other", "--session", "codex:two"])["assignment"],
        other["assignment"]
    );
    assert_eq!(fs::read(file).unwrap(), b"keep");
}

#[test]
fn start_only_reserves_idle_managed_checkouts_and_end_checks_the_saved_id() {
    let repo = Repo::new();
    let start = |path: &Value| hook(&repo, json!({"hook_event_name":"SessionStart","cwd":path}));
    let pool = repo.run(&["prewarm", "--count", "1"]);
    assert_eq!(start(&pool["ready"][0])["continue"], false);
    let original = repo.run(ACQUIRE);
    let path = &original["path"];
    assert_eq!(start(path)["continue"], false);
    repo.run(&["release", original["assignment"].as_str().unwrap()]);
    start(path);
    let recover = ["recover", "feature/test", "--session", "codex:one"];
    let token = repo.run(&recover);
    start(path);
    assert_eq!(repo.run(&recover), token);
    assert_eq!(repo.run(&["stats"])["codex"]["assignments"], 1);
    repo.run(&["release", token["assignment"].as_str().unwrap()]);
    let next = repo.run(&["acquire", "feature/test", "--session", "codex:one"]);
    hook(&repo, json!({"hook_event_name":"SessionEnd"}));
    assert_eq!(repo.run(&recover)["assignment"], next["assignment"]);
}
