#!/usr/bin/env python3
"""Verify that a pull request links an actual issue in this repository.

Exempts automated release-plz (ottoops-release-bot[bot]) and Dependabot
(dependabot[bot]) pull requests based on the verified pull request author.
Fails closed on missing references, invalid or nonexistent issue numbers,
pull request numbers, cross-repo-only references, and GitHub API errors.
"""

from __future__ import annotations

import json
import os
import re
import sys
import urllib.error
import urllib.request
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable

EXEMPT_BOT_LOGINS = frozenset(
    {
        "ottoops-release-bot[bot]",
        "dependabot[bot]",
    }
)
MAX_REFERENCES = 20
MAX_ISSUE_NUMBER_DIGITS = 18
CONTRIBUTING_PATH = ".github/CONTRIBUTING.md"
DEFAULT_API_URL = "https://api.github.com"
DEFAULT_SERVER_URL = "https://github.com"
REQUEST_TIMEOUT_SECONDS = 15

BQ_PREFIX_RE = re.compile(r"^(?: {0,3}> ?)*")
LIST_MARKER_RE = re.compile(r"^(?P<marker>[-*+]|\d{1,9}[.)])(?P<after>[ \t]+|$)")
FENCE_BODY_RE = re.compile(r"^(?P<fence>`{3,}|~{3,})(?P<info>[^\n]*)$")
ATX_HEADING_RE = re.compile(r"^#{1,6}(?:[ \t]|$)")
THEMATIC_BREAK_RE = re.compile(r"^(?:(?:\*[ \t]*){3,}|(?:-[ \t]*){3,}|(?:_[ \t]*){3,})$")
PRE_BLOCK_OPEN_RE = re.compile(r"^<pre(?:\s|>|$)", re.IGNORECASE)
PRE_BLOCK_CLOSE_RE = re.compile(r"</pre\s*>", re.IGNORECASE)
HTML_CODE_TAG_RE = re.compile(
    r"<(?P<close>/)?(?P<tag>pre|code)(?=\s|/?>)[^>]*>",
    re.IGNORECASE,
)
ASCII_PUNCTUATION = frozenset(r"""!"#$%&'()*+,-./:;<=>?@[\]^_`{|}~""")


@dataclass(frozen=True)
class IssueReference:
    raw: str
    repo: str
    raw_number: str
    number: int | None
    kind: str  # "issue" or "pull"
    is_same_repo: bool


@dataclass(frozen=True)
class ApiResponse:
    status: int
    payload: Any | None
    error: str | None = None


@dataclass(frozen=True)
class CheckResult:
    ok: bool
    summary: str
    details: tuple[str, ...] = ()
    exempt: bool = False
    verified_issues: tuple[int, ...] = ()
    api_error: bool = False


Fetcher = Callable[[str], ApiResponse]


def is_exempt_author(user: Any) -> bool:
    """Return True iff the PR author is an exempt automated bot."""
    if not isinstance(user, dict):
        return False
    if user.get("type") != "Bot":
        return False
    login = user.get("login")
    return isinstance(login, str) and login.lower() in EXEMPT_BOT_LOGINS


def _leading_indent(text: str, start_col: int = 0) -> tuple[int, int]:
    """Return (indent_columns, index_of_first_non_ws) with 4-space tab stops."""
    col = start_col
    idx = 0
    while idx < len(text):
        ch = text[idx]
        if ch == " ":
            col += 1
            idx += 1
        elif ch == "\t":
            col += 4 - (col % 4)
            idx += 1
        else:
            break
    return col - start_col, idx


def _strip_bq_prefix(line: str, max_depth: int | None = None) -> tuple[int, str]:
    """Strip up to max_depth CommonMark blockquote markers, returning (depth, rest)."""
    depth = 0
    pos = 0
    while max_depth is None or depth < max_depth:
        match = re.match(r" {0,3}> ?", line[pos:])
        if match is None:
            break
        depth += 1
        pos += match.end()
    return depth, line[pos:]


