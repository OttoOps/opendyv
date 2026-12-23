# Code signing policy

opendyv connects your desktop to Skydive for screen sharing, voice input,
annotations and optional keyboard and mouse control. To download the
portable client, open the [latest release](https://github.com/OttoOps/opendyv/releases/latest)
and choose `SHA256SUMS` and either the Windows x64 ZIP or the macOS archive
for your Mac.

Verify the archive checksum and build provenance, following the
[Windows](getting-started.md#windows-zip) or
[macOS](getting-started.md#macos-archive) steps, before running a download.
These checks cover the archive. Windows checks the Authenticode signature on
the executable separately, and macOS checks the Developer ID signature and
notarization on the binary.

## Portable Windows releases

The portable ZIP contains an **unsigned** `opendyv.exe`. The project
[closed the SignPath proposal](https://github.com/OttoOps/opendyv/issues/197)
and keeps Authenticode signing disabled. Verify the [ZIP checksum and build
provenance](getting-started.md#windows-zip) before running the executable.
The [Microsoft Store package](getting-started.md#microsoft-store) is
separate, and Microsoft signs it.

The release workflow retains an optional [SignPath.io](https://signpath.io/)
step. If enabled after approval, it would use a certificate held by
[SignPath Foundation](https://signpath.org/). OttoOps maintains the project.

- The [project maintainer](https://github.com/potto007) maintains the source and release
  workflow, reviews external contributions and approves signing requests.
- Contributors propose changes through pull requests. Only the Windows
  executable from a tagged build would be submitted for signing.
- The release process requires a valid, timestamped Foundation signature
  when signing is enabled. A failed request stops publication.

From the extracted directory, inspect the executable in PowerShell.

```powershell
Get-AuthenticodeSignature .\opendyv.exe | Format-List Status,SignerCertificate,TimeStamperCertificate
```

Current releases report `NotSigned`. If a future release advertises SignPath
signing, expect `Valid`, a SignPath Foundation signer and a timestamp.
If any are missing from such a release, stop and check the release notes.

## macOS releases

The v0.24.0 archives contain unsigned binaries.
[v0.28.0](https://github.com/OttoOps/opendyv/releases/tag/v0.28.0) was the
first published release with signed, notarized binaries for both Apple
silicon and Intel. v0.43.2 was the last release with an Intel binary. On each
`v*` tag, the workflow signs the Apple silicon binary with a Developer ID
certificate from the OttoOps Apple team, under the hardened runtime and the
identifier `com.ottoops.opendyv`, then has Apple notarize it. The workflow
publishes the release only after Gatekeeper accepts the binary as
notarized. Unlike Windows signing, macOS signing has no switch, so a tag
that cannot sign its macOS binary publishes no release.

The binary holds one entitlement, `com.apple.security.device.audio-input`.
Without it, the hardened runtime blocks microphone input and voice sessions
record silence. Screen capture and input injection rely on your Screen
Recording and Accessibility grants, and the hardened runtime has no
entitlement for either.
[ADR-0006](https://github.com/OttoOps/opendyv/blob/main/docs/adr/0006-macos-release-signing.md)
explains why the binary needs no other entitlement.

From the extracted directory, check the signature, the signer and
Gatekeeper's verdict.

```sh
codesign --verify --strict --verbose=2 opendyv
codesign -dv opendyv 2>&1 | grep -E '^(Identifier|Authority|TeamIdentifier)='
spctl --assess --type open --context context:primary-signature -vv opendyv
```

For a signed release, the first command reports `valid on disk` and
`satisfies its Designated Requirement`. The second prints
`Identifier=com.ottoops.opendyv`, an `Authority=Developer ID Application:`
line that ends with a team ID in parentheses, and a `TeamIdentifier=` line
with the same team ID. Every signed release carries the same team ID. The
third prints `accepted` and `source=Notarized Developer ID`. A bare binary
can't carry a stapled notarization ticket, so Gatekeeper fetches the ticket
from Apple online the first time it checks the binary. If any check fails,
stop and check the release notes.

### Permissions across updates

macOS checks a Screen Recording, Accessibility or Microphone grant made to
the `opendyv` binary against the binary's code signature. For a Developer
ID signature, macOS matches the identifier `com.ottoops.opendyv` and the
OttoOps team ID, which stay the same from one signed release to the next. A
grant to the binary therefore survives `opendyv update` between signed
releases. The v0.24.0 binaries have no Developer ID signature, so a grant
made to them may not carry over to a signed release. After that update,
check the grants in **System Settings > Privacy & Security** and grant them
again if opendyv lost them. A grant to your terminal app doesn't depend on
the opendyv signature.

## Microsoft Store

The Store submission is separate. Microsoft signs accepted Store packages.
An unsigned MSIX from a workflow run is intended for Partner Center only.

Read the [privacy policy](privacy.md) before connecting.
