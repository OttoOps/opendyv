# Contributing

Bug reports, fixes, tests, documentation, and platform improvements for Linux
(Wayland and X11), Windows, and macOS are welcome. See the
[roadmap](https://github.com/OttoOps/opendyv#roadmap) for desktop coverage
and outstanding checks. CLI flags, crate APIs and internal wire adapters can
change during `0.x`. Start with the
[contribution guide](https://github.com/OttoOps/opendyv/blob/main/.github/CONTRIBUTING.md).
It covers the DCO signoff every commit carries (`git commit -s`), how pull
requests merge with rebase, and what stays out of code, fixtures, and docs.

Report vulnerabilities privately through the
[security policy](https://github.com/OttoOps/opendyv/blob/main/.github/SECURITY.md).
Participation follows the
[Code of Conduct](https://github.com/OttoOps/opendyv/blob/main/.github/CODE_OF_CONDUCT.md).
The code is under the
[Apache 2.0 license](https://github.com/OttoOps/opendyv/blob/main/LICENSE).

## Checks

Run the checks CI runs, from the repository root:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
docs/build.sh
```

To run the isolated Linux X11 and Wayland lab smoke tests locally, see
[Validation lab](validation-lab.md). When changing `.github/workflows/`, run
`actionlint`, `bash .github/scripts/test_ai_review_gate.sh` and
`python3 -B -m unittest discover -s .github/scripts -p 'test_*.py'`.

## This site

`docs/build.sh` builds this site into `docs/book/` with mdBook 0.5.4. CI builds
it on every pull request in `.github/workflows/pages.yml`, checks its links
with lychee, and deploys it to GitHub Pages from `main`.

The chapter pages live under `docs/src/` and are ordered in
`docs/src/SUMMARY.md`. `docs/src/protocol.md` and `docs/src/validation-lab.md`
include `docs/protocol.md` and `docs/validation-lab.md` directly so the
repository files and published site stay in sync.