def _try_parse_fence(rest: str) -> tuple[str, int] | None:
    match = FENCE_BODY_RE.match(rest)
    if match is None:
        return None
    fence = match.group("fence")
    info = match.group("info")
    if fence[0] == "`" and "`" in info:
        return None
    return fence[0], len(fence)


def _strip_inline_code_and_comments(text: str) -> str:
    """Remove HTML comments, inline code spans, and HTML <pre>/<code> elements."""
    out: list[str] = []
    i = 0
    n = len(text)
    pre_depth = 0
    code_depth = 0
    while i < n:
        if pre_depth > 0 or code_depth > 0:
            tag_match = HTML_CODE_TAG_RE.match(text, i)
            if tag_match is not None:
                is_close = tag_match.group("close") is not None
                is_self_close = tag_match.group(0).rstrip().endswith("/>")
                tag = tag_match.group("tag").lower()
                if is_close:
                    if tag == "pre" and pre_depth > 0:
                        pre_depth -= 1
                    elif tag == "code" and code_depth > 0:
                        code_depth -= 1
                elif not is_self_close:
                    if tag == "pre":
                        pre_depth += 1
                    else:
                        code_depth += 1
                if pre_depth == 0 and code_depth == 0:
                    out.append("\x00")
                i = tag_match.end()
                continue
            if text[i] == "\n":
                out.append("\n")
            i += 1
            continue

        if text[i] == "\\" and i + 1 < n and text[i + 1] in ASCII_PUNCTUATION:
            out.append(text[i : i + 2])
            i += 2
            continue

        if text.startswith("<!--", i):
            comment_end = text.find("-->", i + 4)
            if comment_end == -1:
                break
            chunk = text[i : comment_end + 3]
            out.append("\n\x00" if "\n" in chunk else "\x00")
            i = comment_end + 3
            continue

        if text[i] == "`":
            j = i
            while j < n and text[j] == "`":
                j += 1
            ticks = j - i
            search = j
            matched_end = -1
            while search < n:
                if text[search] == "\n":
                    k = search + 1
                    while k < n and text[k] in " \t":
                        k += 1
                    if k < n and text[k] == "\n":
                        break
                    search += 1
                    continue
                if text[search] == "`":
                    run_end = search
                    while run_end < n and text[run_end] == "`":
                        run_end += 1
                    if run_end - search == ticks:
                        matched_end = run_end
                        break
                    search = run_end
                    continue
                search += 1
            if matched_end != -1:
                chunk = text[i:matched_end]
                out.append("\n\x00" if "\n" in chunk else "\x00")
                i = matched_end
            else:
                out.append(text[i:j])
                i = j
            continue

        if text[i] == "<":
            tag_match = HTML_CODE_TAG_RE.match(text, i)
            if tag_match is not None:
                is_close = tag_match.group("close") is not None
                is_self_close = tag_match.group(0).rstrip().endswith("/>")
                tag = tag_match.group("tag").lower()
                if not is_close and not is_self_close:
                    if tag == "pre":
                        pre_depth += 1
                    else:
                        code_depth += 1
                    out.append("\x00")
                    i = tag_match.end()
                    continue

        out.append(text[i])
        i += 1
    return "".join(out)


