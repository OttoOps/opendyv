# Contributors

Thank you to the people who build and maintain opendyv.

- Paul Otto created the [original Rust client](https://github.com/OttoOps/opendyv/commit/3da65ce4bbe2926175719d7f6c7ee2956920eafd) and maintains the project.
- Nicholas Skaggs added [opt-in Perfuncted input for X11 and Wayland](https://github.com/OttoOps/opendyv/pull/44).
- Falk Pfisterer [diagnosed a Windows build failure and tested a fix](https://github.com/OttoOps/opendyv/pull/141) with MSVC,
  and [vectorized frame resampling](https://github.com/OttoOps/opendyv/pull/145), cutting it by about 5x.
- emptygpt [fixed intermittent Wayland input startup failures](https://github.com/OttoOps/opendyv/pull/262)
  by waiting for EIS input devices that arrive late.
- kanalia7355 [made starting `pf` retry on ETXTBSY](https://github.com/OttoOps/opendyv/pull/321)
  to fix a flaky perfuncted test, and added `SpawnPreflight` safety rechecks and a regression test.
- MzaGuille [diagnosed the MCP timeout](https://github.com/OttoOps/opendyv/issues/339)
  and added [opt-in idle completion for Skydive tasks](https://github.com/OttoOps/opendyv/pull/344).

## Keeping this list current

Credit code, documentation, tests, and bug diagnoses. If someone verifies
a fix and another pull request lands first, credit the work they did.

Add one entry per person, including co-authors. Use their preferred public
name or GitHub handle, describe their work, and link to the relevant issue,
pull request, or commit. Leave out email addresses.

To add missing credit, change your name, or remove your entry, open a
[pull request](CONTRIBUTING.md#submit-a-pull-request).
