# Contributing to opendyv

Bug reports, fixes, tests, documentation, and platform improvements for Linux
(Wayland and X11), Windows, and macOS are welcome. opendyv is an early-stage
prototype, so the CLI flags, crate APIs, and internal wire adapters can still
change.

Participation follows the [Code of Conduct](CODE_OF_CONDUCT.md). Report
suspected vulnerabilities through the private route in the
[security policy](SECURITY.md).

## Contributor signoff

Every human author, the maintainer included, must certify their contributions
under the [Developer Certificate of Origin 1.1](https://developercertificate.org/).
Read it before adding a `Signed-off-by` trailer to each commit you author:

```sh
git commit -s -m "fix: describe the change" --trailer "Github-Issue:#123"
```

Leave out the issue trailer when no issue applies.

**Your identity.** `-s` records your name and email from Git configuration, so
check that they identify you before committing. The signoff is a public, lasting
record, and a GitHub noreply email is acceptable when it matches your commit
identity. A DCO signoff is a rights attestation. It is separate from a
cryptographic commit signature and from GitHub's Verified badge.

**What you certify.** By signing off, you certify that you may submit the work
under the project's [Apache 2.0 license](../LICENSE). The Code of Conduct keeps its
CC BY-SA 4.0 license. Confirm any employer permission you need. Preserve
third-party licenses and attribution, and raise unclear rights with the
maintainer before you submit the material.

**AI-assisted contributions.** A human must review the result, its sources and
licenses, and their own authority to submit it, then authorize their own
signoff. A tool must not add someone else's certification without that
authorization.

**Co-authors.** Each human co-author must add their own signoff as well as any
`Co-authored-by` credit.

**Fixing a missing signoff.** If your latest commit lacks your signoff and you
can make the certification:

```sh
git commit --amend --no-edit --signoff
git push --force-with-lease
```

For several unsigned commits, use an interactive rebase to edit and sign only
the commits you can certify, then push with `--force-with-lease`. Coordinate
before rewriting a shared contribution branch. Keep the original authors and
their signoffs, and never sign for someone else. Published `main` history is
not rewritten.

**Before merge.** The DCO check must pass alongside CI. It checks that every
commit in the PR has a `Signed-off-by` matching its author's email; bot commits
are exempt. Commits made in GitHub's web editor require a signoff too.

## How changes land

Pull requests merge with **Rebase and merge**: your commits are replayed onto
`main` one by one, with no merge commit, and history stays linear. So each
commit in your branch should stand on its own:
- a Conventional Commit subject,
- a signoff,
- a build that passes.

Squash fixup commits yourself before review ends.

## Releases

You do not bump the version or push tags. On every push to `main`,
[release-plz](https://release-plz.dev) opens or updates a
`chore: release vX.Y.Z` pull request that bumps `Cargo.toml` and adds the
release to `CHANGELOG.md`, from the Conventional Commit subjects since the
last tag. While the version is `0.x`, `feat` or a breaking change (`!` or a
`BREAKING CHANGE:` footer) bumps the minor version and anything else the
patch. From `1.0`, a breaking change bumps the major version. Merging
that pull request tags the release, and the tag starts the release
workflow, which builds and publishes it.

## What this project will and will not take

opendyv is a local, user-controlled cross-platform Rust client for OpenAI
Skydive. Changes that weaken `--dry-run` safety guarantees, inject desktop
input outside an active user-initiated session, exfiltrate credentials or
screen frames to unintended endpoints, or require non-open proprietary binaries
in the repository will be closed.

Keep these out of code, fixtures, docs and issue text:
- OAuth tokens, JWTs, `~/.codex/auth.json` contents, and `$OPENDYV_ACCESS_TOKEN`,
- machine-specific absolute paths,
- email addresses and account identifiers,
- personal data or real desktop screenshots containing private information,
- private repository names.

Test fixtures use made-up values and synthetic payloads.

## Find or propose work

Search [existing issues](https://github.com/OttoOps/opendyv/issues)
before opening one. Describe the problem you want to solve and how someone can
reproduce it. Discuss the approach in an issue before implementing a
substantial feature or a change to:
- the Skydive wire protocol types or command DSL (`opendyv-protocol`),
- OAuth credential discovery and backend clients (`opendyv-auth`),
- WebRTC signaling or peer connection behavior (`opendyv-transceiver`),
- platform screen capture or input injection (`opendyv-platform`),
- CLI subcommands or GUI architecture (`opendyv-app`).

Small fixes and documentation changes can go straight to a pull request.

Look for work in issues labeled
[good first issue](https://github.com/OttoOps/opendyv/labels/good%20first%20issue)
or [help wanted](https://github.com/OttoOps/opendyv/labels/help%20wanted).
Comment on an issue you plan to take so others can coordinate with you. New bug
reports and feature requests start with `needs-triage`, and maintainers handle
the triage labels.

## Development setup

**Requirements.** Use Linux, Windows or macOS, Git, and a stable Rust toolchain
supporting edition 2024. CI runs formatting, clippy, workspace tests, and
release builds on Linux, Windows, and macOS. To change workflows, also install
[actionlint](https://github.com/rhysd/actionlint).

On Debian/Ubuntu Linux, install the native libraries required for Wayland, X11,
PipeWire, D-Bus, ALSA, OpenH264/bindgen, and EGL:

```sh
sudo apt-get update
sudo apt-get install -y \
  pkg-config libdbus-1-dev libxcb1-dev libxcb-shm0-dev libxcb-randr0-dev \
  libxrandr-dev libpipewire-0.3-dev libclang-dev libasound2-dev libxdo-dev \
  libegl1-mesa-dev libxkbcommon-dev libwayland-dev
```

**Get the code.** Fork the repository, clone your fork, and create a branch:

```sh
git clone https://github.com/YOUR_USERNAME/opendyv.git
cd opendyv
git remote add upstream https://github.com/OttoOps/opendyv.git
git switch -c fix/describe-the-change
```

**Offline development.** Unit tests in `opendyv-protocol`, `opendyv-auth`,
`opendyv-transceiver`, and `opendyv-platform` run offline without live Skydive
credentials or a display server. Use `cargo run -- exec ... --dry-run` or
`cargo run -- run ... --dry-run` to test command handling safely without
injecting pointer or keyboard events.

## Make and check your change

Keep a pull request focused on one change and match the surrounding style. For
a behavior change, add a regression test that exercises what a caller can
observe: a protocol serialization/parsing round-trip, a signaling URL
normalization, a coordinate mapping, or a CLI/auth behavior.

Run the checks CI runs, from the repository root:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
actionlint                          # when you change a workflow
bash .github/scripts/test_ai_review_gate.sh  # offline gate tests
```

`cargo fmt --all` applies the formatting rather than just reporting it.

The offline gate tests require Bash 4+, jq, Python 3.8+ and `cmark-gfm`
0.29.0.gfm.13, the version Ubuntu 26.04 ships. Ubuntu 24.04 ships an older
parser that treats some HTML comments as visible text.

For documentation-only changes, check the examples and links, and say that no
code tests were needed.

## Submit a pull request

1. Use a short, imperative Conventional Commit subject of 50 characters or
   less, such as `fix: handle Wayland scale factor in display lookup`. When a
   commit addresses an issue, add its trailer with
   `git commit -s --trailer "Github-Issue:#123"`.
2. Push your branch to your fork and open a PR against
   `OttoOps/opendyv`'s `main` branch. Draft PRs are useful for work that
   needs early feedback.
3. Explain the change, link the issue, and list the checks you ran. Use
   `Closes #123` only when the PR fully addresses that issue.
4. Keep your branch current with `main` and respond to review comments. Before
   merge, the DCO check and CI must pass and review conversations must be
   resolved.

Discuss the code and its behavior respectfully. Be specific when reporting a
problem or suggesting a change, and allow time for maintainer review.

## AI review

Merging into `main` needs the `ai-review` status to pass. The `ai-review gate`
workflow sets it on the head commit from the configured AI reviewer: pending
until that reviewer has accepted the head commit, success once it has, and
failure if it rejects it. A push resets it to pending. The workflow passes
release pull requests from `ottoops-release-bot`, whose changes were reviewed
before they merged. When the reviewer is unavailable, a maintainer adds the
`ai-review-skip` label to pass the check, or, on a pull request from a fork,
comments `/ai-review skip`.

For either skip, the gate checks that the person who last added the label or
posted the command has write, maintain or admin permission on the repository.
Edit your own comment if you need to change it. The gate ignores edits by
anyone else, actions by bots or through GitHub Apps, and skips whose author
or permission it cannot verify. It logs why it ignored the skip and continues
with the other checks.

The repository variable `AI_REVIEWER` picks one reviewer or a comma-separated
fallback chain (for example `heydeer,coderabbit` or
`heydeer,coderabbit,codex,copilot`), defaulting to `heydeer` when unset.
Any reviewer in the chain passing on the head commit passes `ai-review` as
long as no reviewer in the chain rejected that commit. When every reviewer in
the chain is verified as credit-limited or rate-limited on the head commit,
the gate passes automatically for first-party same-repository pull requests
whose description carries a `Reviewed with review-loop: <N> rounds with ...`
line with at least one round. Start the line in the first column of a
top-level Markdown paragraph and write the reviewer name in plain text.
The gate uses `cmark-gfm` to exclude code blocks, raw HTML blocks, comments
and image descriptions.
The runner installs `cmark-gfm` on demand. If it cannot parse the description,
the status stays pending. A closing fence must use the same character at
least as many times as the opening fence, with up to three leading spaces
and only spaces or tabs after it. External and fork pull requests never use
this fallback.

- `heydeer`: [HeyDeer](https://heydeer.ai/) reviews pull requests that are
  ready for review, and again after each push, up to five automatic reviews per
  pull request; `@heydeer review` reviews the latest commit and
  `@heydeer full review` the whole pull request. It skips pull requests from
  forks unless a maintainer asks it to review. It posts findings as a review
  with inline comments and reports on its `HeyDeer Review` check run. The
  status passes when that check succeeds on the head commit. A failed check
  blocks the pull request unless HeyDeer reports only an explicit service
  limit, such as "Insufficient credits" or "Rate limit exceeded". A finding
  about quota or rate limits still blocks the pull request. A skipped or
  cancelled review leaves the status pending unless HeyDeer reports exhaustion
  and a fallback applies. The gate also recognizes HeyDeer's insufficient
  credits marker on skipped and action-required checks. HeyDeer reads `AGENTS.md`
  and `CLAUDE.md` from the pull request and `REVIEW.md` from `main`; its other
  settings are in the HeyDeer app.
- `coderabbit`: [CodeRabbit](https://www.coderabbit.ai/) automatic reviews
  are off in `.coderabbit.yaml`. When `AI_REVIEWER` includes `coderabbit`,
  comment `@coderabbitai review` to request a review of the latest commit.
  The status passes when CodeRabbit approves the head commit. Only
  Major and Critical findings block: it requests changes for those and
  approves once its threads are resolved. Minor and Trivial findings are
  advisory. To have it review again from scratch, a member of the OttoOps
  organization comments `@coderabbitai full review`.
- `codex`: [Codex code review](https://learn.chatgpt.com/docs/third-party/github)
  comments with P0 and P1 findings and keeps a summary comment that records
  which commit it reviewed. The status passes once that review of the head
  commit has finished; comment `@codex review` to ask again.
- `copilot`: [GitHub Copilot code review](https://docs.github.com/en/copilot/using-github-copilot/code-review/using-copilot-code-review)
  posts its review as `copilot-pull-request-reviewer[bot]`. The status passes
  once that review of the head commit is submitted.

To switch automatic reviews, turn them on for the new reviewer
(`reviews.auto_review.enabled` in `.coderabbit.yaml`, Codex code review in the
Codex settings, or the review schedule in HeyDeer) and off for the old one.
Every reviewer's inline comments are review conversations, so resolve each one,
with a fix or a reply, before merge.

Changes to the CodeRabbit configuration, `AGENTS.md`, and `.github/`, which
holds the CI workflows and `CODEOWNERS`, also need approval from a code owner
listed in `.github/CODEOWNERS`.

Repository admins are bypass actors on the `main` ruleset and can merge
without a passing `ai-review` status.
