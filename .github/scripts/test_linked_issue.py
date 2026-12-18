from __future__ import annotations

import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

SCRIPT = Path(__file__).resolve().parent / "check_linked_issue.py"
REPO_ROOT = Path(__file__).resolve().parents[2]
PR_TEMPLATE = REPO_ROOT / ".github" / "PULL_REQUEST_TEMPLATE.md"
WORKFLOW_FILE = REPO_ROOT / ".github" / "workflows" / "linked-issue.yml"

spec = importlib.util.spec_from_file_location("check_linked_issue", SCRIPT)
assert spec is not None and spec.loader is not None
checker = importlib.util.module_from_spec(spec)
sys.modules["check_linked_issue"] = checker
spec.loader.exec_module(checker)

REPO = "OttoOps/opendyv"
SERVER = "https://github.com"


def human_user(login: str = "contributor") -> dict[str, Any]:
    return {"login": login, "type": "User"}


def bot_user(login: str) -> dict[str, Any]:
    return {"login": login, "type": "Bot"}


def make_stub_fetcher(
    pr_payload: dict[str, Any] | None,
    issues: dict[int, tuple[int, Any]] | None = None,
    pr_status: int = 200,
) -> tuple[checker.Fetcher, list[str]]:
    calls: list[str] = []
    issue_map = issues or {}

    def fetch(path: str) -> checker.ApiResponse:
        calls.append(path)
        if path.startswith(f"repos/{REPO}/pulls/"):
            if pr_status != 200:
                return checker.ApiResponse(
                    status=pr_status, payload=None, error=f"HTTP {pr_status}"
                )
            return checker.ApiResponse(status=200, payload=pr_payload)
        prefix = f"repos/{REPO}/issues/"
        if path.startswith(prefix):
            num = int(path[len(prefix) :])
            if num in issue_map:
                status, payload = issue_map[num]
                err = None if status == 200 else f"HTTP {status}"
                return checker.ApiResponse(status=status, payload=payload, error=err)
            return checker.ApiResponse(status=404, payload=None, error="HTTP 404: Not Found")
        return checker.ApiResponse(status=404, payload=None, error="HTTP 404")

    return fetch, calls


