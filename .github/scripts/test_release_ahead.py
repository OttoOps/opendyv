from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import unittest
from datetime import datetime, timedelta, timezone
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

import release_ahead
import release_targets


def git(cwd: Path, *args: str) -> str:
    return subprocess.run(["git", *args], cwd=cwd, capture_output=True, text=True, check=True).stdout.strip()


class ReleaseRepo(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.origin = Path(tmp.name, "origin")
        self.repo = Path(tmp.name, "repo")
        git(Path(tmp.name), "init", "-q", "-b", "main", str(self.origin))
        for key, value in {"user.name": "Test", "user.email": "test@example.com", "commit.gpgsign": "false"}.items():
            git(self.origin, "config", key, value)
        self.commit("0.1.0", "first")
        self.push = self.commit("0.1.0", "second")
        git(self.origin, "checkout", "-q", "-b", "release-plz-1")
        self.bump = self.commit("0.1.1", "second")
        git(self.origin, "checkout", "-q", "main")
        self.addCleanup(os.chdir, os.getcwd())
        self.clone(self.push)
        silent = mock.patch.object(release_ahead, "say")
        silent.start()
        self.addCleanup(silent.stop)

    def clone(self, commit: str) -> None:
        subprocess.run(["rm", "-rf", str(self.repo)], check=True)
        git(self.origin.parent, "clone", "-q", str(self.origin), str(self.repo))
        os.chdir(self.repo)
        git(self.repo, "checkout", "-q", commit)

    def commit(self, version: str, source: str) -> str:
        (self.origin / "Cargo.toml").write_text(f'[workspace.package]\nversion = "{version}"\n')
        (self.origin / "Cargo.lock").write_text(f'version = 4\n[[package]]\nname = "opendyv"\nversion = "{version}"\n')
        (self.origin / "main.rs").write_text(source)
        git(self.origin, "add", "-A")
        git(self.origin, "commit", "-q", "-m", "change")
        return git(self.origin, "rev-parse", "HEAD")


class TestPlan(ReleaseRepo):
    def test_the_release_commit_on_top_of_this_push_is_built(self) -> None:
        out = release_ahead.plan()
        self.assertEqual(out["ref"], self.bump)
        self.assertEqual(out["version"], "0.1.1")
        self.assertEqual(out["tree"], git(self.origin, "rev-parse", f"{self.bump}^{{tree}}"))
        self.assertEqual(
            [row["artifact"] for row in json.loads(out["targets"])],
            [f"opendyv-0.1.1-{row['target']}" for row in release_targets.TARGETS],
        )

    def assert_nothing_to_build(self) -> None:
        out = release_ahead.plan()
        self.assertEqual(set(out), {"targets"})
        self.assertEqual(len(json.loads(out["targets"])), len(release_targets.TARGETS))

    def test_no_release_branch(self) -> None:
        git(self.origin, "branch", "-q", "-D", "release-plz-1")
        self.assert_nothing_to_build()

    def test_a_release_branch_on_an_older_commit(self) -> None:
        newer = self.commit("0.1.0", "third")
        self.clone(newer)
        self.assert_nothing_to_build()

    def test_a_push_that_main_has_moved_past(self) -> None:
        self.commit("0.1.0", "third")
        self.assertEqual(release_ahead.plan(), {})

    def test_a_release_commit_that_changes_code(self) -> None:
        git(self.origin, "checkout", "-q", "-B", "release-plz-1", self.push)
        self.commit("0.1.1", "extra")
        git(self.origin, "checkout", "-q", "main")
        self.assert_nothing_to_build()


class TestFind(ReleaseRepo):
    def setUp(self) -> None:
        super().setUp()
        self.clone(self.bump)
        self.marker = f"release-tree-{git(self.repo, 'rev-parse', 'HEAD^{tree}')}"
        self.archives = [f"opendyv-0.1.1-{row['target']}" for row in release_targets.TARGETS]
        self.sleeps = 0

    def find(self, *states: dict[str, object]) -> dict[str, str]:
        answers = list(states)

        def api(path: str) -> object:
            state = answers[0]
            if "/workflows/" in path:
                self.assertIn(f"head_sha={self.push}", path)
                self.assertIn("branch=main&event=push", path)
                return {"workflow_runs": [state["run"]] if "run" in state else []}
            if "/artifacts" in path:
                return {"artifacts": state.get("artifacts", [])}
            return {"jobs": state.get("jobs", [])}

        def sleep(_seconds: float) -> None:
            self.sleeps += 1
            if len(answers) > 1:
                answers.pop(0)

        with (
            mock.patch.object(release_ahead, "api", api),
            mock.patch.object(release_ahead.time, "sleep", sleep),
            mock.patch.dict(os.environ, {"GITHUB_REPOSITORY": "o/r"}),
        ):
            return release_ahead.find()

    def run_state(self, status: str) -> dict[str, object]:
        return {"id": 7, "html_url": "run 7", "status": status}

    def held(self, *names: str, days: float = 5) -> list[dict[str, object]]:
        expires = (datetime.now(timezone.utc) + timedelta(days=days)).strftime("%Y-%m-%dT%H:%M:%SZ")
        return [{"name": name, "expired": days < 0, "expires_at": expires} for name in names]

    def job(self, name: str, conclusion: str | None) -> dict[str, object]:
        return {"name": name, "conclusion": conclusion}

    def test_a_finished_build_of_this_tree(self) -> None:
        state = {"run": self.run_state("completed"), "artifacts": self.held(self.marker, *self.archives)}
        self.assertEqual(self.find(state), {"run": "7"})

    def test_waits_for_queued_or_running_build_jobs(self) -> None:
        building = {
            "run": self.run_state("in_progress"),
            "jobs": [
                self.job("dist cache (${{ matrix.target }})", "skipped"),
                self.job("release build / build (x86_64-unknown-linux-gnu)", None),
            ],
        }
        done = {"run": self.run_state("in_progress"), "artifacts": self.held(self.marker, *self.archives)}
        self.assertEqual(self.find(building, building, done), {"run": "7"})
        self.assertEqual(self.sleeps, 2)

    def test_does_not_wait_for_a_run_without_build_jobs(self) -> None:
        state = {"run": self.run_state("in_progress"), "jobs": [self.job("release PR", None)]}
        self.assertEqual(self.find(state), {})
        self.assertEqual(self.sleeps, 0)

    def test_a_failed_or_cancelled_target(self) -> None:
        for conclusion in ("failure", "cancelled", "timed_out"):
            jobs = [self.job("release build / build (a)", None), self.job("release build / build (b)", conclusion)]
            with self.subTest(conclusion):
                self.assertEqual(self.find({"run": self.run_state("in_progress"), "jobs": jobs}), {})

    def test_a_build_of_another_tree(self) -> None:
        artifacts = self.held("release-tree-other", *self.archives)
        self.assertEqual(self.find({"run": self.run_state("completed"), "artifacts": artifacts}), {})

    def test_a_missing_or_expired_archive(self) -> None:
        run = self.run_state("completed")
        self.assertEqual(self.find({"run": run, "artifacts": self.held(self.marker, *self.archives[1:])}), {})
        old = self.held(self.marker) + self.held(*self.archives, days=0.01)
        self.assertEqual(self.find({"run": run, "artifacts": old}), {})

    def test_no_run_for_the_parent(self) -> None:
        self.assertEqual(self.find({}), {})

    def test_gives_up_after_the_deadline(self) -> None:
        state = {"run": self.run_state("in_progress"), "jobs": [self.job("release build / build (a)", None)]}
        with mock.patch.object(release_ahead, "WAIT_SECONDS", 0):
            self.assertEqual(self.find(state), {})


class TestTargets(unittest.TestCase):
    def names(self, **options: bool) -> list[str]:
        return [row["artifact"] for row in release_targets.matrix("1.2.3", **options)]

    def test_unsigned_archives_never_carry_a_published_name(self) -> None:
        names = self.names(tag=True, sign_windows=True)
        self.assertEqual([name for name in names if name.startswith("opendyv-")], ["opendyv-1.2.3-x86_64-unknown-linux-gnu"])
        self.assertIn("unsigned-windows", names)
        self.assertIn("unsigned-opendyv-1.2.3-aarch64-apple-darwin", names)

    def test_macos_is_left_out_when_it_cannot_differ(self) -> None:
        self.assertFalse([name for name in self.names(macos=False) if "apple" in name])


if __name__ == "__main__":
    unittest.main()
