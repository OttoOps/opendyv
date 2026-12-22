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

WORKFLOWS = Path(__file__).resolve().parents[1] / "workflows"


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

    def test_explicit_push_sha_ignores_local_head_movement(self) -> None:
        self.clone(self.bump)
        with mock.patch.dict(os.environ, {"RELEASE_AHEAD_PUSH": self.push}):
            out = release_ahead.plan()
        self.assertEqual(out["ref"], self.bump)
        self.assertEqual(out["version"], "0.1.1")

    def test_newest_release_branch_is_checked_first(self) -> None:
        git(self.origin, "branch", "-q", "-D", "release-plz-1")
        git(self.origin, "checkout", "-q", "-b", "release-plz-2026-01-01", self.push)
        old_bump = self.commit("0.1.1", "second")
        git(self.origin, "checkout", "-q", "main")
        newest = self.commit("0.1.0", "third")
        git(self.origin, "checkout", "-q", "-b", "release-plz-2026-02-01", newest)
        new_bump = self.commit("0.1.2", "third")
        git(self.origin, "checkout", "-q", "main")
        self.clone(newest)

        fetches: list[str] = []
        real_git = release_ahead.git

        def spy(*args: str) -> str:
            if args[0] == "fetch":
                fetches.append(args[-1])
            return real_git(*args)

        with mock.patch.object(release_ahead, "git", spy):
            out = release_ahead.plan()
        self.assertEqual(out["ref"], new_bump)
        self.assertEqual(fetches, [new_bump])
        self.assertNotIn(old_bump, fetches)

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

    def job(self, name: str, conclusion: str | None, *, status: str | None = None) -> dict[str, object]:
        if status is None:
            status = "completed" if conclusion is not None else "in_progress"
        return {"name": name, "status": status, "conclusion": conclusion}

    def test_a_finished_build_of_this_tree(self) -> None:
        state = {"run": self.run_state("completed"), "artifacts": self.held(self.marker, *self.archives)}
        self.assertEqual(self.find(state), {"run": "7"})

    def test_waits_for_queued_or_running_build_jobs(self) -> None:
        building = {
            "run": self.run_state("in_progress"),
            "artifacts": self.held(self.marker),
            "jobs": [
                self.job("release PR", "success"),
                self.job("dist cache (x86_64-unknown-linux-gnu)", "skipped"),
                self.job("release build / build (x86_64-unknown-linux-gnu)", None),
            ],
        }
        done = {"run": self.run_state("in_progress"), "artifacts": self.held(self.marker, *self.archives)}
        self.assertEqual(self.find(building, building, done), {"run": "7"})
        self.assertEqual(self.sleeps, 2)

    def test_waits_while_release_pr_is_still_running(self) -> None:
        planning = {
            "run": self.run_state("in_progress"),
            "jobs": [self.job("release PR", None)],
        }
        done = {"run": self.run_state("in_progress"), "artifacts": self.held(self.marker, *self.archives)}
        self.assertEqual(self.find(planning, done), {"run": "7"})
        self.assertEqual(self.sleeps, 1)

    def test_does_not_wait_when_release_pr_finished_without_marker(self) -> None:
        state = {
            "run": self.run_state("in_progress"),
            "jobs": [
                self.job("release PR", "success"),
                self.job("dist cache (x86_64-unknown-linux-gnu)", None),
            ],
        }
        self.assertEqual(self.find(state), {})
        self.assertEqual(self.sleeps, 0)

    def test_fails_fast_when_release_pr_failed(self) -> None:
        state = {
            "run": self.run_state("in_progress"),
            "jobs": [self.job("release PR", "failure")],
        }
        self.assertEqual(self.find(state), {})
        self.assertEqual(self.sleeps, 0)

    def test_fails_fast_when_release_pr_failed_to_upload_the_marker(self) -> None:
        state = {
            "run": self.run_state("in_progress"),
            "jobs": [
                self.job("release PR", "failure"),
                self.job("release build / build (x86_64-unknown-linux-gnu)", None),
            ],
        }
        self.assertEqual(self.find(state), {})
        self.assertEqual(self.sleeps, 0)

    def test_waits_for_a_planned_build_after_the_release_pr_refresh_failed(self) -> None:
        building = {
            "run": self.run_state("in_progress"),
            "artifacts": self.held(self.marker),
            "jobs": [
                self.job("release PR", "failure"),
                self.job("release build / build (x86_64-unknown-linux-gnu)", None),
            ],
        }
        done = {"run": self.run_state("in_progress"), "artifacts": self.held(self.marker, *self.archives)}
        self.assertEqual(self.find(building, done), {"run": "7"})
        self.assertEqual(self.sleeps, 1)

    def test_a_failed_or_cancelled_target(self) -> None:
        for conclusion in ("failure", "cancelled", "timed_out"):
            jobs = [self.job("release build / build (a)", None), self.job("release build / build (b)", conclusion)]
            with self.subTest(conclusion):
                self.assertEqual(self.find({"run": self.run_state("in_progress"), "jobs": jobs}), {})

    def test_a_build_of_another_tree_fails_fast_even_while_running(self) -> None:
        artifacts = self.held("release-tree-other")
        self.assertEqual(
            self.find(
                {
                    "run": self.run_state("in_progress"),
                    "artifacts": artifacts,
                    "jobs": [self.job("release build / build (x86_64-unknown-linux-gnu)", None)],
                }
            ),
            {},
        )
        self.assertEqual(self.sleeps, 0)

    def test_a_missing_or_expired_archive(self) -> None:
        run = self.run_state("completed")
        self.assertEqual(self.find({"run": run, "artifacts": self.held(self.marker, *self.archives[1:])}), {})
        old = self.held(self.marker) + self.held(*self.archives, days=0.01)
        self.assertEqual(self.find({"run": self.run_state("in_progress"), "artifacts": old}), {})

    def test_target_completed_without_archive_fails_fast(self) -> None:
        target = release_targets.TARGETS[0]["target"]
        state = {
            "run": self.run_state("in_progress"),
            "artifacts": self.held(self.marker, *self.archives[1:]),
            "jobs": [
                self.job(f"release build / build ({target})", "success"),
                self.job(f"release build / build ({release_targets.TARGETS[1]['target']})", None),
            ],
        }
        self.assertEqual(self.find(state), {})
        self.assertEqual(self.sleeps, 0)

    def test_rereads_artifacts_once_on_completed_run_race(self) -> None:
        calls = 0

        def racing_api(path: str) -> object:
            nonlocal calls
            if "/workflows/" in path:
                return {"workflow_runs": [self.run_state("completed")]}
            if "/jobs" in path:
                return {"jobs": [self.job("release PR", "success")]}
            calls += 1
            return {"artifacts": self.held(self.marker) if calls == 1 else self.held(self.marker, *self.archives)}

        with (
            mock.patch.object(release_ahead, "api", racing_api),
            mock.patch.dict(os.environ, {"GITHUB_REPOSITORY": "o/r"}),
        ):
            self.assertEqual(release_ahead.find(), {"run": "7"})
        self.assertEqual(calls, 2)

    def test_one_target_upload_racing_while_other_targets_still_run_keeps_waiting(self) -> None:
        t0 = release_targets.TARGETS[0]["target"]
        t1 = release_targets.TARGETS[1]["target"]
        a0 = self.archives[0]
        artifact_calls = 0
        sleeps = 0

        def racing_api(path: str) -> object:
            nonlocal artifact_calls
            if "/workflows/" in path:
                return {"workflow_runs": [self.run_state("in_progress")]}
            if "/jobs" in path:
                return {
                    "jobs": [
                        self.job(f"release build / build ({t0})", "success"),
                        self.job(f"release build / build ({t1})", None),
                    ]
                }
            artifact_calls += 1
            if artifact_calls == 1:
                return {"artifacts": self.held(self.marker)}
            if artifact_calls == 2:
                return {"artifacts": self.held(self.marker, a0)}
            return {"artifacts": self.held(self.marker, *self.archives)}

        def fake_sleep(_seconds: float) -> None:
            nonlocal sleeps
            sleeps += 1

        with (
            mock.patch.object(release_ahead, "api", racing_api),
            mock.patch.object(release_ahead.time, "sleep", fake_sleep),
            mock.patch.dict(os.environ, {"GITHUB_REPOSITORY": "o/r"}),
        ):
            self.assertEqual(release_ahead.find(), {"run": "7"})
        self.assertEqual(sleeps, 1)

    def test_marker_upload_racing_with_release_pr_completion_keeps_waiting(self) -> None:
        artifact_calls = 0
        sleeps = 0

        def racing_api(path: str) -> object:
            nonlocal artifact_calls
            if "/workflows/" in path:
                return {"workflow_runs": [self.run_state("in_progress")]}
            if "/jobs" in path:
                return {"jobs": [self.job("release PR", "success")]}
            artifact_calls += 1
            if artifact_calls == 1:
                return {"artifacts": []}
            if artifact_calls == 2:
                return {"artifacts": self.held(self.marker)}
            return {"artifacts": self.held(self.marker, *self.archives)}

        def fake_sleep(_seconds: float) -> None:
            nonlocal sleeps
            sleeps += 1

        with (
            mock.patch.object(release_ahead, "api", racing_api),
            mock.patch.object(release_ahead.time, "sleep", fake_sleep),
            mock.patch.dict(os.environ, {"GITHUB_REPOSITORY": "o/r"}),
        ):
            self.assertEqual(release_ahead.find(), {"run": "7"})
        self.assertEqual(sleeps, 1)

    def test_no_run_for_the_parent(self) -> None:
        self.assertEqual(self.find({}), {})

    def test_gives_up_after_the_deadline(self) -> None:
        state = {
            "run": self.run_state("in_progress"),
            "artifacts": self.held(self.marker),
            "jobs": [self.job("release build / build (a)", None)],
        }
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


