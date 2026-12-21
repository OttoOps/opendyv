# 0019. Count active AI reviews of the head commit

Date: 2026-12-21

Status: Proposed

## Context

The gate read all four reviewers but only checked CodeRabbit for formal
requests for changes. It could accept a dismissed Copilot review or pass
a commit that Copilot had rejected. A later Codex summary for an older
commit could also hide unresolved findings on the head.

## Decision

Adopt the verdict order from [Inspan PR 1480](https://github.com/OttoOps/inspan/pull/1480).
Read all pages of reviews together. For each supported bot, keep the latest
approval, request for changes or dismissal on the current commit. A comment
cannot clear a rejection. Copilot also submits reviews as comments, so
distinguish a completed review from a service limit.

A request for changes or a blocking provider result wins over any pass.
Keep OpenDyv's distinction between unresolved Codex findings and a failed
attempt to run Codex. Use the most recently updated summary for this head.
Keep the existing checks for HeyDeer findings that mention service limits.

Use `AI_REVIEWER` to order retry suggestions and decide which reviewers must
report throttling before the first-party fallback applies. Keep the gate
inline so the job that writes statuses never runs code from a PR checkout.
The offline tests extract the same shell program from the workflow.

## Consequences

A maintainer can ask another reviewer to cover a throttled provider without
changing repository settings. An unlisted reviewer can also block a merge.
The gate waits if it cannot read the data needed to pass. Human skips,
release automation, fork handling and required code owner approval remain
as described in the [contribution guide](../../.github/CONTRIBUTING.md#ai-review).