def strip_markdown_non_prose(body: str) -> str:
    """Remove fenced/indented code blocks, HTML comments, and inline code spans."""
    lines = body.replace("\r\n", "\n").replace("\r", "\n").split("\n")
    prose_lines: list[str] = []
    # Active fence: (fence_char, fence_len, bq_depth, min_indent, inner_bq_depth)
    active_fence: tuple[str, int, int, int, int] | None = None
    # Active raw <pre> HTML block: outer bq_depth
    active_pre_bq: int | None = None
    in_comment = False
    can_start_indented_code = True
    list_indents: list[int] = []
    prev_bq_depth = 0
    idx = 0

    while idx < len(lines):
        line = lines[idx]

        if active_pre_bq is not None:
            got_bq, after_bq = _strip_bq_prefix(line, max_depth=active_pre_bq)
            if got_bq < active_pre_bq:
                active_pre_bq = None
                can_start_indented_code = True
                continue  # Re-process line outside the ended blockquote.
            close_match = PRE_BLOCK_CLOSE_RE.search(after_bq)
            if close_match is None:
                prose_lines.append("")
                idx += 1
                continue
            active_pre_bq = None
            trailing = after_bq[close_match.end() :]
            scanned_trailing, opened_comment = _scan_line_for_comment_open(trailing)
            if opened_comment:
                in_comment = True
            prose_lines.append("\x00" + scanned_trailing if scanned_trailing else "")
            can_start_indented_code = True
            idx += 1
            continue

        if active_fence is not None:
            fence_char, fence_len, fence_bq, min_indent, inner_bq = active_fence
            got_bq, after_bq = _strip_bq_prefix(line, max_depth=fence_bq)
            if got_bq < fence_bq:
                active_fence = None
                can_start_indented_code = True
                continue  # Re-process line outside the closed blockquote fence.
            indent, non_ws = _leading_indent(after_bq)
            if non_ws < len(after_bq) and min_indent > 0 and indent < min_indent:
                active_fence = None
                while list_indents and indent < list_indents[-1]:
                    list_indents.pop()
                can_start_indented_code = True
                continue  # Re-process line outside the ended list item.
            after_container = after_bq[non_ws:]
            rel_indent = indent - min_indent
            if inner_bq > 0:
                if non_ws == len(after_bq):
                    active_fence = None
                    can_start_indented_code = True
                    continue
                got_inner_bq, after_inner = _strip_bq_prefix(after_container, max_depth=inner_bq)
                if got_inner_bq < inner_bq:
                    active_fence = None
                    can_start_indented_code = True
                    continue
                inner_indent, inner_non_ws = _leading_indent(after_inner)
                rel_indent = inner_indent
                rest = after_inner[inner_non_ws:]
            else:
                rest = after_container
            if (
                rel_indent <= 3
                and re.match(rf"^{re.escape(fence_char)}{{{fence_len},}}[ \t]*$", rest)
                is not None
            ):
                active_fence = None
                can_start_indented_code = True
            prose_lines.append("")
            idx += 1
            continue

        if in_comment:
            end_pos = line.find("-->")
            if end_pos == -1:
                prose_lines.append("")
                idx += 1
                continue
            in_comment = False
            remainder = line[end_pos + 3 :]
            if not remainder.strip():
                prose_lines.append("")
                can_start_indented_code = True
                idx += 1
                continue
            line = remainder

        bq_depth, after_bq = _strip_bq_prefix(line)
        if bq_depth != prev_bq_depth:
            list_indents.clear()
            if bq_depth > prev_bq_depth:
                can_start_indented_code = True
            prev_bq_depth = bq_depth

        indent, non_ws = _leading_indent(after_bq)
        if non_ws == len(after_bq):
            prose_lines.append("")
            can_start_indented_code = True
            idx += 1
            continue

        rest = after_bq[non_ws:]

        # Pop ended list items when a non-blank line dedents after a block boundary.
        if can_start_indented_code:
            while list_indents and indent < list_indents[-1]:
                list_indents.pop()

        list_indent = list_indents[-1] if list_indents else 0

        # Check for indented code block before list markers when allowed.
        if can_start_indented_code and (indent - list_indent) >= 4:
            prose_lines.append("")
            can_start_indented_code = True
            idx += 1
            continue

        # Check for a fenced code block or raw <pre> HTML block
        # (both interrupt paragraphs and close deeper list items).
        eff_list_indents = list_indents
        while eff_list_indents and indent < eff_list_indents[-1]:
            eff_list_indents = eff_list_indents[:-1]
        eff_list_indent = eff_list_indents[-1] if eff_list_indents else 0
        if (indent - eff_list_indent) <= 3:
            fence = _try_parse_fence(rest)
            if fence is not None:
                list_indents = list(eff_list_indents)
                active_fence = (fence[0], fence[1], bq_depth, eff_list_indent, 0)
                prose_lines.append("")
                idx += 1
                continue
            if PRE_BLOCK_OPEN_RE.match(rest) is not None:
                list_indents = list(eff_list_indents)
                close_match = PRE_BLOCK_CLOSE_RE.search(rest)
                if close_match is None:
                    active_pre_bq = bq_depth
                    prose_lines.append("")
                else:
                    trailing = rest[close_match.end() :]
                    scanned_trailing, opened_comment = _scan_line_for_comment_open(trailing)
                    if opened_comment:
                        in_comment = True
                    prose_lines.append("\x00" + scanned_trailing if scanned_trailing else "")
                can_start_indented_code = True
                idx += 1
                continue

        # Parse successive same-line list markers and inner blockquotes before testing for a fence.
        consumed_line = False
        cur_indent = indent
        inner_bq = 0
        while (cur_indent - (eff_list_indent if inner_bq == 0 and cur_indent == indent else list_indent)) <= 3:
            list_match = LIST_MARKER_RE.match(rest)
            if list_match is not None and THEMATIC_BREAK_RE.match(rest) is None:
                marker = list_match.group("marker")
                after_marker = rest[len(marker) :]
                ws_cols, after_ws_idx = _leading_indent(
                    after_marker, start_col=cur_indent + len(marker)
                )
                item_rest = after_marker[after_ws_idx:]
                while list_indents and cur_indent < list_indents[-1]:
                    list_indents.pop()
                if ws_cols == 0:
                    new_list_indent = cur_indent + len(marker) + 1
                elif ws_cols >= 5:
                    # 5+ spaces after list marker starts an indented code block on the same line.
                    new_list_indent = cur_indent + len(marker) + 1
                    if not list_indents or list_indents[-1] != new_list_indent:
                        list_indents.append(new_list_indent)
                    prose_lines.append("")
                    can_start_indented_code = True
                    consumed_line = True
                    break
                else:
                    new_list_indent = cur_indent + len(marker) + ws_cols
                if not list_indents or list_indents[-1] != new_list_indent:
                    list_indents.append(new_list_indent)
                list_indent = new_list_indent
                cur_indent = new_list_indent
                rest = item_rest
                if not rest:
                    prose_lines.append("")
                    can_start_indented_code = True
                    consumed_line = True
                    break
                fence = _try_parse_fence(rest)
                if fence is not None:
                    active_fence = (fence[0], fence[1], bq_depth, list_indent, inner_bq)
                    prose_lines.append("")
                    consumed_line = True
                    break
                if PRE_BLOCK_OPEN_RE.match(rest) is not None:
                    close_match = PRE_BLOCK_CLOSE_RE.search(rest)
                    if close_match is None:
                        active_pre_bq = bq_depth
                        prose_lines.append("")
                    else:
                        trailing = rest[close_match.end() :]
                        scanned_trailing, opened_comment = _scan_line_for_comment_open(trailing)
                        if opened_comment:
                            in_comment = True
                        prose_lines.append("\x00" + scanned_trailing if scanned_trailing else "")
                    can_start_indented_code = True
                    consumed_line = True
                    break
                continue

            if list_indent > 0:
                added_bq, after_inner_bq = _strip_bq_prefix(rest)
                if added_bq > 0:
                    inner_bq += added_bq
                    inner_indent, inner_non_ws = _leading_indent(after_inner_bq)
                    if inner_non_ws == len(after_inner_bq):
                        prose_lines.append("")
                        can_start_indented_code = True
                        consumed_line = True
                        break
                    rest = after_inner_bq[inner_non_ws:]
                    if inner_indent >= 4:
                        prose_lines.append("")
                        can_start_indented_code = True
                        consumed_line = True
                        break
                    fence = _try_parse_fence(rest)
                    if fence is not None:
                        active_fence = (fence[0], fence[1], bq_depth, list_indent, inner_bq)
                        prose_lines.append("")
                        consumed_line = True
                        break
                    cur_indent = list_indent + inner_indent
                    continue
            break

        if consumed_line:
            idx += 1
            continue

        # Strip inline code and comments on this line; detect unclosed HTML comment.
        scanned_line, opened_comment = _scan_line_for_comment_open(rest)
        if opened_comment:
            in_comment = True
        prose_lines.append(scanned_line)

        if (
            ATX_HEADING_RE.match(rest)
            or THEMATIC_BREAK_RE.match(rest)
            or not scanned_line.strip(" \t\x00")
        ):
            list_indents = list(eff_list_indents)
            can_start_indented_code = True
        else:
            can_start_indented_code = False
        idx += 1

    return _strip_inline_code_and_comments("\n".join(prose_lines))


