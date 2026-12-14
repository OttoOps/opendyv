#!/usr/bin/env python3
"""Return 0 iff the git diff from <base> to HEAD is strictly a workspace version bump.

Fail-closed: returns 1 on any unexpected file, dependency change, lockfile drift,
symlink, invalid semver, or git/TOML error.
"""

from __future__ import annotations

import os
import re
import subprocess
import sys
import tomllib
from pathlib import Path
from typing import Any

SEMVER_RE = re.compile(
    r"^(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)"
    r"(?:-(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*)"
    r"(?:\.(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*))*)?"
    r"(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$"
)

ALLOWED_STATUSES: dict[str, set[str]] = {
    "Cargo.toml": {"M"},
    "Cargo.lock": {"M"},
    "CHANGELOG.md": {"A", "M"},
}


def git_output(args: list[str], cwd: Path) -> bytes:
    proc = subprocess.run(
        ["git", *args],
        cwd=cwd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
    )
    if proc.returncode != 0:
        err = proc.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"git {' '.join(args)} failed: {err}")
    return proc.stdout


def parse_toml(raw: bytes, label: str) -> dict[str, Any]:
    try:
        data = tomllib.loads(raw.decode("utf-8"))
    except Exception as exc:
        raise RuntimeError(f"failed to parse {label}: {exc}") from exc
    if not isinstance(data, dict):
        raise RuntimeError(f"{label} did not parse to a TOML table")
    return data


def find_local_packages(lock: dict[str, Any], label: str) -> dict[str, dict[str, Any]]:
    packages = lock.get("package")
    if not isinstance(packages, list):
        raise RuntimeError(f"{label} has no [[package]] list")
    local: dict[str, dict[str, Any]] = {}
    for pkg in packages:
        if isinstance(pkg, dict) and "source" not in pkg:
            name = pkg.get("name")
            if not isinstance(name, str) or not name:
                raise RuntimeError(f"{label} has a local package without a string name")
            if name in local:
                raise RuntimeError(f"{label} has duplicate local package {name!r}")
            local[name] = pkg
    if not local:
        raise RuntimeError(f"{label} has no local workspace packages")
    return local


def check_release_bump(base: str, head: str = "HEAD", repo: Path | None = None) -> tuple[bool, str]:
    cwd = repo if repo is not None else Path.cwd()
    raw_diff = git_output(["diff", "--name-status", "--no-renames", base, head], cwd)
    lines = [line for line in raw_diff.decode("utf-8").splitlines() if line]
    if not lines:
        return False, "empty diff"

    seen: dict[str, str] = {}
    for line in lines:
        parts = line.split("\t")
        if len(parts) != 2:
            return False, f"unexpected diff status line: {line!r}"
        status, path = parts
        allowed = ALLOWED_STATUSES.get(path)
        if allowed is None:
            return False, f"touches non-release path {path}"
        if status not in allowed:
            return False, f"unexpected status {status} for {path}"
        seen[path] = status

    if "Cargo.toml" not in seen or "Cargo.lock" not in seen:
        return False, "diff must update both Cargo.toml and Cargo.lock"

    # Reject symlinks / non-regular files in the target tree (mode 100644 / 100755).
    for path in seen:
        raw_tree = git_output(["ls-tree", head, "--", path], cwd).decode("utf-8").strip()
        if not raw_tree:
            return False, f"{path} missing from {head}"
        mode = raw_tree.split()[0]
        if mode not in {"100644", "100755"}:
            return False, f"{path} has non-regular git mode {mode}"
        if head == "HEAD" and os.path.islink(cwd / path):
            return False, f"{path} is a symlink in working tree"

    base_toml = parse_toml(git_output(["show", f"{base}:Cargo.toml"], cwd), f"{base}:Cargo.toml")
    head_toml = parse_toml(git_output(["show", f"{head}:Cargo.toml"], cwd), f"{head}:Cargo.toml")

    base_ws = base_toml.get("workspace")
    head_ws = head_toml.get("workspace")
    if not isinstance(base_ws, dict) or not isinstance(head_ws, dict):
        return False, "Cargo.toml missing [workspace] table"

    base_pkg_tbl = base_ws.get("package")
    head_pkg_tbl = head_ws.get("package")
    if not isinstance(base_pkg_tbl, dict) or not isinstance(head_pkg_tbl, dict):
        return False, "Cargo.toml missing [workspace.package] table"

    old_version = base_pkg_tbl.get("version")
    new_version = head_pkg_tbl.get("version")
    if not isinstance(old_version, str) or not isinstance(new_version, str):
        return False, "Cargo.toml missing string workspace.package.version"
    if old_version == new_version:
        return False, f"workspace.package.version unchanged ({old_version})"
    if not SEMVER_RE.match(new_version):
        return False, f"new version {new_version!r} is not valid semver"

    base_pkg_tbl["version"] = new_version
    if base_toml != head_toml:
        return False, "Cargo.toml changed fields other than workspace.package.version"

    base_lock = parse_toml(git_output(["show", f"{base}:Cargo.lock"], cwd), f"{base}:Cargo.lock")
    head_lock = parse_toml(git_output(["show", f"{head}:Cargo.lock"], cwd), f"{head}:Cargo.lock")

    base_local = find_local_packages(base_lock, f"{base}:Cargo.lock")
    head_local = find_local_packages(head_lock, f"{head}:Cargo.lock")
    if set(base_local) != set(head_local):
        return False, "Cargo.lock local package set changed"

    for name, base_pkg in base_local.items():
        head_pkg = head_local[name]
        if base_pkg.get("version") != old_version:
            return False, (
                f"base Cargo.lock version for {name} ({base_pkg.get('version')!r}) != Cargo.toml {old_version!r}"
            )
        if head_pkg.get("version") != new_version:
            return False, (
                f"head Cargo.lock version for {name} ({head_pkg.get('version')!r}) != Cargo.toml {new_version!r}"
            )
        base_pkg["version"] = new_version

    if base_lock != head_lock:
        return False, "Cargo.lock changed entries other than local workspace package versions"

    return True, f"pure release version bump: workspace {old_version} -> {new_version}"


def main(argv: list[str]) -> int:
    if len(argv) not in {2, 3}:
        print("usage: is_release_bump.py <base-rev> [head-rev]", file=sys.stderr)
        return 1
    base = argv[1]
    head = argv[2] if len(argv) == 3 else "HEAD"
    try:
        ok, reason = check_release_bump(base, head)
    except Exception as exc:
        print(f"not a pure release bump: {exc}", file=sys.stderr)
        return 1
    print(reason)
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
