#!/usr/bin/env python3
"""Fail unless every CI leg this change needs succeeded in this run attempt.

GitHub can report `success` for a matrix job with a leg that no runner picked
up, so the `check` job judges each leg by its own conclusion (ADR-0026). The
expected legs come from the outputs of the `changes` job that plan the matrix
jobs.

A re-run lists the legs it carries over some seconds after it starts, so a leg
that is missing or unfinished is read again before it counts as a failure.
"""

from __future__ import annotations

import json
import os
import time
from typing import Any

from release_ahead import api, say

READS = 6
READ_SECONDS = 10
PER_PAGE = 100
MISSING = "missing"
UNSETTLED = {MISSING, "in_progress", "pending", "queued", "requested", "waiting"}
FLAG = {"true": True, "false": False}


def required() -> list[str]:
    legs = []
    if FLAG[os.environ["CODE"]]:
        legs += [f"check ({row['os']})" for row in json.loads(os.environ["PLATFORMS"])]
        legs += [f"release build ({row['os']})" for row in json.loads(os.environ["RELEASE_BUILDS"])]
        legs += [f"lab smoke {session} (ubuntu-latest)" for session in json.loads(os.environ["LAB_SESSIONS"])]
    if FLAG[os.environ["PROOFS"]]:
        legs.append("window geometry proofs")
    return legs


def attempt_jobs() -> list[dict[str, Any]]:
    run = f"repos/{os.environ['GITHUB_REPOSITORY']}/actions/runs/{os.environ['GITHUB_RUN_ID']}"
    path = f"{run}/attempts/{os.environ['GITHUB_RUN_ATTEMPT']}/jobs?per_page={PER_PAGE}"
    jobs: list[dict[str, Any]] = []
    page = 1
    while True:
        answer = api(f"{path}&page={page}")
        jobs += answer["jobs"]
        if not answer["jobs"] or len(jobs) >= answer["total_count"]:
            return jobs
        page += 1


def unmet(legs: list[str], jobs: list[dict[str, Any]]) -> dict[str, str]:
    states: dict[str, str] = {}
    for leg in legs:
        found = [job["conclusion"] or job["status"] for job in jobs if job["name"] == leg] or [MISSING]
        if bad := [state for state in found if state != "success"]:
            states[leg] = bad[0]
    return states


def main() -> int:
    legs = required()
    if not legs:
        say("this change needs no leg")
        return 0
    for left in reversed(range(READS)):
        try:
            states = unmet(legs, attempt_jobs())
        except RuntimeError as error:
            print(f"::error::cannot read this run's jobs: {error}")
            return 1
        if not states:
            say(f"succeeded: {', '.join(legs)}")
            return 0
        if not left or not UNSETTLED.issuperset(states.values()):
            break
        say(f"reading again in {READ_SECONDS} s: {states}")
        time.sleep(READ_SECONDS)
    for leg, state in states.items():
        print(f"::error::{leg} did not succeed: {state}")
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