def _scan_line_for_comment_open(line: str) -> tuple[str, bool]:
    """Handle single-line HTML comments while ignoring `<!--` inside inline code spans."""
    out: list[str] = []
    i = 0
    n = len(line)
    while i < n:
        if line[i] == "\\" and i + 1 < n and line[i + 1] in ASCII_PUNCTUATION:
            out.append(line[i : i + 2])
            i += 2
            continue

        if line[i] == "`":
            j = i
            while j < n and line[j] == "`":
                j += 1
            ticks = j - i
            search = j
            matched_end = -1
            while search < n:
                if line[search] == "`":
                    run_end = search
                    while run_end < n and line[run_end] == "`":
                        run_end += 1
                    if run_end - search == ticks:
                        matched_end = run_end
                        break
                    search = run_end
                    continue
                search += 1
            if matched_end != -1:
                out.append(line[i:matched_end])
                i = matched_end
            else:
                out.append(line[i:j])
                i = j
            continue

        if line.startswith("<!--", i):
            end_pos = line.find("-->", i + 4)
            if end_pos == -1:
                return "".join(out), True
            out.append("\x00")
            i = end_pos + 3
            continue

        out.append(line[i])
        i += 1
    return "".join(out), False


def _parse_issue_number(raw_num: str) -> int | None:
    if not raw_num or raw_num.startswith("0") or len(raw_num) > MAX_ISSUE_NUMBER_DIGITS:
        return None
    return int(raw_num)


