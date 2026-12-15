# 0001. Share the validation lab image across Linux CI jobs

Date: 2026-12-15

Status: Accepted

## Context

The Linux platform and lab smoke jobs installed overlapping Ubuntu packages
on every fresh runner. Package downloads alone consumed over 13 minutes of a
15-minute lab timeout in one run. The local lab image already includes the
native libraries, display services, Rust, Clippy and rustfmt.

## Decision

Run both jobs through `lab/container` on standard hosted Linux runners.
Publish the dependency image to GHCR from main. Key it by its build inputs
and runner identity, and refresh it weekly. Use local builds on a pull miss
so changes to those inputs can run before publication. Keep write permission
in the publisher and run tests as the runner user.

## Consequences

Each runner downloads one image. The platform check also downloads the lab
runtime packages, but shares one tested environment with both display
sessions. The CI binary now targets the lab's Ubuntu 24.04 base. The
distribution release workflow is independent. See the
[validation lab](../validation-lab.md) for refresh and fallback behavior.