class TestStripAndExtract(unittest.TestCase):
    def test_valid_keywords_and_formats(self) -> None:
        body = "\n".join(
            [
                "Closes #10",
                "close #11",
                "Closed: #12",
                "Fixes #13",
                "fix:#14",
                "Fixed #15",
                "Refs #16",
                "ref #17",
                "Refs OttoOps/opendyv#18",
                "Closes ottoops/OPENDYV#19",
                "Fixes https://github.com/OttoOps/opendyv/issues/20",
                "Refs https://github.com/OttoOps/opendyv/issues/21/",
                "Refs https://github.com/OttoOps/opendyv/issues/22#issuecomment-123",
                "Closes [#23](https://github.com/OttoOps/opendyv/issues/23)",
                "  - Bullet item",
                "    Refs #24",
                "> Refs #25",
            ]
        )
        refs = checker.extract_references(body, REPO, SERVER)
        self.assertEqual(
            [(r.number, r.kind, r.is_same_repo) for r in refs],
            [(n, "issue", True) for n in range(10, 26)],
        )

    def test_ignores_html_comments_code_blocks_and_inline_code(self) -> None:
        body = "\n".join(
            [
                "<!-- Closes #100 -->",
                "<!--",
                "Fixes #101",
                "```",
                "Refs #102",
                "```",
                "-->",
                "```sh",
                "Closes #103",
                "",
                "Fixes #109",
                "<!-- not a comment",
                "```",
                "~~~",
                "Fixes #104",
                "~~~",
                "> ```",
                "> Refs #105",
                ">```",
                "Inline `Closes #106` and ``Fixes `#107` `` and `<!--` Refs #333.",
                "Inline multiline `Closes",
                "#108` ignored.",
            ]
        )
        refs = checker.extract_references(body, REPO, SERVER)
        self.assertEqual([(r.number, r.is_same_repo) for r in refs], [(333, True)])

    def test_ignores_indented_code_blocks_and_nested_list_fences(self) -> None:
        for body in (
            "    Refs #333",
            "\tRefs #333",
            "Example:\n\n    Refs #333",
            "Example:\n\n    line 1\n\n    Refs #333",
            "# Heading\n    Refs #333",
            ">     Refs #333",
            "- Example:\n\n    ~~~\n    Refs #333\n    ~~~",
            "- ~~~\n  Refs #333\n  ~~~",
            "- Example:\n    ```sh\n    Refs #333\n    ```",
            "- Outer\n  - Inner\n\n    ~~~\n    Refs #333\n    ~~~",
            "- Example:\n\n      Refs #333",
            "-     Refs #333",
            "- - ````\n    Refs #333\n    ````",
            "1. - ~~~\n     Refs #333\n     ~~~",
            "- > ```\n  > Refs #333\n  > ```",
            "- -     Refs #333",
            "> A\n\n    Refs #333",
            "A\n>     Refs #333",
            "1. - ```\n    plain text\n```\nRefs #333",
            "1. item\n```\nRefs #333\n```",
            "1. item\n<!-- comment -->\n    Refs #333",
            "<pre><code>Refs #333</code></pre>",
            "<code>Closes #333</code>",
            '<pre class="lang-sh">\nFixes #333\n</pre>',
            "<PRE><CODE>Refs #333</CODE></PRE>",
            "<pre>Refs #333",
            "Refs `other/repo`#333",
            "Refs `other/repo` #333",
            "Closes <!-- other/repo --> #333",
            r"Render \\<code>Refs #333</code>",
            "<pre>log</pre>\n    Refs #333",
            "<pre>\nlog\n</pre>\n    Refs #333",
            "1. item\n<pre>log</pre>\n    Refs #333",
            "- <pre>log</pre>\n      Refs #333",
            "> <pre>log</pre>\n>     Refs #333",
        ):
            self.assertEqual(
                checker.extract_references(body, REPO, SERVER), [], msg=repr(body)
            )

    def test_keeps_lazy_blockquote_continuation_prose(self) -> None:
        for body in (
            "> A\n    Refs #333",
            "> > A\n>     Refs #333",
        ):
            refs = checker.extract_references(body, REPO, SERVER)
            self.assertEqual(
                [(r.number, r.is_same_repo) for r in refs], [(333, True)], msg=repr(body)
            )

    def test_keeps_prose_after_indented_or_nested_code_blocks(self) -> None:
        body = "\n".join(
            [
                "    ```",
                "Refs #333",
                "- Example:",
                "    ~~~",
                "    Fixes #100",
                "    ~~~",
                "  Closes #334",
            ]
        )
        refs = checker.extract_references(body, REPO, SERVER)
        self.assertEqual([(r.number, r.is_same_repo) for r in refs], [(333, True), (334, True)])

        nested_outer_prose = "1. - ```\n    Refs #335\n```"
        refs2 = checker.extract_references(nested_outer_prose, REPO, SERVER)
        self.assertEqual([(r.number, r.is_same_repo) for r in refs2], [(335, True)])

        html_adjacent = (
            "Refs #336\n"
            "<pre><code>Fixes #999</code></pre>\n"
            "`<code>` Closes #337 `note`"
        )
        refs3 = checker.extract_references(html_adjacent, REPO, SERVER)
        self.assertEqual(
            [(r.number, r.is_same_repo) for r in refs3], [(336, True), (337, True)]
        )

        for body in (
            r"Render \<code> literally." + "\n\nRefs #333",
            r"Render \<pre> literally." + "\n\nRefs #333",
            r"Render \\\<code> literally." + "\n\nRefs #333",
            "<code>log</code>\n    Refs #333",
            "See <pre>log</pre>\n    Refs #333",
            "<pre>log</pre> Refs #333",
        ):
            refs_case = checker.extract_references(body, REPO, SERVER)
            self.assertEqual(
                [(r.number, r.is_same_repo) for r in refs_case],
                [(333, True)],
                msg=repr(body),
            )

    def test_ignores_unclosed_comment_and_unclosed_fence(self) -> None:
        self.assertEqual(
            checker.extract_references("<!-- Closes #123", REPO, SERVER), []
        )
        self.assertEqual(
            checker.extract_references("```\nCloses #123\n", REPO, SERVER), []
        )

    def test_rejects_bare_mentions_and_bad_boundaries(self) -> None:
        body = "\n".join(
            [
                "See #123 and related to #124.",
                "prefixed #125",
                "encloses #126",
                "my-refs #127",
                "Closes#128",
                "Closes",
                "#129",
                "Refs #130abc",
                "Refs #131/extra",
            ]
        )
        self.assertEqual(checker.extract_references(body, REPO, SERVER), [])

    def test_distinguishes_cross_repo_and_pull_urls(self) -> None:
        body = "\n".join(
            [
                "Refs OttoOps/inspan#1321",
                "Closes https://github.com/other/repo/issues/42",
                "Refs https://github.com/OttoOps/opendyv/pull/321",
                "Fixes [#322](https://github.com/OttoOps/opendyv/pull/322)",
            ]
        )
        refs = checker.extract_references(body, REPO, SERVER)
        self.assertEqual(
            [(r.repo, r.number, r.kind, r.is_same_repo) for r in refs],
            [
                ("OttoOps/inspan", 1321, "issue", False),
                ("other/repo", 42, "issue", False),
                ("OttoOps/opendyv", 321, "pull", True),
                ("OttoOps/opendyv", 322, "pull", True),
            ],
        )


