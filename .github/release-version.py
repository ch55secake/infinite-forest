"""Select one stable version per merge. Stdin lists published GitHub tags.

Cargo sets the initial version and can request a larger bump. Otherwise
advance the patch. Reuse a tag left by an interrupted publish on this commit.
"""

import re
import subprocess
import sys
import tomllib


def stable(version):
    return re.fullmatch(r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}", version)


def versions(filter_name):
    tags = subprocess.check_output(
        ["git", "tag", filter_name, "HEAD", "--list", "v*"], text=True
    )
    return {tag[1:] for tag in tags.splitlines() if stable(tag[1:])}


def next_version():
    with open("Cargo.toml", "rb") as manifest:
        floor = tomllib.load(manifest)["package"]["version"]
    if not stable(floor):
        sys.exit(f"Expected a stable Cargo version, got {floor}")
    latest = max(
        (tuple(map(int, v.split("."))) for v in versions("--merged")), default=None
    )
    if latest is None or tuple(map(int, floor.split("."))) > latest:
        return floor
    major, minor, patch = latest
    return f"{major}.{minor}.{patch + 1}"


published = set(sys.stdin.read().splitlines())
existing = versions("--points-at")
if len(existing) > 1:
    sys.exit(f"Multiple stable tags on this commit: {sorted(existing)}")
if existing:
    version = existing.pop()
    if f"v{version}" in published:
        print(f"v{version} already published; skipping", file=sys.stderr)
        sys.exit(0)
else:
    version = next_version()
    if f"v{version}" in published:
        sys.exit(f"Published release v{version} has no matching reachable tag")
print(f"version={version}")
