"""Exercise the actual Windows ZIP using the updater's archive layout."""

import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path
from zipfile import ZipFile


def run(exe: Path, *args: str) -> str:
    return subprocess.run(
        [str(exe), *args],
        cwd=exe.parent,
        env={
            **os.environ,
            "OPENDYV_ACCESS_TOKEN": "synthetic-release-check",
            "OPENDYV_ACCOUNT_ID": "synthetic",
        },
        check=True,
        stdout=subprocess.PIPE,
        encoding="utf-8",
        timeout=30,
    ).stdout.strip()


def check(version: str) -> None:
    stem = f"opendyv-{version}-x86_64-pc-windows-msvc"
    member = f"{stem}/opendyv.exe"
    with (
        ZipFile(Path("dist") / f"{stem}.zip") as archive,
        tempfile.TemporaryDirectory() as tmp,
    ):
        if archive.namelist().count(member) != 1 or archive.testzip() is not None:
            raise RuntimeError("Invalid Windows archive or missing executable")
        exe = Path(archive.extract(member, tmp))
        if run(exe, "--version") != f"opendyv {version}":
            raise RuntimeError("Packaged version mismatch")
        platform = json.loads(run(exe, "doctor", "--json"))["platform"]
        if (
            platform["display_server"],
            platform["display_coordinate_space"],
            platform["input_backend"],
        ) != ("windows", "physical", "enigo"):
            raise RuntimeError("Unexpected Windows desktop backend")
        result = json.loads(run(exe, "exec", "move 10,10", "--dry-run"))
        if not result["ok"] or result["output"] != "dry-run":
            raise RuntimeError("Packaged dry run failed")


if __name__ == "__main__":
    check(sys.argv[1])
