# 0023. Build the CI release binary in its own job

Date: 2026-12-22

Status: Proposed

## Context

The platform check ran Clippy, the tests and `cargo build --release` one
after the other. On a pull request on 2026-12-22 the Windows check took 437
seconds, 130 of them in the release build. The build shares nothing with the
other steps except the downloaded crates.

`release.yml` also builds each platform on pull requests that change the
application, with the `dist` profile. Those jobs are not in the required
`check`, and the workflow skips some changes that CI checks, so they do not
replace the release build in CI.

## Decision

On Linux and Windows, build the release binary in a `release-build` job
beside the platform check. The required `check` job fails unless both pass.
On macOS the build stays a step of the platform check. A second macOS job
would hold another of the few macOS runners the organization shares.

## Consequences

The Linux and Windows checks end about 100 to 130 seconds sooner, and each
uses one more hosted runner. The release build has a cache of its own, so
the platform cache no longer holds release dependencies.