def _format_invalid_ref_token(raw_num: str) -> str:
    if len(raw_num) > MAX_ISSUE_NUMBER_DIGITS:
        return f"#{raw_num[:MAX_ISSUE_NUMBER_DIGITS]}... ({len(raw_num)} digits)"
    return f"#{raw_num}"


def _reference_pattern(server_url: str) -> re.Pattern[str]:
    escaped_server = re.escape(server_url.rstrip("/"))
    return re.compile(
        rf"(?<![A-Za-z0-9_-])"
        rf"(?:close[sd]?|fix(?:e[sd])?|refs?)"
        rf"(?:[ \t]*:[ \t]*|[ \t]+)"
        rf"(?:"
        rf"\[[^\]\n]+\]\({escaped_server}/"
        rf"(?P<md_repo>[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)/"
        rf"(?P<md_kind>issues|pull)/(?P<md_num>[0-9]+)/?(?:#[^)\s]*)?\)"
        rf"|"
        rf"{escaped_server}/"
        rf"(?P<url_repo>[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)/"
        rf"(?P<url_kind>issues|pull)/(?P<url_num>[0-9]+)/?(?:#[A-Za-z0-9_.-]+)?(?![0-9A-Za-z_/-])"
        rf"|"
        rf"(?P<q_repo>[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)#(?P<q_num>[0-9]+)(?![0-9A-Za-z_/-])"
        rf"|"
        rf"#(?P<l_num>[0-9]+)(?![0-9A-Za-z_/-])"
        rf")",
        re.IGNORECASE,
    )


