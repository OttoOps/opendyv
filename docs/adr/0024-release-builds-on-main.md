# 0024. Build a release on main before its tag

Date: 2026-12-22

Status: Proposed

## Context

v0.43.2 took 512 seconds from tag to publish. About 290 of those went to
compiling, and its Intel macOS build waited 114 seconds for a runner. The
release pull request had held exactly the tagged tree for almost two hours.
inspan builds that tree on `main` ahead of time (its ADR-0100).

GitHub scopes a cache to the ref that saved it, and anyone who can push a
branch can save a cache on it. A build on the release pull request itself
could link code from such a cache, so its archives must not be published.

## Decision

**Build.** After release-plz refreshes its pull request,
`release-plz.yml` looks for a `release-plz-*` branch that is one commit on
top of this push and passes `is_release_bump.py`. It builds every target
from that commit with `release-build.yml` and uploads an artifact named
after the commit's tree. A newer push cancels an older build of the same
version, and a push that `main` has already moved past builds nothing.

**Publish.** The tag run finds the `release-plz.yml` run on `main` for the
tag's parent commit. It publishes that run's archives only if the run holds
the artifact named after the tagged tree and an archive for every target. It
waits for build jobs that are queued or running, which are ahead of any the
tag could queue itself. In every other case, including an API
failure, it builds for itself with the same workflow file.

**Stay on the tag.** Signing, the Microsoft Store package, checksums,
attestation and publishing run on the tag. The Store package takes its
identity from repository variables, so a `store-package` job packs it from
the archive. The build still packs and checks a disposable one.

**Dependency cache.** This replaces the `dist-cache` job of
[ADR-0022](0022-release-dependency-cache.md) on pushes that build a release.
The build restores that cache, and saves it when there is none. `dist-cache`
moves to `release-plz.yml` and runs only when a push has no release to
build, so no push compiles the dependencies twice. A push that `main` has
moved past leaves the cache to the newer one.

**Targets.** `release_targets.py` lists the targets once for the jobs that
build, promote, sign and checksum them. Releases stop including an Intel macOS
archive after v0.43.2, because building it on `main` would double the macOS
runner time below and the organization shares about five macOS runners. Intel
Macs need a build from source. `opendyv update` keeps its Intel target name, so
an installed Intel copy reports that the release has no archive for it and
changes nothing.

## Consequences

Replaying the 49 releases before this change, 18 came late enough after the
previous push to skip compiling, and 30 would have found the build part
done. The mean saving is about 155 seconds.

A push to `main` that refreshes the release pull request now holds one macOS
runner for about 200 seconds. In that replay, macOS release builds rise from
7 minutes per release with both targets to 13 with Apple silicon alone,
because a release follows four or five pushes on average. With the Intel
target they would take 29.

The attestation names the tag run, which vouches for archives that it
matched to the tagged tree. Archives from `main` are kept for seven days. A
release merged later than that builds on the tag.
