# 0020. Run the Kani proofs in their own CI job

Date: 2026-12-21

Status: Proposed

## Context

[ADR-0017](0017-kani-window-geometry.md) runs the window geometry proofs as
a step of the Linux platform check. Over six runs on `main` from
2026-12-20 to 2026-12-21 that step took 155 to 213 seconds of a job that
took 471 to 613 seconds. The Linux check was the slowest job in every run,
so the proofs set the length of the whole workflow. They share nothing
with the other steps except the image and the downloaded crates.

## Decision

Run `lab/container kani` in its own `kani` job. The `changes` job decides
when it runs, by the same rules as before: a relevant pull request or merge
group, every push to `main`, and scheduled and manual runs. The required
`check` job fails unless the proofs pass, or `changes` said that they were
not needed and they were skipped.

This replaces the sentence in ADR-0017 that puts the verifier in the
platform check. The rest of ADR-0017 stands.

## Consequences

The Linux check loses the proof time and the proofs run beside it. The job
pulls the Linux image and downloads the crates once more, and uses one more
runner. It restores no build cache, because the Kani build output was never
in it.
