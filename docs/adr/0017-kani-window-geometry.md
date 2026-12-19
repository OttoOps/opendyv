# 0017. Check window geometry with Kani on Linux

Date: 2026-12-19

Status: Proposed

## Context

App Lens clips visible windows to a display. Privacy masks use the same
rectangles to limit a spotlight and test whether a point is covered.
An inclusive right edge adds a column. Dropping an overlap of area one
loses a pixel. A rectangle can start at a negative coordinate or end
beyond the largest signed coordinate.

## Decision

Verify the production methods in `opendyv-platform` with two
`#[cfg(kani)]` harnesses and no input assumptions. Specify membership
using signed offsets from the origin. Specify each shared span by
subtracting the distance between the origins from the earlier length,
then limiting what remains to the later length.

Run the pinned verifier in the existing Linux platform check on relevant
pull requests and merge groups, on every push to `main`, and on
scheduled and manual runs. A pull request can merge without being up to
date with `main`, so the push run checks the combined code. Reuse the
Linux image from [ADR-0001](0001-linux-ci-image.md) and keep the
verifier, nightly and build output outside the stable build cache.

## Consequences

In the local Linux image with downloaded crates cached and four CPUs,
the first run took 107 seconds: 11 seconds of setup, 80 seconds building
with Kani's compiler and 15 seconds of proofs. With 16 CPUs it took 77
seconds. Three warm runs took 15 to 16 seconds, almost all of it in the
intersection proof.

The proofs rejected both edge regressions described above in a temporary
copy. A separate check of the numeric area against a widened product
exceeded 90 seconds. The two checks here cover point membership and the
returned intersection. They leave the numeric area, floating-point
scaling and desktop backends to the platform tests and lab scenarios.
