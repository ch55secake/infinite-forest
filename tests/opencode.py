"""Exercise the installed OpenCode v2 server and inforest without a model."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile


def exercise(home):
    repo = home / "main repo"
    env = {
        "HOME": str(home),
        "PATH": os.environ["PATH"],
        "XDG_CONFIG_HOME": str(home / "config"),
        "XDG_DATA_HOME": str(home / "data"),
        "XDG_CACHE_HOME": str(home / "cache"),
        "XDG_STATE_HOME": str(home / "state"),
        "GIT_CONFIG_NOSYSTEM": "1",
    }
    plugins = home / "config/opencode/plugins"
    plugins.mkdir(parents=True)
    shutil.copy("integrations/opencode/inforest.js", plugins)
    repo.mkdir()

    def run(*args):
        return subprocess.check_output(args, env=env, cwd=repo, text=True, timeout=25).strip()

    run("git", "init", "-b", "main")
    for value in ["base", "next"]:
        (repo / "tracked").write_text(value)
        run("git", "add", "tracked")
        run("git", "-c", "user.name=Test", "-c", "user.email=test@example.org", "commit", "-m", value)
    print(run("opencode", "--version"), run("inforest", "--version"))

    def request(method, route, **params):
        data = ["--data", json.dumps(params)] if params else []
        return json.loads(run("opencode", "api", "--standalone", method, f"/api/{route}", *data) or "null")

    project = request("GET", "location")["project"]["id"]
    path = request("POST", "worktree", projectID=project, name="sample", branch="HEAD~1")["directory"]
    tree = Path(path)
    assert tree.is_relative_to(home / ".forest/worktrees"), path
    assert (tree / "tracked").read_text() == "base"
    assert run("git", "-C", path, "branch", "--show-current").startswith("opencode/sample-")
    session = request("POST", "session", location={"directory": path})["data"]["id"]
    request("POST", f"session/{session}/prompt", text="Check this checkout", resume=False)
    owners = list((home / ".forest/opencode").iterdir())
    assert len(owners) == 1 and os.readlink(owners[0]) == session, owners
    other = request("POST", "session", location={"directory": path})["data"]["id"]
    try:
        request("POST", f"session/{other}/prompt", text="Competing writer", resume=False)
    except subprocess.CalledProcessError:
        assert os.readlink(owners[0]) == session
    else:
        raise AssertionError("competing session admitted")
    request("POST", f"session/{session}/prompt", text="Reconnect", resume=False)
    request("POST", f"session/{session}/shell", command="pwd -P > actual")
    assert (tree / "actual").read_text().strip() == path
    request("DELETE", "worktree", projectID=project, directory=path, force=False)
    assert (tree / "actual").is_file()
    assert not json.loads(run("inforest", "--json", "list"))["worktrees"][1]["session"]

    stale = request("POST", "worktree", projectID=project, name="sample")["directory"]
    branch = run("git", "-C", stale, "branch", "--show-current")
    writer = next(t for t in json.loads(run("inforest", "--json", "list"))["worktrees"] if t["path"] == stale)
    old = json.loads(run("inforest", "--json", "acquire", branch, "--session", writer["session"], "--base", "HEAD"))
    run("inforest", "--json", "release", old["assignment"])
    new = json.loads(run("inforest", "--json", "acquire", branch, "--session", "replacement"))
    try:
        request("DELETE", "worktree", projectID=project, directory=stale, force=True)
    except subprocess.CalledProcessError:
        assert json.loads(run("inforest", "--json", "acquire", branch, "--session", "replacement"))["assignment"] == new["assignment"]
    else:
        raise AssertionError("removed the replacement writer")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        exercise(Path(tmp).resolve())