class TestWorkflowGraph(unittest.TestCase):
    def test_release_plz_folds_plan_and_marker_into_release_pr(self) -> None:
        text = (WORKFLOWS / "release-plz.yml").read_text(encoding="utf-8")
        self.assertIn("RELEASE_AHEAD_PUSH: ${{ github.sha }}", text)
        self.assertIn("name: release-tree-${{ steps.plan.outputs.tree }}", text)
        self.assertNotIn("plan-release-build:", text)
        self.assertNotIn("release-build-ready:", text)
        self.assertIn("env-vars: DIST_PROFILE_HASH", text)
        self.assertLess(
            text.index("./.github/actions/setup-windows-linker"),
            text.index("Swatinem/rust-cache@v2"),
        )
        self.assertLess(
            text.index("DIST_PROFILE_HASH="),
            text.index("Swatinem/rust-cache@v2"),
        )

    def test_a_failed_release_pr_refresh_still_plans_and_warms_the_cache(self) -> None:
        text = (WORKFLOWS / "release-plz.yml").read_text(encoding="utf-8")
        release_pr = text[text.index("\n  release-pr:") : text.index("\n  release-build:")]
        self.assertNotIn("continue-on-error", release_pr)
        refresh, plan = release_pr.split("      - name: Find the release commit on top of this push\n")
        self.assertIn("release-plz release-pr", refresh)
        self.assertEqual(
            [line.strip() for line in plan.splitlines() if line.strip().startswith("if:")],
            ['if: "!cancelled()"', *['if: "!cancelled() && steps.plan.outputs.tree != \'\'"'] * 2],
        )
        for job in ("release-build", "dist-cache"):
            with self.subTest(job):
                condition = text.split(f"\n  {job}:\n")[1].split("    if: ")[1].splitlines()[0]
                self.assertTrue(condition.startswith('"!cancelled() && needs.release-pr.outputs.'), condition)

    def test_release_build_caches_after_windows_linker_and_skips_heavy_apt_on_hit(self) -> None:
        text = (WORKFLOWS / "release-build.yml").read_text(encoding="utf-8")
        self.assertIn("env-vars: DIST_PROFILE_HASH", text)
        self.assertLess(
            text.index("./.github/actions/setup-windows-linker"),
            text.index("Swatinem/rust-cache@v2"),
        )
        self.assertLess(
            text.index("DIST_PROFILE_HASH="),
            text.index("Swatinem/rust-cache@v2"),
        )
        self.assertLess(
            text.index("Swatinem/rust-cache@v2"),
            text.index("steps.rust-cache.outputs.cache-hit == 'true'"),
        )


if __name__ == "__main__":
    unittest.main()
