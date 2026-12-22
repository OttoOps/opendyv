#!/usr/bin/env python3
"""Build a release before its tag, and find that build when the tag arrives.

`plan` runs on a push to main, after release-plz has refreshed the release
pull request. It prints the release commit to build when that commit is this
push plus a version bump and nothing else. It prints nothing when main has
moved past this push.

`find` runs on the tag. It prints the release-plz run on main that built the
tagged tree, waiting for one whose build jobs are queued or running. It prints nothing when
the tag has to build for itself.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import time
import tomllib
from datetime import datetime, timedelta, timezone
from typing import Any

from is_release_bump import check_release_bump
from release_targets import TARGETS, archive, matrix

WORKFLOW = "release-plz.yml"
BUILD_JOBS = "release build"
WAIT_SECONDS = 25 * 60
POLL_SECONDS = 15
API_TRIES = 5
API_SECONDS = 60
SHELF_LIFE = timedelta(hours=1)
LOST = {"action_required", "cancelled", "failure", "skipped", "startup_failure", "timed_out"}


def say(line: str) -> None:
    print(line, file=sys.stderr, flush=True)


def git(*args: str) -> str:
    return subprocess.check_output(["git", *args], text=True).strip()


def api(path: str) -> Any:
    for left in reversed(range(API_TRIES)):
        try:
            proc = subprocess.run(
                ["gh", "api", path], capture_output=True, text=True, check=False, timeout=API_SECONDS
            )
            if proc.returncode == 0:
                return json.loads(proc.stdout)
            say(f"gh api {path}: {proc.stderr.strip()}")
        except subprocess.TimeoutExpired:
            say(f"gh api {path}: no answer in {API_SECONDS} s")
        if left:
            time.sleep(POLL_SECONDS)
    raise RuntimeError(f"gh api {path} failed {API_TRIES} times")


def version_at(commit: str) -> str:
    return str(tomllib.loads(git("show", f"{commit}:Cargo.toml"))["workspace"]["package"]["version"])


def plan() -> dict[str, str]:
    push = git("rev-parse", "HEAD")
    nothing = {"targets": json.dumps(matrix(version_at(push)))}
    if git("ls-remote", "origin", "refs/heads/main").split()[:1] != [push]:
        say(f"main has moved past {push}")
        return {}
    for line in git("ls-remote", "origin", "refs/heads/release-plz-*").splitlines():
        commit, ref = line.split()
        try:
            git("fetch", "--quiet", "--no-tags", "--depth=2", "origin", commit)
        except subprocess.CalledProcessError:
            say(f"{ref} moved off {commit}")
            continue
        if git("show", "-s", "--format=%P", commit) != push:
            say(f"{ref} is not one commit on top of {push}")
            continue
        bump, reason = check_release_bump(push, commit)
        if not bump:
            say(f"{ref} is more than a version bump: {reason}")
            continue
        version = version_at(commit)
        return {
            "ref": commit,
            "tree": git("rev-parse", f"{commit}^{{tree}}"),
            "version": version,
            "targets": json.dumps(matrix(version)),
        }
    return nothing


def find() -> dict[str, str]:
    repo = f"repos/{os.environ['GITHUB_REPOSITORY']}/actions"
    parent = git("rev-parse", "HEAD^")
    marker = f"release-tree-{git('rev-parse', 'HEAD^{tree}')}"
    archives = {archive(version_at("HEAD"), row["target"]) for row in TARGETS}
    deadline = time.monotonic() + WAIT_SECONDS
    while True:
        query = f"branch=main&event=push&head_sha={parent}&per_page=1"
        runs = api(f"{repo}/workflows/{WORKFLOW}/runs?{query}")["workflow_runs"]
        if not runs:
            say(f"{WORKFLOW} has no run for {parent}")
            return {}
        run = runs[0]
        artifacts = api(f"{repo}/runs/{run['id']}/artifacts?per_page=100")["artifacts"]
        soon = datetime.now(timezone.utc) + SHELF_LIFE
        held = {
            a["name"]
            for a in artifacts
            if not a["expired"] and datetime.fromisoformat(a["expires_at"].replace("Z", "+00:00")) > soon
        }
        if marker in held:
            if gone := sorted(archives - held):
                say(f"{run['html_url']} built this tree but no longer holds {', '.join(gone)}")
                return {}
            say(f"{run['html_url']} built this tree")
            return {"run": str(run["id"])}
        jobs = api(f"{repo}/runs/{run['id']}/jobs?per_page=100")["jobs"]
        builds = [job for job in jobs if job["name"].startswith(BUILD_JOBS)]
        lost = [job["name"] for job in builds if job["conclusion"] in LOST]
        if run["status"] == "completed" or lost or not builds:
            say(f"{run['html_url']} is not building this tree {lost or ''}".rstrip())
            return {}
        if time.monotonic() >= deadline:
            say(f"{run['html_url']} is still building after {WAIT_SECONDS} s")
            return {}
        say(f"waiting for {run['html_url']}")
        time.sleep(POLL_SECONDS)


if __name__ == "__main__":
    if sys.argv[1:] == ["plan"]:
        out = plan()
    elif sys.argv[1:] == ["find"]:
        try:
            out = find()
        except (RuntimeError, subprocess.CalledProcessError) as error:
            say(f"{error}; building this release here")
            out = {}
    else:
        raise SystemExit("usage: release_ahead.py plan|find")
    for key, value in out.items():
        print(f"{key}={value}")
