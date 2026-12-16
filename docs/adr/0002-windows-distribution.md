# 0002. Keep Store submissions separate from portable Windows releases

Date: 2026-12-15

Status: Proposed

## Context

The updater expects a versioned ZIP with a specific executable path.
Microsoft signs MSIX packages for Store distribution. Portable executables
need their own Authenticode signature. Both channels should share the
tested x64 build without requiring a paid signing subscription.

## Decision

Package the same MSVC binary with the Windows SDK. Reserve the Store's
fourth version field and add one to the Cargo major version so that
0.x releases have a positive first field and 1.0 still sorts after 0.x.
Keep the unsigned submission artifact outside the public release file set.
Use Windows package identity to select Store-managed updates.

For portable releases, isolate the SignPath submitter in a tag-only job.
Enable it after Foundation approval. Require a trusted publisher and a
timestamp before packaging the signed executable. Hash and attest the
final ZIP. A failed signing request blocks the release.

## Consequences

Partner Center certification and SignPath approval are independent.
New release tags can ship the existing portable ZIP during enrollment.
An accepted Store submission can lag the matching GitHub release.
The package version mapping must remain monotonic.