def extract_references(
    body: str, repo: str, server_url: str = DEFAULT_SERVER_URL
) -> list[IssueReference]:
    """Extract Closes, Fixes, and Refs issue references from PR prose."""
    cleaned = strip_markdown_non_prose(body)
    pattern = _reference_pattern(server_url)
    repo_lower = repo.lower()
    refs: list[IssueReference] = []

    for match in pattern.finditer(cleaned):
        raw = match.group(0)
        if match.group("md_num") is not None:
            ref_repo = match.group("md_repo")
            raw_num = match.group("md_num")
            kind = "pull" if match.group("md_kind").lower() == "pull" else "issue"
        elif match.group("url_num") is not None:
            ref_repo = match.group("url_repo")
            raw_num = match.group("url_num")
            kind = "pull" if match.group("url_kind").lower() == "pull" else "issue"
        elif match.group("q_num") is not None:
            ref_repo = match.group("q_repo")
            raw_num = match.group("q_num")
            kind = "issue"
        else:
            ref_repo = repo
            raw_num = match.group("l_num")
            kind = "issue"

        refs.append(
            IssueReference(
                raw=raw,
                repo=ref_repo,
                raw_number=raw_num,
                number=_parse_issue_number(raw_num),
                kind=kind,
                is_same_repo=ref_repo.lower() == repo_lower,
            )
        )

    return refs


def make_github_fetcher(api_url: str, token: str | None) -> Fetcher:
    base = api_url.rstrip("/")

    def fetch(path: str) -> ApiResponse:
        url = f"{base}/{path.lstrip('/')}"
        headers = {
            "Accept": "application/vnd.github+json",
            "X-GitHub-Api-Version": "2022-11-28",
            "User-Agent": "opendyv-linked-issue-check",
        }
        if token:
            headers["Authorization"] = f"Bearer {token}"
        req = urllib.request.Request(url, headers=headers, method="GET")
        try:
            with urllib.request.urlopen(req, timeout=REQUEST_TIMEOUT_SECONDS) as resp:
                raw = resp.read().decode("utf-8")
                try:
                    return ApiResponse(status=resp.status, payload=json.loads(raw))
                except json.JSONDecodeError as exc:
                    return ApiResponse(
                        status=resp.status,
                        payload=None,
                        error=f"invalid JSON from GitHub API ({path}): {exc}",
                    )
        except urllib.error.HTTPError as exc:
            body_text = ""
            try:
                body_text = exc.read().decode("utf-8", errors="replace").strip()
            except Exception:
                pass
            detail = f"HTTP {exc.code}"
            if body_text:
                try:
                    msg = json.loads(body_text).get("message")
                    if isinstance(msg, str) and msg:
                        detail = f"HTTP {exc.code}: {msg}"
                except json.JSONDecodeError:
                    pass
            return ApiResponse(status=exc.code, payload=None, error=detail)
        except Exception as exc:
            return ApiResponse(status=0, payload=None, error=str(exc))

    return fetch


