# Contributing to opendyv

Bug reports, fixes, tests, documentation, and platform improvements for Linux
(Wayland and X11), Windows, and macOS are welcome. See the
[roadmap](../README.md#roadmap) for desktop coverage and outstanding checks.
CLI flags, crate APIs and internal wire adapters can change during `0.x`.

Participation follows the [Code of Conduct](CODE_OF_CONDUCT.md). Report
suspected vulnerabilities through the private route in the
[security policy](SECURITY.md).

Our [contributors list](CONTRIBUTORS.md) recognizes code, documentation,
tests, and bug diagnoses. You can receive credit even if another fix lands
first. Tell us in your issue or pull request how you'd like to be listed
or if you'd prefer to opt out.

## Contributor signoff

Every human author, the maintainer included, must certify their contributions
under the [Developer Certificate of Origin 1.1](https://developercertificate.org/).
Read it before adding a `Signed-off-by` trailer to each commit you author:

```sh
git commit -s -m "fix: describe the change" --trailer "Github-Issue:#123"
```

Include a `Github-Issue:#<number>` trailer on every commit for the existing
issue your pull request addresses (automated release and Dependabot pull
requests are exempt).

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

**Fixing a missing signoff.** Start with a clean working tree and coordinate
before rewriting a shared branch. Sign only your own commits that you can
certify. Keep the original authors and their signoffs. Never rewrite published
`main` history.

Save the original tip with `git branch before-signoff`. If only the latest
commit needs your signoff, amend it directly. This preserves both parents of
a merge commit.

```sh
git commit --amend --no-edit --signoff
```

For older commits, run `git rebase -i --rebase-merges <base>`, replacing
`<base>` with the commit where your branch diverged. Mark ordinary commits
that need your signoff with `edit`. For a merge that needs your signoff, add
a `break` line immediately after its `merge` line. At each stop, amend as
above and run `git rebase --continue`.

Git recreates merges during the rebase, so you may need to reapply conflict
resolutions or edits you made in a merge. Review the history with
`git log --graph` and run `git diff --exit-code before-signoff HEAD`. Push
with `git push --force-with-lease` only after you confirm the merges are intact
and the diff is empty.

**Before merge.** The DCO check must pass alongside CI. Each commit you
author needs a `Signed-off-by` trailer that matches your author email, including
merge commits and commits you make in GitHub's web editor. Use
`git merge --signoff` when you create a merge commit.

For a bot exemption, GitHub must verify the signature and identify the author
as a bot. The committer must be the same bot or GitHub's `web-flow` account.

During a `merge_group` run, the check also exempts verified merge commits that
GitHub creates as `web-flow` on the queue's first-parent chain. This exemption
requires the queue's merge-commit strategy. It doesn't cover squash or rebase
commits. If GitHub can't confirm an exemption, the commit needs a matching
signoff.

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
workflow. It signs and publishes the archives that `main` already built from
that pull request, or builds them itself when there are none
([ADR-0024](../docs/adr/0024-release-builds-on-main.md)).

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

Ask questions and float early ideas in
[Discussions](https://github.com/OttoOps/opendyv/discussions). Work that
someone is going to build needs an issue.

Every pull request must reference an existing issue in `OttoOps/opendyv`,
including small fixes and documentation changes. Only automated release pull
requests from `ottoops-release-bot` (`release-plz`) and dependency updates from
`dependabot` are exempt. Unlinked pull requests fail the `linked issue` check
and may be closed or held until an issue is opened and triaged.

Search [existing issues](https://github.com/OttoOps/opendyv/issues)
before opening one. Describe the problem you want to solve and how someone can
reproduce it. Discuss the approach in an issue before implementing a
substantial feature or a change to:
- the Skydive wire protocol types or command DSL (`opendyv-protocol`),
- OAuth credential discovery and backend clients (`opendyv-auth`),
- WebRTC signaling or peer connection behavior (`opendyv-transceiver`),
- platform screen capture or input injection (`opendyv-platform`),
- CLI subcommands or GUI architecture (`opendyv-app`).

**Claim and coordinate before coding.** Look for available work in issues
labeled [ready](https://github.com/OttoOps/opendyv/labels/ready),
[good first issue](https://github.com/OttoOps/opendyv/labels/good%20first%20issue),
or [help wanted](https://github.com/OttoOps/opendyv/labels/help%20wanted).
Before starting work on an issue:

1. Check the issue's assignees, labels, comments, and [open pull requests](https://github.com/OttoOps/opendyv/pulls?q=is%3Apr+is%3Aopen)
   (including draft pull requests) to make sure nobody is already working on it.
2. Comment on the issue to claim it so a maintainer can assign it to you and
   mark it `claimed`.
3. If you want early feedback or want to signal active progress, open a draft
   pull request linked to the issue (`Refs #123`) early so maintainers, other
   contributors, and automation can coordinate instead of duplicating work.

**Issue status and coordination labels.** Maintainers manage triage and status
labels and assign contributors after they comment on an issue:

- `needs-triage`: New bug reports and feature requests awaiting maintainer review.
- `ready`: Maintainers have triaged the issue and it is available to claim.
- `claimed`: A contributor has claimed the issue (used alongside GitHub issue
  assignment); coordinate with them before starting work.
- `needs-info`: Waiting for clarification or reproduction details from the
  reporter or contributor.
- `blocked`: Work cannot proceed until a dependency or obstacle is resolved.
- `blocked: external`: Work is waiting on a dependency outside this repository.

## Development setup

**Requirements.** Use Linux, Windows or macOS, Git, and stable Rust 1.95 or
later. CI checks formatting, runs Clippy and the workspace tests, builds
the release binary, and runs the isolated Linux X11 and Wayland lab smoke
tests (`lab-smoke` on `ubuntu-latest`; see
[docs/validation-lab.md](../docs/validation-lab.md)). It checks Linux and
Windows on every code change, and macOS when the change can behave
differently there ([ADR-0005](../docs/adr/0005-macos-ci-scope.md)). To
change workflows, also install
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
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
actionlint                          # when you change a workflow
bash .github/scripts/test_ai_review_gate.sh  # offline gate tests
python3 -B -m unittest discover -s .github/scripts -p 'test_*.py'  # CI script and workflow tests
```

`cargo fmt --all` applies the formatting rather than just reporting it.

When changing `WindowRect` geometry or its proofs, run `lab/container kani`
on x86-64 Linux. With the native build dependencies installed, `lab/kani`
runs the same [window geometry proofs](../docs/validation-lab.md#window-geometry-proofs).

The offline gate tests require Bash 4+, jq, Python 3.8+ and `cmark-gfm`
0.29.0.gfm.13, the version Ubuntu 26.04 ships. Ubuntu 24.04 ships an older
parser that treats some HTML comments as visible text.

To run the Linux lab smoke tests locally (matching the `lab-smoke` CI job),
use `lab/container x11` and `lab/container wayland` (or `lab/smoke x11` and
`lab/smoke wayland` after `lab/install-deps.sh` on Ubuntu 24.04). CI runs
the GNOME session as its own job, `lab smoke GNOME (ubuntu-latest)`, which
does not block a merge, so run `lab/container gnome` when you change it. See
[docs/validation-lab.md](../docs/validation-lab.md) for details.

For documentation-only changes, check the examples and links, and say that no
code tests were needed.

## Submit a pull request

1. Use a short, imperative Conventional Commit subject of 50 characters or
   less, such as `fix: handle Wayland scale factor in display lookup`. Add the
   signoff and issue trailer to every commit with
   `git commit -s --trailer "Github-Issue:#123"`.
2. Push your branch to your fork and open a PR against
   `OttoOps/opendyv`'s `main` branch. Draft PRs are useful for early feedback
   and signaling active work on a claimed issue, and they still require a
   linked issue reference.
3. Explain the change, link an existing issue in `OttoOps/opendyv` outside HTML
   comments and code blocks (`Closes #123`, `Fixes #123`, or `Refs #123`), and
   list the checks you ran. Use `Closes #123` or `Fixes #123` only when the PR
   fully addresses that issue; use `Refs #123` for partial progress or when the
   issue closes after delivery.
   If you use someone else's code, diagnosis, or test results, credit them
   under **Contribution provenance** and link to the original issue, pull
   request, or commit, even if their pull request closed without merging.
4. Keep your branch current with `main` and respond to review comments. Before
   merge, the `linked issue` check, DCO check, `ai-review`, and CI must pass
   and review conversations must be resolved.

Discuss the code and its behavior respectfully. Be specific when reporting a
problem or suggesting a change, and allow time for maintainer review.

### Agent-opened pull requests

GitHub blocks a pull request's submitter from choosing **Approve** or
**Request changes** on their own pull request. Because changes under `.github/`,
`AGENTS.md`, and CodeRabbit configuration require code-owner approval from
`.github/CODEOWNERS`, an agent pull request opened under a maintainer's
personal GitHub login prevents that maintainer from completing formal review.

Commits on an agent-opened pull request carry the human contributor's
configured Git author and authorized DCO `Signed-off-by` trailer, as described
in [Contributor signoff](#contributor-signoff). The pull request on GitHub must
be submitted by the `ottoops-agents` GitHub App. Each GitHub query reports
that bot identity in its own format: GraphQL `viewer.login` and REST
`pulls/<number>` `.user.login` report `ottoops-agents[bot]` (with REST
`.user.type` as `Bot`), GraphQL `pullRequest.author` reports `login` as
`ottoops-agents` with `__typename` as `Bot`, and `gh pr view --json author`
reports `login` as `app/ottoops-agents` with `is_bot` as `true`.

Wrong-author pull requests happen when an agent bypasses the App-routed `gh`
path:

- Calling a server-side MCP or IDE pull request tool such as
  `pull_request_create`, directly or through a wrapper, runs outside the agent
  shell's `gh` shim and uses whatever GitHub credential the server holds, which
  submits under a human login when the server is authenticated as a human
  account.
- Running `gh` in a PTY-backed agent shell with `GH_PROMPT_DISABLED` unset and
  no `remote.<name>.gh-resolved` Git config entry can cause a `gh` shim that
  defers interactive remote selection to fall through to a personal `gh` login
  when the repository is inferred from the working directory.
- Leaving `GH_TOKEN` or `GITHUB_TOKEN` set to a personal token overrides the
  `gh` shim.

Follow this bot-only submission sequence for every agent-opened pull request:

1. **Verify the bot identity on the creation path before opening.** Check that
   `GH_TOKEN` and `GITHUB_TOKEN` do not inject a human token, then query
   GraphQL `viewer` through the same `gh` binary, non-interactive flags, and
   explicit repository that `gh pr create` will use:

   ```sh
   GH_PROMPT_DISABLED=1 GH_REPO=OttoOps/opendyv \
     gh api graphql -f query='{ viewer { login } }' --jq .data.viewer.login < /dev/null
   ```

   Require the exact output `ottoops-agents[bot]`. A generic HTTP 403 from
   `gh api user` (`Resource not accessible by integration`) proves only that
   the endpoint refused the credential; it does not identify which bot or app
   owns the token, and it says nothing about a separate MCP tool. A successful
   `git push` proves only that Git had push credentials, such as SSH keys or a
   Git credential helper; it does not identify which GitHub account will submit
   the pull request.

   Stop before creating the pull request if the `viewer` query returns anything
   other than `ottoops-agents[bot]`, exits nonzero, or cannot be run on the
   tool you are required to use. Report the blocker instead. Never open a test
   pull request to check which account is active, and never fall back to a
   human GitHub account.

2. **Open the pull request through the verified `gh` path.** Do not use
   `pull_request_create` or another server-side creation tool unless you can
   verify that tool itself submits as `ottoops-agents[bot]`. Push the branch,
   then open the pull request with `GH_PROMPT_DISABLED=1`, explicit
   `--repo OttoOps/opendyv`, and `< /dev/null`:

   ```sh
   GH_PROMPT_DISABLED=1 gh pr create \
     --repo OttoOps/opendyv \
     --base main \
     --head <branch> \
     --title "<Conventional Commit title>" \
     --body-file <body-file> < /dev/null
   ```

   Use `--head <branch>` for a branch pushed directly to `OttoOps/opendyv`. If
   the branch lives in a fork instead, pass `--head <fork-owner>:<branch>` so
   `gh` targets the fork branch.

   Pass `GH_PROMPT_DISABLED=1`, an explicit repository (`--repo OttoOps/opendyv`
   or `GH_REPO=OttoOps/opendyv`), and `< /dev/null` on follow-up `gh` write
   commands in PTY-backed agent shells, such as `gh api graphql` review-thread
   replies or `gh pr edit`, so they stay on the App token.

3. **Verify the resulting pull request author immediately.** Read the created
   pull request back through `gh`:

   ```sh
   GH_PROMPT_DISABLED=1 gh pr view <number> --repo OttoOps/opendyv \
     --json author --jq '{login: .author.login, is_bot: .author.is_bot}' < /dev/null
   ```

   Confirm `login` is `"app/ottoops-agents"` and `is_bot` is `true`. The REST
   endpoint `repos/OttoOps/opendyv/pulls/<number>` reports `.user.login` as
   `"ottoops-agents[bot]"` and `.user.type` as `"Bot"`, and GraphQL
   `pullRequest.author` reports `login` as `"ottoops-agents"` with `__typename`
   as `"Bot"`. Because the bot submits the pull request, a human maintainer
   remains eligible to submit **Approve** or **Request changes** on GitHub. If
   the created pull request shows a human login, stop and report the mismatch
   immediately.

## AI review

Merging into `main` needs the `ai-review` status to pass. The `ai-review gate`
workflow evaluates the head commit on each push. The status stays pending
until a supported reviewer accepts or rejects the commit. One pass suffices
unless any reviewer rejects it. The workflow passes release pull requests
from `ottoops-release-bot`, whose changes were reviewed before they merged,
and pull requests opened by Dependabot, which need no AI review.
When the reviewer is unavailable, a maintainer adds the
`ai-review-skip` label to pass the check, or, on a pull request from a fork,
comments `/ai-review skip`.

On a pull request from a fork, reviewer comments, check runs and the
`ai-review relay` workflow set the status. GitHub may hold the gate's own
`pull_request` and `pull_request_review` runs for a maintainer's approval. A
held run that nobody approves, for example because the pull request merged
first, expires and shows as a failed run with no jobs. It does not change
`ai-review`. The relay finds the pull request by its head commit. When more
than one open pull request has that commit, it sets the status to pending, and
a maintainer settles it.

For either skip, the gate checks that the person who last added the label or
posted the command has write, maintain or admin permission on the repository.
Edit your own comment if you need to change it. The gate ignores edits by
anyone else, actions by bots or through GitHub Apps, and skips whose author
or permission it cannot verify. It logs why it ignored the skip and continues
with the other checks.

The gate reads all four supported reviewers, `heydeer`, `coderabbit`, `codex`
and `copilot`, on every run, so a review a maintainer requests later counts as
soon as it lands. An approval from any of them passes the head commit unless
a reviewer requests changes or reports a blocking finding or check failure.
The latest approval, request for changes or dismissal on that commit replaces
the same bot's previous decision. A dismissal clears it. A comment cannot
clear a request for changes. Reviews of older commits never count. If review
data is unavailable, the gate waits for the next event before granting a pass.

For example, if only HeyDeer is configured and it runs out of credits, a
CodeRabbit approval passes the head. A Copilot request for changes on that
commit blocks it even if the pull request qualifies for the review-loop
fallback. See [ADR 0019](../docs/adr/0019-ai-review-verdicts.md).

The repository variable `AI_REVIEWER` names one reviewer or a comma-separated
chain (for example `heydeer,coderabbit` or
`heydeer,coderabbit,codex,copilot`), defaulting to `heydeer` when unset. It
sets the order the gate reports reviewers in and the reviewer it waits for,
not which reviews count. While nothing has passed, the pending status names
the first reviewer in the chain that is still to review. When the reviewers in
the chain are credit-limited, rate-limited or not reviewing the pull request,
it names one that can run instead, such as `try codex (@codex review)`, taking
the chain first and then `heydeer`, `coderabbit`, `codex` and `copilot`.
When every reviewer in the chain is verified as credit-limited or rate-limited
on the head commit and the pull request cannot use the review-loop fallback
below, the pending status names a reviewer outside the chain to ask. When every
reviewer in the chain is verified as credit-limited or rate-limited on the head
commit, the gate passes automatically for first-party same-repository pull
requests whose description carries a `Reviewed with review-loop: <N> rounds with ...`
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
  and a fallback applies. A review skipped because the pull request is
  excluded by HeyDeer's automatic review filters means HeyDeer is not
  reviewing it: the status waits for another reviewer and names one to ask.
  This does not count as a service limit, so the review-loop fallback does
  not apply. The gate also recognizes HeyDeer's insufficient
  credits marker on skipped and action-required checks. HeyDeer reads `AGENTS.md`
  and `CLAUDE.md` from the pull request and `REVIEW.md` from `main`; its other
  settings are in the HeyDeer app.
- `coderabbit`: [CodeRabbit](https://www.coderabbit.ai/) automatic reviews
  are off in `.coderabbit.yaml`. Comment `@coderabbitai review` to request a
  review of the latest commit. A successful check alone cannot pass the gate.
  CodeRabbit contributes a pass when it approves the head commit. A failed
  `CodeRabbit` check or a request for changes blocks it. CodeRabbit
  requests changes for Major and Critical findings and
  approves once its threads are resolved. Minor and Trivial findings are
  advisory. To have it review again from scratch, a member of the OttoOps
  organization comments `@coderabbitai full review`.
- `codex`: [Codex code review](https://learn.chatgpt.com/docs/third-party/github)
  comments with P0 and P1 findings and keeps a summary comment that records
  which commit it reviewed. The gate uses the most recently updated summary
  for the head commit. A completed review passes when all findings are
  resolved. Unresolved findings block the commit. A failed or cancelled
  attempt supplies no verdict. A service limit in an edited summary counts
  for the commit that summary identifies. A separate notice must be at
  least as recent as the commit and its latest summary. Comment
  `@codex review` to ask again.
- `copilot`: [GitHub Copilot code review](https://docs.github.com/en/copilot/using-github-copilot/code-review/using-copilot-code-review)
  posts its review as `copilot-pull-request-reviewer[bot]`. A submitted comment
  review passes unless Copilot still requests changes. A notice that
  Copilot could not review the pull request or any files leaves an earlier
  verdict in place. Without one, errors and file-count limits leave the
  gate waiting. Only an explicit service limit in the opening sentence
  of a failure notice or a standalone limit message counts as throttling.
  A review discussing rate limits still counts. Pending and dismissed
  reviews supply no pass.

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
