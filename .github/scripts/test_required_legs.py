from __future__ import annotations

import contextlib
import io
import json
import os
import re
import subprocess
import sys
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

import release_ahead
import required_legs

CI = Path(__file__).resolve().parents[1] / "workflows" / "ci.yml"
LEGS = [
    "check (ubuntu-latest)",
    "check (windows-latest)",
    "check (macos-15)",
    "release build (ubuntu-latest)",
    "release build (windows-latest)",
    "lab smoke X11 (ubuntu-latest)",
    "lab smoke Wayland (ubuntu-latest)",
    "window geometry proofs",
]
GNOME = "lab smoke GNOME (ubuntu-latest)"
HTTP_502 = subprocess.CompletedProcess(["gh"], 1, "", "HTTP 502")


def matrix(*systems: str) -> str:
    return json.dumps([{"os": system, "target": "t"} for system in systems])


PLAN = {
    "CODE": "true",
    "PROOFS": "true",
    "PLATFORMS": matrix("ubuntu-latest", "windows-latest", "macos-15"),
    "RELEASE_BUILDS": matrix("ubuntu-latest", "windows-latest"),
    "LAB_SESSIONS": '["X11", "Wayland"]',
    "GITHUB_REPOSITORY": "o/r",
    "GITHUB_RUN_ID": "7",
    "GITHUB_RUN_ATTEMPT": "2",
}


def job(name: str, conclusion: str | None = "success", status: str = "completed") -> dict[str, str | None]:
    return {"name": name, "status": status, "conclusion": conclusion}


def run_jobs(**changed: dict[str, str | None] | None) -> list[dict[str, str | None]]:
    others = [job("changes"), job("candidate-image", "skipped"), job(GNOME), job("check", None, "in_progress")]
    legs = [changed.get(leg, job(leg)) for leg in LEGS]
    return others + [leg for leg in legs if leg is not None]


