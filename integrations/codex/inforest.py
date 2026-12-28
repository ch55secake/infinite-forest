"""Local Codex command hooks. Store only receipts that belong to this thread."""

import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
from uuid import UUID


def forest(cwd, *args):
    output = subprocess.check_output(
        ["inforest", "-C", cwd, "--json", *args], stderr=subprocess.PIPE
    )
    return json.loads(output)


def remember(state, claim):
    token = str(UUID(claim["assignment"]))
    state.mkdir(mode=0o700, parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=state, mode="w", delete=False) as file:
        json.dump({"path": claim["path"], "branch": claim["branch"]}, file)
    os.replace(file.name, state / f"{token}.json")


def finish(state):
    for receipt in state.glob("*.json"):
        token = str(UUID(receipt.stem))
        path = json.loads(receipt.read_text())["path"]
        try:
            # Never reacquire a branch at shutdown. A delayed event must not
            # release the next writer, even if it used the same session name.
            forest(path, "release", token)
        except subprocess.CalledProcessError:
            print(f"inforest: could not release {token}; inspect with inforest list", file=sys.stderr)
            continue
        receipt.unlink(missing_ok=True)


def start(cwd, session, state):
    root = subprocess.run(
        ["git", "-C", cwd, "rev-parse", "--show-toplevel"],
        text=True, capture_output=True,
    )
    if root.returncode:
        return
    path = Path(root.stdout.rstrip("\n")).resolve()
    if (path / ".git").is_file():
        trees = forest(path, "list")["worktrees"]
        tree = next((t for t in trees if t["path"] == str(path)), None)
        if tree and tree["managed"]:
            if tree["locked"] or tree.get("pooled"):
                return stop("This checkout is locked or reserved for prewarming.")
            if tree["session"] and tree["session"] != session:
                if (tree["session"] == os.getenv("FOREST_SESSION")
                        and os.getenv("FOREST_ASSIGNMENT")):
                    return context("The launcher owns this Infinite Forest checkout. Work here; leave release to it.")
                return stop("This Infinite Forest checkout belongs to another session.")
            if not tree["session"]:
                try:
                    claim = forest(path, "acquire", tree["branch"], "--session", session)
                except subprocess.CalledProcessError:
                    return stop("Could not reserve this checkout. Check inforest list before editing.")
                if claim["path"] != str(path):
                    forest(claim["path"], "release", claim["assignment"])
                    return stop("The linked checkout moved. Inspect it before continuing.")
                remember(state, claim)
            return context(f"This managed checkout is assigned to {session}. Work here; keep the assignment until session end.")
    context(f"For isolated work, use the inforest skill and acquire with session {session}. Use the returned path for every operation.")


def context(message):
    print(json.dumps({"hookSpecificOutput": {
        "hookEventName": "SessionStart", "additionalContext": message,
    }}))


def stop(message):
    print(json.dumps({"continue": False, "stopReason": message}))


def handle(event):
    thread = event["session_id"]
    if not re.fullmatch(r"[a-zA-Z0-9_-]+", thread):
        raise ValueError("invalid Codex thread ID")
    state = Path.home() / ".forest/codex" / thread
    session = f"codex:{thread}"
    kind = event["hook_event_name"]
    if kind == "SessionStart":
        start(event["cwd"], session, state)
    elif kind == "SessionEnd":
        finish(state)
    elif kind == "PostToolUse":
        args = event["tool_input"]
        result = event["tool_response"]
        claim = result.get("structuredContent")
        if result.get("isError") or not claim:
            return
        if event["tool_name"] == "mcp__inforest__release":
            token = str(UUID(args["assignment"]))
            (state / f"{token}.json").unlink(missing_ok=True)
        elif (event["tool_name"] == "mcp__inforest__acquire"
              and args.get("session") == session and claim.get("branch") == args["branch"]):
            remember(state, claim)


if __name__ == "__main__":
    handle(json.load(sys.stdin))
