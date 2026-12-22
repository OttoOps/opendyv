# 0006. Sign and notarize every macOS release binary

Date: 2026-12-16

Status: Proposed

## Context

Since [#199](https://github.com/OttoOps/opendyv/issues/199), release tags
build macOS archives. They covered `aarch64-apple-darwin` and
`x86_64-apple-darwin` up to v0.43.2, and only `aarch64-apple-darwin` after it
([ADR-0024](0024-release-builds-on-main.md)). Gatekeeper
refuses an unsigned binary from a browser download until the user strips
its quarantine attribute. macOS records screen recording, accessibility
and microphone grants against the code signature, and an ad-hoc signature
changes with every build, so a grant made to an unsigned binary does not
survive an update. inspan already signs and notarizes its macOS builds with
a Developer ID in the OttoOps Apple team.

## Decision

Port inspan's `sign-macos` job into `release.yml`. On `v*` tags, `build`
uploads each darwin archive as `unsigned-<archive>`, which `checksums` and
`publish` never download. `sign-macos` runs in the `macos-signing`
environment and handles every darwin archive in one job, because each needs
only about 40 seconds and macOS runners are scarce. It signs with the
hardened runtime, a timestamp and the identifier `com.ottoops.opendyv`,
notarizes each binary with `notarytool`, waits for Gatekeeper to report
`Notarized Developer ID` for each, and uploads the signed archives under
their normal names. `checksums` needs it to succeed on tags and accepts
`skipped` only off tags.

Portable Windows signing waits for `SIGNPATH_ENABLED`, as
[ADR-0002](0002-windows-distribution.md) records, but macOS signing has no
switch. A tag run with any of the six Apple secrets missing fails before
`publish`.

The binary carries one entitlement,
`com.apple.security.device.audio-input`, in
`packaging/macos/opendyv.entitlements`. The hardened runtime blocks Core
Audio input without it, so `cpal` would record silence. The rest needs
none:

- `xcap` captures through CoreGraphics and `enigo` posts CGEvents. Both
  need only the user's Screen Recording and Accessibility grants, and the
  hardened runtime has no entitlement for either.
- Nothing generates code at run time, so the JIT and unsigned executable
  memory entitlements stay off.
- OpenH264 builds from source and links statically. glutin loads OpenGL
  through AppKit, from Apple-signed system frameworks. Nothing loads a
  library signed by another team, so library validation stays on.
- `opendyv-auth` reads `~/.codex/auth.json` and starts the `codex` CLI as
  a child process. Neither needs an entitlement outside the App Sandbox,
  and the binary does not opt into the sandbox, so outgoing network
  connections need none either.

Pull requests that need macOS sign a copy of the arm64 build ad hoc with
the same entitlements and the hardened runtime, and run it.

## Consequences

Until the maintainer creates the Apple organization secrets and the
`macos-signing` environment, every `v*` tag run fails before `publish`.
Developer ID signing and notarization depend on the Apple Developer
Program membership staying active. A new capability that needs an
entitlement, such as the camera, changes the plist in the same pull
request as the code.
