#!/usr/bin/env python3
"""Print the targets a release run builds and the artifact that holds each.

To stop shipping a target, delete its line from TARGETS.
"""

from __future__ import annotations

import json
import os
import sys

from macos_scope import needs_macos

TARGETS = [
    {"target": "x86_64-unknown-linux-gnu", "os": "ubuntu-24.04"},
    {"target": "x86_64-pc-windows-msvc", "os": "windows-latest"},
    {"target": "aarch64-apple-darwin", "os": "macos-15"},
    {"target": "x86_64-apple-darwin", "os": "macos-15"},
]


def archive(version: str, target: str) -> str:
    return f"opendyv-{version}-{target}"


def matrix(
    version: str, *, tag: bool = False, sign_windows: bool = False, macos: bool = True
) -> list[dict[str, str]]:
    rows = []
    for row in TARGETS:
        apple = row["target"].endswith("-apple-darwin")
        if apple and not macos:
            continue
        artifact = archive(version, row["target"])
        if apple and tag:
            artifact = f"unsigned-{artifact}"
        elif "-windows-" in row["target"] and sign_windows:
            artifact = "unsigned-windows"
        rows.append({**row, "artifact": artifact})
    return rows


if __name__ == "__main__":
    base = os.environ.get("BASE", "")
    macos = True
    if os.environ["GITHUB_EVENT_NAME"] == "pull_request" and base:
        macos, reasons = needs_macos(base)
        for reason in reasons:
            print(reason, file=sys.stderr)
    rows = matrix(
        os.environ["VERSION"],
        tag=os.environ["GITHUB_REF"].startswith("refs/tags/v"),
        sign_windows=os.environ["SIGN"] == "true",
        macos=macos,
    )
    print(f"targets={json.dumps(rows)}")
