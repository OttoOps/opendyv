# 0026. Judge each CI leg by its own conclusion

Date: 2026-12-22

Status: Proposed

## Context

The required `check` job read `needs.<job>.result` for the platform, release
build, proof and lab smoke jobs. Three of those are matrix jobs. A GitHub user
[reports](https://github.com/orgs/community/discussions/211624) that the
result is `success` when one matrix leg was cancelled because no runner picked
it up. `check` would then pass although, for example, `check (macos-15)` never
ran. GitHub has not confirmed the report, and it has not been seen in this
repository.

## Decision

`check` keeps its `needs.<job>.result` tests. It then runs
`.github/scripts/required_legs.py`, which lists the jobs of the current run
attempt through the Actions API and requires `success` from every planned leg:

- each `check (<os>)` and `release build (<os>)`,
- the X11 and Wayland lab smoke, and
- the window geometry proofs, when they are in scope.

**The plan has one source.** The script reads the same `changes` outputs that
build the matrices, so a pull request without macOS expects no macOS leg. The
lab smoke sessions became an output for this. A change that needs no leg
passes without calling the API.

**A leg that ended without success fails at once.** A leg that is missing or
unfinished is read up to six times, 10 seconds apart. In five re-runs from
2026-12-21 and 2026-12-22, GitHub listed each leg from the earlier attempt
again under the new one with its old conclusion, but up to 12 seconds after
the attempt started.

**API failures fail closed.** Each call is tried five times. If the API stays
down, `check` fails and has to be run again.

`lab smoke GNOME (ubuntu-latest)` is not in the plan, so its result still
doesn't block a merge.

## Consequences

`check` now checks out the repository, needs `actions: read`, and depends on
the Actions API for changes that need CI. Renaming a job without
changing the script fails `check` on the pull request that does it. A new
required job has to be added to the script as well as to `needs`.
