# 0005. Check macOS on pull requests only when the diff can differ there

Date: 2026-12-16

Status: Accepted

## Context

CI stopped checking macOS during Linux bring-up
([#15](https://github.com/OttoOps/opendyv/issues/15)), and
`opendyv-platform` and `opendyv-auth` kept their macOS code unchecked.
inspan checked macOS on every code pull request until its release tags
waited about 15 minutes for a macOS runner behind open pull requests
(inspan ADR-0026). Many opendyv pull requests change protocol,
transceiver, procedure or lab code with no OS branch, which builds and
runs the same on Linux and macOS.

## Decision

Port inspan's `.github/scripts/macos_scope.py`. It reads the diff from the
pull request's base and prints whether the change needs macOS. A changed
file needs macOS when:

- it is `ci.yml`, `release.yml`, the script itself, or any `build.rs`,
- its path names macOS (`macos`, `darwin`, `apple`, `launchd`, a `.plist`),
  or
- its base or head version contains `target_os`, `target_vendor`,
  `target_family`, `target_arch`, `consts::OS`, `consts::ARCH`, or a `cfg`
  whose condition names `unix`.

A git error counts as needing macOS. opendyv adds to inspan's rule:

- `unix` and `target_family`, because opendyv's unix-only code calls
  `libc`, whose constants and functions differ between Linux and macOS,
- `target_arch` and `consts::ARCH`, because `macos-15` is the only arm64
  row, and
- every `build.rs`, because `opendyv-app`'s build script branches on the
  target.

`release.yml` is on the list for the release workflow, which can use the
same script for its darwin builds.

The `changes` job in `ci.yml` runs the script's tests, then sets the
`platform` matrix from its answer: Linux and Windows always, and
`check (macos-15)` when the pull request or merge group needs macOS. The
`code` path filter still decides whether the platform job runs at all, so
a change it skips, such as one to docs or to `release.yml` alone, runs no
platform row. The runner image stays pinned to `macos-15`, as in inspan,
so an image upgrade is a reviewed change. Pushes to `main`, the Monday
schedule and manual runs have no base and always check macOS. inspan
checks `main` on Linux only; opendyv keeps macOS there to catch what the
scope misses. When `release.yml` builds macOS again, tags build it
without the scope.

The aggregate `check` job is unchanged. It passes when every row in the
matrix passes, so a pull request without the macOS row stays green and a
failing macOS row fails it.

## Consequences

Of the 48 code commits among the last 60 on `main`, 31 would have run
the macOS row, against 24 under inspan's rule.
A macOS-only break in a file with no OS branch, such as a dependency's
macOS bug pulled in through `Cargo.lock`, first shows on the push to
`main` or the Monday run, not on the pull request. A large file with one
OS branch sends every change to it to macOS.