def verify_pull_request(
    repo: str,
    pr_number: int,
    fetcher: Fetcher,
    server_url: str = DEFAULT_SERVER_URL,
) -> CheckResult:
    """Fetch PR metadata and verify its linked issue reference(s)."""
    pr_resp = fetcher(f"repos/{repo}/pulls/{pr_number}")
    if pr_resp.status != 200 or not isinstance(pr_resp.payload, dict):
        reason = pr_resp.error or f"HTTP {pr_resp.status}"
        return CheckResult(
            ok=False,
            summary=f"Could not read pull request #{pr_number} from GitHub API ({reason}).",
            api_error=True,
        )

    pr_data = pr_resp.payload
    user = pr_data.get("user")
    if is_exempt_author(user):
        login = user["login"]
        return CheckResult(
            ok=True,
            summary=f"Exempt automated pull request from {login}; skipping linked issue check.",
            exempt=True,
        )

    body = pr_data.get("body")
    if body is None:
        body = ""
    elif not isinstance(body, str):
        return CheckResult(
            ok=False,
            summary=f"Unexpected pull request body type for #{pr_number}.",
            api_error=True,
        )

    refs = extract_references(body, repo=repo, server_url=server_url)
    same_repo_refs = [ref for ref in refs if ref.is_same_repo]
    cross_repo_refs = [ref for ref in refs if not ref.is_same_repo]

    if not same_repo_refs:
        details: list[str] = []
        if cross_repo_refs:
            others = ", ".join(
                sorted(
                    {
                        f"{ref.repo}{_format_invalid_ref_token(ref.raw_number)}"
                        for ref in cross_repo_refs
                    }
                )
            )
            details.append(
                f"Found only cross-repository reference(s) ({others}); "
                f"this pull request must link an issue in {repo}."
            )
        return CheckResult(
            ok=False,
            summary=(
                f"Missing a linked issue reference in {repo}. "
                "Add Closes #N, Fixes #N, or Refs #N in the pull request description."
            ),
            details=tuple(details),
        )

    # Deduplicate same-repo targets while preserving encounter order.
    seen_targets: list[tuple[str, int | None, str]] = []
    seen_keys: set[tuple[str, str]] = set()
    for ref in same_repo_refs:
        key = (ref.raw_number, ref.kind)
        if key not in seen_keys:
            seen_keys.add(key)
            seen_targets.append((ref.raw_number, ref.number, ref.kind))

    unique_issue_numbers = {
        num for _, num, kind in seen_targets if kind == "issue" and num is not None
    }
    if len(unique_issue_numbers) > MAX_REFERENCES:
        return CheckResult(
            ok=False,
            summary=(
                f"Too many issue references to verify ({len(unique_issue_numbers)} > "
                f"limit {MAX_REFERENCES})."
            ),
        )

    verified: list[int] = []
    invalid_reasons: list[str] = []

    for raw_num, num, kind in seen_targets:
        token = _format_invalid_ref_token(raw_num)
        if kind == "pull":
            invalid_reasons.append(f"{token} is a pull request URL, not an issue.")
            continue
        if num is None or num <= 0:
            invalid_reasons.append(f"{token} is not a valid issue number.")
            continue

        resp = fetcher(f"repos/{repo}/issues/{num}")
        if resp.status in {404, 410}:
            invalid_reasons.append(f"#{num} does not exist in {repo}.")
            continue
        if resp.status != 200 or not isinstance(resp.payload, dict):
            reason = resp.error or f"HTTP {resp.status}"
            return CheckResult(
                ok=False,
                summary=f"Could not verify issue #{num} via GitHub API ({reason}).",
                api_error=True,
            )

        issue_data = resp.payload
        if issue_data.get("pull_request") is not None:
            invalid_reasons.append(f"#{num} is a pull request, not an issue.")
            continue
        returned_num = issue_data.get("number")
        if (
            not isinstance(returned_num, int)
            or isinstance(returned_num, bool)
            or returned_num != num
        ):
            return CheckResult(
                ok=False,
                summary=f"GitHub API returned unexpected issue metadata for #{num}.",
                api_error=True,
            )

        verified.append(num)

    if invalid_reasons:
        return CheckResult(
            ok=False,
            summary=f"Invalid linked issue reference(s) for {repo}.",
            details=tuple(invalid_reasons),
            verified_issues=tuple(verified),
        )

    linked_list = ", ".join(f"#{num}" for num in verified)
    return CheckResult(
        ok=True,
        summary=f"Verified linked issue(s) in {repo}: {linked_list}.",
        verified_issues=tuple(verified),
    )


def format_guidance(
    result: CheckResult, repo: str, server_url: str = DEFAULT_SERVER_URL
) -> str:
    guide_url = f"{server_url.rstrip('/')}/{repo}/blob/main/{CONTRIBUTING_PATH}"
    lines = [result.summary]
    for detail in result.details:
        lines.append(f"- {detail}")
    if not result.api_error:
        lines.extend(
            [
                "",
                "Every pull request must reference an existing issue in this repository.",
                f"1. Search existing issues or open one in {repo} before submitting changes.",
                "2. Add `Closes #<number>`, `Fixes #<number>`, or `Refs #<number>` in the "
                "pull request description outside HTML comments and code blocks.",
                "3. Save the updated description to re-run this check automatically.",
                f"See the contribution guide: {guide_url}",
            ]
        )
    return "\n".join(lines)


