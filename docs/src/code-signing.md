# Code signing policy

The [portable Windows ZIP](https://github.com/OttoOps/opendyv/releases)
and a Microsoft Store package have different publishers and update paths.
Verify the [archive checksum and build provenance](getting-started.md#windows-zip)
before running a download. These checks cover the archive. Windows checks
the Authenticode signature on the executable separately.

## Portable Windows releases

The v0.20.0 ZIP predates Authenticode signing. SignPath signing requires
approval and configuration. Only rely on a Foundation signature after checking the executable.

For approved releases, free code signing is provided by
[SignPath.io](https://about.signpath.io/), with the certificate issued by
[SignPath Foundation](https://signpath.org/). The Foundation is the
certificate holder. OttoOps maintains the project.

- The [project maintainer](https://github.com/potto007) maintains the source and release
  workflow, reviews external contributions and approves signing requests.
- Contributors propose changes through pull requests. The release workflow
  submits only the Windows executable from the tagged build for signing.
- The release process requires a valid, timestamped Foundation signature
  when signing is enabled. A failed request stops publication.

From the extracted directory, inspect the executable in PowerShell.

```powershell
Get-AuthenticodeSignature .\opendyv.exe | Format-List Status,SignerCertificate,TimeStamperCertificate
```

For a signed release, expect `Valid`, a SignPath Foundation signer and a
timestamp. If any are missing, stop and check the release notes.

## Microsoft Store

The Store submission is separate. Microsoft signs accepted Store packages.
An unsigned MSIX from a workflow run is intended for Partner Center only.

Read the [privacy policy](privacy.md) before connecting.