class TestVerifyPullRequest(unittest.TestCase):
    def test_accepts_actual_open_and_closed_issues(self) -> None:
        fetcher, _ = make_stub_fetcher(
            {"user": human_user(), "body": "Summary.\n\nCloses #333\nRefs #10"},
            issues={
                333: (200, {"number": 333, "state": "open"}),
                10: (200, {"number": 10, "state": "closed"}),
            },
        )
        res = checker.verify_pull_request(REPO, 400, fetcher, SERVER)
        self.assertTrue(res.ok)
        self.assertEqual(res.verified_issues, (333, 10))

    def test_accepts_same_repo_issue_alongside_cross_repo_ref(self) -> None:
        fetcher, calls = make_stub_fetcher(
            {
                "user": human_user(),
                "body": "Refs #333\nCompanion: Refs OttoOps/inspan#1321",
            },
            issues={333: (200, {"number": 333, "state": "open"})},
        )
        res = checker.verify_pull_request(REPO, 400, fetcher, SERVER)
        self.assertTrue(res.ok)
        self.assertEqual(res.verified_issues, (333,))
        self.assertEqual(calls, [f"repos/{REPO}/pulls/400", f"repos/{REPO}/issues/333"])

    def test_rejects_empty_and_null_body(self) -> None:
        for body in ("", None, "No issue mentioned here."):
            fetcher, _ = make_stub_fetcher({"user": human_user(), "body": body})
            res = checker.verify_pull_request(REPO, 400, fetcher, SERVER)
            self.assertFalse(res.ok)
            self.assertFalse(res.api_error)

    def test_rejects_unmodified_pr_template(self) -> None:
        template_text = PR_TEMPLATE.read_text(encoding="utf-8")
        fetcher, calls = make_stub_fetcher({"user": human_user(), "body": template_text})
        res = checker.verify_pull_request(REPO, 400, fetcher, SERVER)
        self.assertFalse(res.ok)
        self.assertEqual(calls, [f"repos/{REPO}/pulls/400"])

    def test_rejects_nonexistent_and_deleted_issues(self) -> None:
        fetcher, _ = make_stub_fetcher(
            {"user": human_user(), "body": "Closes #999999\nRefs #888888"},
            issues={888888: (410, None)},
        )
        res = checker.verify_pull_request(REPO, 400, fetcher, SERVER)
        self.assertFalse(res.ok)
        self.assertFalse(res.api_error)
        self.assertIn("#999999 does not exist in OttoOps/opendyv.", res.details)
        self.assertIn("#888888 does not exist in OttoOps/opendyv.", res.details)

    def test_rejects_oversized_issue_numbers_without_crashing(self) -> None:
        huge = "9" * 5000
        fetcher, calls = make_stub_fetcher(
            {"user": human_user(), "body": f"Refs #{huge}"}
        )
        res = checker.verify_pull_request(REPO, 400, fetcher, SERVER)
        self.assertFalse(res.ok)
        self.assertFalse(res.api_error)
        self.assertEqual(calls, [f"repos/{REPO}/pulls/400"])
        self.assertTrue(any("5000 digits" in d for d in res.details))
        guidance = checker.format_guidance(res, REPO, SERVER)
        self.assertIn(".github/CONTRIBUTING.md", guidance)

    def test_rejects_zero_and_leading_zero_issue_numbers(self) -> None:
        fetcher, calls = make_stub_fetcher(
            {"user": human_user(), "body": "Closes #0\nFixes #0333"},
            issues={333: (200, {"number": 333})},
        )
        res = checker.verify_pull_request(REPO, 400, fetcher, SERVER)
        self.assertFalse(res.ok)
        self.assertEqual(calls, [f"repos/{REPO}/pulls/400"])
        self.assertIn("#0 is not a valid issue number.", res.details)
        self.assertIn("#0333 is not a valid issue number.", res.details)

    def test_rejects_pull_request_number_and_pull_url(self) -> None:
        fetcher, _ = make_stub_fetcher(
            {
                "user": human_user(),
                "body": "Fixes #321\nRefs https://github.com/OttoOps/opendyv/pull/322",
            },
            issues={
                321: (
                    200,
                    {
                        "number": 321,
                        "pull_request": {"url": "https://api.github.com/repos/OttoOps/opendyv/pulls/321"},
                    },
                )
            },
        )
        res = checker.verify_pull_request(REPO, 400, fetcher, SERVER)
        self.assertFalse(res.ok)
        self.assertIn("#321 is a pull request, not an issue.", res.details)
        self.assertIn("#322 is a pull request URL, not an issue.", res.details)

    def test_rejects_mixed_valid_and_invalid_same_repo_refs(self) -> None:
        fetcher, _ = make_stub_fetcher(
            {"user": human_user(), "body": "Refs #333\nCloses #321"},
            issues={
                333: (200, {"number": 333}),
                321: (200, {"number": 321, "pull_request": {"url": "..."}}),
            },
        )
        res = checker.verify_pull_request(REPO, 400, fetcher, SERVER)
        self.assertFalse(res.ok)
        self.assertIn("#321 is a pull request, not an issue.", res.details)

    def test_rejects_cross_repo_only_reference(self) -> None:
        fetcher, calls = make_stub_fetcher(
            {"user": human_user(), "body": "Refs OttoOps/inspan#1321"}
        )
        res = checker.verify_pull_request(REPO, 400, fetcher, SERVER)
        self.assertFalse(res.ok)
        self.assertEqual(calls, [f"repos/{REPO}/pulls/400"])
        self.assertTrue(any("OttoOps/inspan#1321" in d for d in res.details))

    def test_exempts_release_plz_and_dependabot_bots_only(self) -> None:
        for login in ("ottoops-release-bot[bot]", "dependabot[bot]"):
            fetcher, calls = make_stub_fetcher({"user": bot_user(login), "body": ""})
            res = checker.verify_pull_request(REPO, 400, fetcher, SERVER)
            self.assertTrue(res.ok, login)
            self.assertTrue(res.exempt, login)
            self.assertEqual(calls, [f"repos/{REPO}/pulls/400"])

        for user in (
            bot_user("ottoops-agents[bot]"),
            bot_user("renovate[bot]"),
            bot_user("github-actions[bot]"),
            human_user("dependabot[bot]"),
            human_user("ottoops-release-bot[bot]"),
        ):
            fetcher, _ = make_stub_fetcher({"user": user, "body": ""})
            res = checker.verify_pull_request(REPO, 400, fetcher, SERVER)
            self.assertFalse(res.ok, str(user))
            self.assertFalse(res.exempt, str(user))

    def test_ottoops_agents_passes_with_valid_issue(self) -> None:
        fetcher, _ = make_stub_fetcher(
            {"user": bot_user("ottoops-agents[bot]"), "body": "Refs #333"},
            issues={333: (200, {"number": 333})},
        )
        res = checker.verify_pull_request(REPO, 400, fetcher, SERVER)
        self.assertTrue(res.ok)
        self.assertFalse(res.exempt)
        self.assertEqual(res.verified_issues, (333,))

    def test_rejects_excessive_references(self) -> None:
        refs = "\n".join(f"Refs #{i}" for i in range(1, checker.MAX_REFERENCES + 2))
        fetcher, calls = make_stub_fetcher({"user": human_user(), "body": refs})
        res = checker.verify_pull_request(REPO, 400, fetcher, SERVER)
        self.assertFalse(res.ok)
        self.assertEqual(calls, [f"repos/{REPO}/pulls/400"])

    def test_fails_closed_on_api_errors(self) -> None:
        fetcher, _ = make_stub_fetcher(None, pr_status=500)
        res = checker.verify_pull_request(REPO, 400, fetcher, SERVER)
        self.assertFalse(res.ok)
        self.assertTrue(res.api_error)

        fetcher, _ = make_stub_fetcher(
            {"user": human_user(), "body": "Refs #333"},
            issues={333: (503, None)},
        )
        res = checker.verify_pull_request(REPO, 400, fetcher, SERVER)
        self.assertFalse(res.ok)
        self.assertTrue(res.api_error)

        fetcher, _ = make_stub_fetcher(
            {"user": human_user(), "body": "Refs #333"},
            issues={333: (200, {"number": 999})},
        )
        res = checker.verify_pull_request(REPO, 400, fetcher, SERVER)
        self.assertFalse(res.ok)
        self.assertTrue(res.api_error)


