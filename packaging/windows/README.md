# Windows release configuration

The release workflow builds one x64 executable. Pull requests exercise the
Windows SDK packaging tools with a disposable identity. No signing account
or publisher credentials are required to test a pull request.

## Microsoft Store

1. Complete [developer enrollment](https://storedeveloper.microsoft.com/)
   and reserve the app name `opendyv` in Partner Center. Verify the publisher
   type and display name before completing enrollment.
2. Copy the values from **Product identity** to GitHub Actions repository
   variables. Set all three together.

   | Partner Center field | Repository variable |
   | --- | --- |
   | Package/Identity/Name | `STORE_IDENTITY_NAME` |
   | Package/Identity/Publisher | `STORE_PUBLISHER` |
   | Package/Properties/PublisherDisplayName | `STORE_PUBLISHER_DISPLAY_NAME` |

3. After a release tag, download the `store-submission-<version>-x64`
   workflow artifact. Submit the embedded `store.msix` through Partner
   Center. Never distribute it as an installer. Microsoft signs the accepted
   package. For example, Cargo 0.20.0 maps to Store version 1.20.0.0.
4. Include the [privacy policy](https://ottoops.com/opendyv/privacy.html),
   accurate screenshots and the sign-in requirements. Review the listing
   in Partner Center before making it public.

### Submission notes

opendyv is an independent open-source Windows client for OpenAI Skydive.
An eligible account and an existing Codex sign-in are needed for live
sessions. Open the launcher to send prompts, see annotations and disconnect.
Screen and microphone sharing start on Connect or Send by default.

The restricted `runFullTrust` capability lets this Win32 desktop client
capture the selected display, access the user's existing Codex sign-in,
and support mouse and keyboard actions in a user-initiated live session.
It does not request elevation. The Start menu opens a disconnected dry-run
launcher. To test without an account, run `opendyv doctor --json` and
`opendyv exec "move 10,10" --dry-run` via the app execution alias.
Supply reviewer access for live testing only through Partner Center.

## Portable ZIP

1. Check the [Foundation requirements](https://signpath.org/terms), including
   MFA, review roles and manual release approval. Verify that the published
   [code signing policy](https://ottoops.com/opendyv/code-signing.html) and
   privacy notice are current before [applying](https://signpath.org/apply).
2. After approval, restrict the GitHub environment `windows-signing` to
   protected release tags. Restrict the SignPath GitHub integration to this
   repository and release workflow. Configure the default artifact as a
   ZIP containing one root-level `opendyv.exe` for Authenticode signing
   with a timestamp. Require maintainer approval for each signing request.
3. Set `SIGNPATH_ORGANIZATION_ID`, `SIGNPATH_PROJECT_SLUG` and
   `SIGNPATH_POLICY_SLUG` as environment variables in that GitHub environment.
   Store a submitter-only token as the environment secret `SIGNPATH_API_TOKEN`.
   Keep approval rights separate from the automation account.
4. Set the **repository** variable `SIGNPATH_ENABLED` to `true` only after
   setup. Leaving it empty or setting it to `false` preserves the original
   unsigned ZIP workflow. Never disable it to retry a failed signing request.
5. Review the tag, source commit and build in SignPath. Approve within two
   hours. The release checks the signature with SDK SignTool and PowerShell,
   repackages the ZIP and runs the portable smoke tests before checksums
   and GitHub attestations. Verify the published ZIP independently.

The signing job cannot submit Store packages. The Store artifact and signing
inputs use separate names outside the public release artifact pattern.
