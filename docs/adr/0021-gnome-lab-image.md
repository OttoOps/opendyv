# 0021. Publish the GNOME lab image from main

Date: 2026-12-21

Status: Proposed

## Context

[ADR-0010](0010-gnome-lab-portal-and-ci.md) runs the GNOME session in CI and
builds its Ubuntu 26.10 image on the runner every time. Over six runs on
`main` from 2026-12-20 to 2026-12-21 that build took 143 to 192 seconds of a
job that took 228 to 297 seconds. Its inputs rarely change.
[ADR-0001](0001-linux-ci-image.md) already stages, tests and promotes the
Ubuntu 24.04 image from `main`.

## Decision

Give `lab/ci-image` an optional `gnome` argument and publish the GNOME image
to the same package, `ghcr.io/ottoops/opendyv-lab`, under tags that start
with `gnome-`. A tag hashes `lab/Containerfile.gnome`,
`lab/install-deps.sh` and `.cargo-lane/golden-setup.sh`, plus the runner UID
and GID. Pushes to `main` build missing tags, and the Monday and manual runs
refresh them.

The GNOME image has its own `candidate-image-gnome` and
`publish-image-gnome` jobs. Promotion waits for `lab smoke GNOME` on the
staged digest. The required `check` job depends on none of them, so ADR-0010's
rule that GNOME does not block a merge stands. A job that cannot pull the
published tag builds the image, as before. When `main` has staged a
candidate, the smoke must pull that exact digest, and a failed pull fails
the job, so the promoted image is always the one that was tested.

## Consequences

An ordinary run pulls the image instead of building it. A change to the
image's inputs still builds it on the pull request, and again on `main` to
publish it. The Cargo cache key now holds the image ID, as it does for the
other image, so the Monday refresh starts one new GNOME cache.
