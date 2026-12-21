# 0022. Cache release dependencies from main

Date: 2026-12-21

Status: Proposed

## Context

`release.yml` compiled every dependency for every target on each tag and
pull request. The Windows build was the slowest, at 524 seconds on v0.43.0
and 603 on v0.42.0. In three measured Windows builds, the dependencies took
266 to 317 of 483 to 541 seconds. Most of the rest is thin LTO of the final
binary, which no dependency cache can skip.

GitHub scopes a cache to the ref that saved it. A tag can read caches from
the default branch but not from another tag. It evicts the least recently
used caches once a repository holds more than 10 GB, and this one held
11.7 GB.

## Decision

A `dist-cache` job in `release.yml` runs on every push to `main`. For each
release target it looks up the cache for the current dependencies and
toolchain. If there is one, the job ends without downloading it. If not, it
builds from nothing and saves the result. The `build` job restores that
cache on tags and pull requests and never saves one.

CI builds its dev and test profiles without debug information, which it
stored in the caches and never used: a panic message names its file and line
without it, and CI does not set `RUST_BACKTRACE`.

## Consequences

In a trial on a scratch branch, the restored Windows build job took 347
seconds and the Linux one 233. Only the workspace crates compiled.

The four release caches add about 2 GB. Leaving out debug information
removes about 0.6 GB, so one full set is about 6 GB and the set that `main`
uses fits under the limit. A dependency or toolchain change starts a new set
and lets the old one be evicted.

After a dependency or Rust update, builds are slower until `dist-cache` has
finished on `main`.

A release binary now links dependency code that an earlier `main` run
compiled. Only runs on `main` can write a cache that a tag reads, so a pull
request cannot plant one, but every job that runs on `main` is trusted with
the contents of a release.