class TestEndToEndCli(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.tmpdir = Path(self._tmp.name)
        self.routes: dict[str, tuple[int, Any]] = {}
        self.seen_auth: list[str | None] = []
        test_case = self

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self) -> None:  # noqa: N802
                test_case.seen_auth.append(self.headers.get("Authorization"))
                status, payload = test_case.routes.get(
                    self.path, (404, {"message": "Not Found"})
                )
                body = json.dumps(payload).encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                _ = (format, args)

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def tearDown(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)
        self._tmp.cleanup()

    def run_cli(
        self, pr_number: int
    ) -> tuple[subprocess.CompletedProcess[str], str]:
        event_file = self.tmpdir / "event.json"
        summary_file = self.tmpdir / "summary.md"
        if summary_file.exists():
            summary_file.unlink()
        event_file.write_text(
            json.dumps(
                {
                    "pull_request": {"number": pr_number},
                    "repository": {"full_name": REPO},
                }
            ),
            encoding="utf-8",
        )
        env = {
            **os.environ,
            "GITHUB_API_URL": f"http://127.0.0.1:{self.port}",
            "GITHUB_SERVER_URL": SERVER,
            "GITHUB_REPOSITORY": REPO,
            "GITHUB_EVENT_PATH": str(event_file),
            "GITHUB_STEP_SUMMARY": str(summary_file),
            "GH_TOKEN": "synthetic-test-token",
        }
        proc = subprocess.run(
            [sys.executable, "-B", str(SCRIPT)],
            capture_output=True,
            text=True,
            env=env,
            check=False,
        )
        summary = summary_file.read_text(encoding="utf-8") if summary_file.exists() else ""
        return proc, summary

    def test_cli_passes_for_valid_issue_and_sends_auth(self) -> None:
        self.routes[f"/repos/{REPO}/pulls/401"] = (
            200,
            {"number": 401, "user": human_user(), "body": "Fixes #333"},
        )
        self.routes[f"/repos/{REPO}/issues/333"] = (
            200,
            {"number": 333, "state": "open"},
        )
        proc, summary = self.run_cli(401)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("Verified linked issue(s) in OttoOps/opendyv: #333.", proc.stdout)
        self.assertIn("#333", summary)
        self.assertEqual(
            self.seen_auth,
            ["Bearer synthetic-test-token", "Bearer synthetic-test-token"],
        )

    def test_cli_fails_with_contributing_link_and_does_not_echo_body(self) -> None:
        self.routes[f"/repos/{REPO}/pulls/402"] = (
            200,
            {
                "number": 402,
                "user": human_user(),
                "body": "::add-mask::spoof\n<!-- Closes #333 -->",
            },
        )
        proc, summary = self.run_cli(402)
        guide_url = f"{SERVER}/{REPO}/blob/main/.github/CONTRIBUTING.md"
        self.assertEqual(proc.returncode, 1)
        self.assertIn("::error::", proc.stdout)
        self.assertIn(guide_url, proc.stdout)
        self.assertNotIn("spoof", proc.stdout)
        self.assertNotIn("spoof", proc.stderr)
        self.assertIn(guide_url, proc.stderr)
        self.assertIn(guide_url, summary)

    def test_cli_exempts_release_bot(self) -> None:
        self.routes[f"/repos/{REPO}/pulls/403"] = (
            200,
            {"number": 403, "user": bot_user("ottoops-release-bot[bot]"), "body": ""},
        )
        proc, summary = self.run_cli(403)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("Exempt automated pull request from ottoops-release-bot[bot]", proc.stdout)
        self.assertIn("ottoops-release-bot[bot]", summary)


class TestWorkflowConfiguration(unittest.TestCase):
    def test_workflow_triggers_and_least_privilege(self) -> None:
        text = WORKFLOW_FILE.read_text(encoding="utf-8")
        self.assertIn("pull_request:", text)
        self.assertNotIn("pull_request_target", text)
        for event_type in (
            "opened",
            "edited",
            "reopened",
            "synchronize",
            "ready_for_review",
            "converted_to_draft",
        ):
            self.assertIn(event_type, text)
        self.assertIn("permissions: {}", text)
        self.assertIn("contents: read", text)
        self.assertIn("issues: read", text)
        self.assertIn("pull-requests: read", text)
        self.assertNotIn(": write", text)
        self.assertNotIn("pull_request.body", text)
        self.assertNotIn("pull_request.title", text)
        self.assertIn("persist-credentials: false", text)
        self.assertIn("github.event.pull_request.base.sha", text)
        self.assertIn("git ls-tree", text)
        self.assertIn('python3 -I -B "$RUNNER_TEMP/check_linked_issue.py"', text)
        self.assertNotIn("python3 -B .github/scripts/check_linked_issue.py", text)


if __name__ == "__main__":
    unittest.main()