class TestRequiredLegs(unittest.TestCase):
    def judge(self, *reads: object, **plan: str) -> int:
        """Answer each API call with the next read, and repeat the last one."""
        left = list(reads)
        self.paths: list[str] = []
        self.sleeps: list[float] = []

        def gh(argv: list[str], **_: object) -> subprocess.CompletedProcess[str]:
            self.paths.append(argv[-1])
            read = left.pop(0) if len(left) > 1 else left[0]
            if isinstance(read, Exception):
                raise read
            if isinstance(read, subprocess.CompletedProcess):
                return read
            assert isinstance(read, list)
            page = int(argv[-1].rpartition("&page=")[2])
            size = required_legs.PER_PAGE
            body = {"total_count": len(read), "jobs": read[(page - 1) * size : page * size]}
            return subprocess.CompletedProcess(argv, 0, json.dumps(body), "")

        out = io.StringIO()
        with (
            mock.patch.object(release_ahead.subprocess, "run", gh),
            mock.patch.object(release_ahead.time, "sleep", self.sleeps.append),
            mock.patch.dict(os.environ, {**PLAN, **plan}),
            contextlib.redirect_stdout(out),
            contextlib.redirect_stderr(io.StringIO()),
        ):
            code = required_legs.main()
        self.errors = out.getvalue()
        return code

    def test_passes_when_every_planned_leg_succeeded(self) -> None:
        self.assertEqual(self.judge(run_jobs()), 0)
        self.assertEqual(self.paths, ["repos/o/r/actions/runs/7/attempts/2/jobs?per_page=100&page=1"])

    def test_a_leg_that_ended_without_success_fails_at_once(self) -> None:
        for leg in LEGS:
            for conclusion in ("cancelled", "skipped", "failure", "timed_out"):
                with self.subTest(leg=leg, conclusion=conclusion):
                    self.assertEqual(self.judge(run_jobs(**{leg: job(leg, conclusion)})), 1)
                    self.assertEqual(self.errors, f"::error::{leg} did not succeed: {conclusion}\n")
                    self.assertEqual(self.sleeps, [])

    def test_a_leg_that_never_ran_fails(self) -> None:
        for leg in LEGS:
            for state, listed in {"missing": None, "queued": job(leg, None, "queued")}.items():
                with self.subTest(leg=leg, state=state):
                    self.assertEqual(self.judge(run_jobs(**{leg: listed})), 1)
                    self.assertEqual(self.errors, f"::error::{leg} did not succeed: {state}\n")
                    self.assertEqual(len(self.paths), required_legs.READS)

    def test_a_matrix_listed_under_its_unexpanded_name_fails(self) -> None:
        jobs = [entry for entry in run_jobs() if not str(entry["name"]).startswith("check (")]
        self.assertEqual(self.judge([*jobs, job("check (${{ matrix.os }})", "skipped")]), 1)
        self.assertIn("check (macos-15) did not succeed: missing", self.errors)

    def test_waits_for_legs_a_rerun_has_not_listed_yet(self) -> None:
        late = "check (windows-latest)"
        unlisted, unfinished = run_jobs(**{late: None}), run_jobs(**{late: job(late, None, "in_progress")})
        self.assertEqual(self.judge(unlisted, unfinished, run_jobs()), 0)
        self.assertEqual(self.sleeps, [required_legs.READ_SECONDS] * 2)

    def test_gnome_is_never_judged(self) -> None:
        rest = [entry for entry in run_jobs() if entry["name"] != GNOME]
        for gnome in ([], [job(GNOME, "failure")], [job(GNOME, "cancelled")], [job(GNOME, None, "in_progress")]):
            with self.subTest(gnome=gnome):
                self.assertEqual(self.judge(rest + gnome), 0)

    def test_only_planned_legs_are_judged(self) -> None:
        jobs = run_jobs(**{"check (macos-15)": None, "window geometry proofs": job("window geometry proofs", "skipped")})
        self.assertEqual(self.judge(jobs, PLATFORMS=matrix("ubuntu-latest", "windows-latest"), PROOFS="false"), 0)

    def test_a_docs_only_change_passes_without_the_api(self) -> None:
        self.assertEqual(self.judge(HTTP_502, CODE="false", PROOFS="false"), 0)
        self.assertEqual(self.paths, [])

    def test_reads_every_page(self) -> None:
        filler = [job(f"other {n}") for n in range(required_legs.PER_PAGE)]
        self.assertEqual(self.judge(filler + run_jobs()), 0)
        self.assertEqual([path.rpartition("&")[2] for path in self.paths], ["page=1", "page=2"])
        self.assertEqual(self.judge(filler + run_jobs(**{LEGS[0]: job(LEGS[0], "cancelled")})), 1)

    def test_recovers_from_a_brief_api_failure(self) -> None:
        self.assertEqual(self.judge(HTTP_502, subprocess.TimeoutExpired("gh", 60), run_jobs()), 0)

    def test_fails_when_the_api_stays_down(self) -> None:
        self.assertEqual(self.judge(HTTP_502), 1)
        self.assertEqual(len(self.paths), release_ahead.API_TRIES)
        self.assertIn("::error::cannot read this run's jobs", self.errors)


class TestWorkflow(unittest.TestCase):
    def test_check_expects_the_legs_the_jobs_plan(self) -> None:
        jobs = dict(re.findall(r"^  ([\w-]+):\n((?:    .*\n|\n)+)", CI.read_text(encoding="utf-8"), re.MULTILINE))
        check = jobs["check"]
        for name, variable, output, leg in (
            ("platform", "PLATFORMS", "platforms", "check (${{ matrix.os }})"),
            ("release-build", "RELEASE_BUILDS", "release_builds", "release build (${{ matrix.os }})"),
            ("lab-smoke", "LAB_SESSIONS", "lab_sessions", "lab smoke ${{ matrix.session }} (ubuntu-latest)"),
        ):
            with self.subTest(name):
                self.assertIn(f"    name: {leg}\n", jobs[name])
                self.assertIn(f": ${{{{ fromJSON(needs.changes.outputs.{output}) }}}}\n", jobs[name])
                self.assertIn(f"          {variable}: ${{{{ needs.changes.outputs.{output} }}}}\n", check)
        self.assertIn("    name: window geometry proofs\n", jobs["kani"])
        self.assertIn("    needs: [changes, platform, release-build, kani, lab-smoke]\n", check)


if __name__ == "__main__":
    unittest.main()