def write_step_summary(
    summary_path: str | None,
    result: CheckResult,
    repo: str,
    server_url: str = DEFAULT_SERVER_URL,
) -> None:
    if not summary_path:
        return
    guide_url = f"{server_url.rstrip('/')}/{repo}/blob/main/{CONTRIBUTING_PATH}"
    lines = ["### Linked issue check", ""]
    if result.ok:
        lines.append(result.summary)
    else:
        lines.append(result.summary)
        if result.details:
            lines.append("")
            for detail in result.details:
                lines.append(f"- {detail}")
        if not result.api_error:
            lines.extend(
                [
                    "",
                    "Every pull request must reference an existing issue in this repository:",
                    "",
                    f"1. Search existing issues or open one in `{repo}`.",
                    "2. Add `Closes #<number>`, `Fixes #<number>`, or `Refs #<number>` in the "
                    "pull request description (outside HTML comments and code blocks).",
                    "3. Save the edited description to re-run this check automatically.",
                    "",
                    f"See [{CONTRIBUTING_PATH}]({guide_url}) for the contributor workflow.",
                ]
            )
    lines.append("")
    with open(summary_path, "a", encoding="utf-8") as handle:
        handle.write("\n".join(lines))


def load_event_target(
    event_path: str | None, repo_env: str | None
) -> tuple[str, int]:
    if not event_path:
        raise RuntimeError("GITHUB_EVENT_PATH is not set.")
    raw = Path(event_path).read_text(encoding="utf-8")
    event = json.loads(raw)
    if not isinstance(event, dict):
        raise RuntimeError("GitHub event payload is not a JSON object.")

    pr = event.get("pull_request")
    pr_num = pr.get("number") if isinstance(pr, dict) else None
    if not isinstance(pr_num, int) or isinstance(pr_num, bool) or pr_num <= 0:
        raise RuntimeError("GitHub event payload has no valid pull_request.number.")

    repo = repo_env
    if not repo:
        repo_obj = event.get("repository")
        if isinstance(repo_obj, dict) and isinstance(repo_obj.get("full_name"), str):
            repo = repo_obj["full_name"]
    if not repo or "/" not in repo:
        raise RuntimeError("Could not determine repository name from event or environment.")

    return repo, pr_num


def main(argv: list[str] | None = None) -> int:
    _ = argv
    server_url = (os.environ.get("GITHUB_SERVER_URL") or DEFAULT_SERVER_URL).rstrip("/")
    api_url = (os.environ.get("GITHUB_API_URL") or DEFAULT_API_URL).rstrip("/")
    token = os.environ.get("GH_TOKEN") or os.environ.get("GITHUB_TOKEN")
    summary_path = os.environ.get("GITHUB_STEP_SUMMARY")

    try:
        repo, pr_number = load_event_target(
            os.environ.get("GITHUB_EVENT_PATH"),
            os.environ.get("GITHUB_REPOSITORY"),
        )
    except Exception as exc:
        print(f"::error::Linked issue check misconfigured: {exc}", file=sys.stderr)
        return 1

    fetcher = make_github_fetcher(api_url=api_url, token=token)
    result = verify_pull_request(
        repo=repo,
        pr_number=pr_number,
        fetcher=fetcher,
        server_url=server_url,
    )
    write_step_summary(summary_path, result, repo=repo, server_url=server_url)

    if result.ok:
        print(result.summary)
        return 0

    guide_url = f"{server_url}/{repo}/blob/main/{CONTRIBUTING_PATH}"
    error_parts = [result.summary, *result.details]
    if not result.api_error:
        error_parts.append(f"See {guide_url}")
    annotation = " ".join(part.replace("\n", " ") for part in error_parts)
    print(f"::error::{annotation}")
    print(format_guidance(result, repo=repo, server_url=server_url), file=sys.stderr)
    return 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
