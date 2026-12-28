"""Drive Codex hook events against real local assignments and MCP over stdio."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile


def exercise(home):
    repo = home / "main repo"
    repo.mkdir()
    env = {"HOME": str(home), "PATH": os.environ["PATH"], "GIT_CONFIG_NOSYSTEM": "1"}
    script = Path("integrations/codex/inforest.py").resolve()

    def run(*args, cwd=repo, **kwargs):
        return subprocess.check_output(args, cwd=cwd, env=env, text=True, **kwargs)

    def hook(kind, thread="one", cwd=repo, **fields):
        event = dict(session_id=thread, cwd=str(cwd), hook_event_name=kind, **fields)
        return json.loads(run(sys.executable, script, input=json.dumps(event), cwd=cwd) or "null")

    def forest(*args):
        return json.loads(run("inforest", "--json", *args))

    run("git", "init", "-b", "main")
    run("git", "-c", "user.name=Test", "-c", "user.email=test@example.org", "commit", "--allow-empty", "-m", "base")
    assert "codex:one" in hook("SessionStart")["hookSpecificOutput"]["additionalContext"]
    assert len(forest("list")["worktrees"]) == 1
    with subprocess.Popen(
        ["inforest", "mcp"], cwd=repo, env=env,
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
    ) as server:
        def send(method, params, index=None):
            request = {"jsonrpc": "2.0", "method": method, "params": params}
            if index:
                request["id"] = index
            print(json.dumps(request), file=server.stdin, flush=True)
            if index:
                return json.loads(server.stdout.readline())["result"]

        send("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                            "clientInfo": {"name": "test", "version": "1"}}, 1)
        send("notifications/initialized", {})
        args = {"branch": "task", "session": "codex:one"}
        result = send("tools/call", {"name": "acquire", "arguments": args}, 2)
        hook("PostToolUse", tool_name="mcp__inforest__acquire", tool_input=args, tool_response=result)
        server.stdin.close()

    path = Path(result["structuredContent"]["path"])
    (path / "untracked").write_text("keep")
    assert not (repo / "untracked").exists()
    assert not hook("SessionStart", thread="two", cwd=path)["continue"]
    hook("SessionEnd", thread="two", cwd=path)
    assert forest("list")["worktrees"][1]["session"] == "codex:one"
    hook("SessionEnd")
    assert forest("list")["worktrees"][1]["session"] is None
    hook("SessionStart", cwd=path)
    hook("SessionStart", cwd=path, source="compact")
    original = forest("acquire", "task", "--session", "codex:one")
    forest("release", original["assignment"])
    replacement = forest("acquire", "task", "--session", "codex:two")
    hook("SessionEnd", cwd=path)
    assert forest("acquire", "task", "--session", "codex:two")["assignment"] == replacement["assignment"]
    assert (path / "untracked").read_text() == "keep"


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        exercise(Path(tmp).resolve())
