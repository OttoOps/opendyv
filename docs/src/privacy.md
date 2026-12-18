# Privacy policy

opendyv is an independent desktop client maintained by OttoOps. You choose
when to connect. The client sends session data directly to the service you
use, which defaults to OpenAI's Skydive service. OttoOps does not operate
a session relay or collect a separate copy of your session.

## What leaves your device

- **Sign-in and discovery.** To authenticate, discover a session endpoint
  or check usage, the client can use your local Codex sign-in, access token
  and account identifier. An explicit backend or signaling URL changes who
  receives credentials. Only use services you trust.
- **Sessions.** When you connect or send a prompt, the remote service can
  receive your screen, microphone audio, prompts, display details and command
  results. These can contain private information, including other people's
  messages or voices. In live mode the service can also interact with your
  desktop through your keyboard and mouse.
- **Connectivity.** The WebRTC peer learns network addresses needed to
  connect. By default the client also contacts Google's STUN server, which
  sees your network address. Use `--no-ice-servers` or choose an
  [alternative](cli.md#opendyv-run-prompt). Connectivity may change.
- **Diagnostics and updates.** Optional `--telemetry-report` sends timing
  information to the session peer. Audio summaries stay local.
  Running the portable updater contacts GitHub for release information
  and downloads, and so do the MCP update tools. When you run opendyv in a
  terminal, start `opendyv mcp`, or run a session that shows the screen
  notice, it also asks GitHub for the latest release in the background,
  once a day or an hour after a failed check. GitHub sees your network
  address and opendyv version. Set `OPENDYV_NO_UPDATE_CHECK=1` to turn
  this off. Store packages use Microsoft Store for updates.

## Your choices

Close sensitive windows and get permission from anyone whose information
you might share. Use `--no-video` or `--no-audio` to disable the corresponding
stream. Some servers require an audio track. **Dry run still shares enabled
media.** It prevents desktop input. A launcher opened with a prompt starts
a session immediately. Use Disconnect or STOP in the launcher to end it.

opendyv can hide parts of the screen from the video: the
[privacy firewall](security.md#privacy-firewall) masks the regions and
windows that your privacy preferences and
[privacy options](cli.md#privacy-options) protect before encoding, and
refuses input aimed at them. Everything else on the selected display is
streamed. You can manage profiles, rules, mask zones and live application
targeting in the launcher's **Preferences**, **Masks**, **Pick window** and
**Windows** controls. `/curtain`, or the
launcher's **Curtain** button or key chord, blanks the video until you
lower it again, and mutes the microphone when the profile's
`mute_mic_on_curtain` shield is on.

## Storage, access and deletion

The client uses HTTPS for production signaling and encrypted WebRTC for
session traffic. The [security model](security.md) describes local test
endpoints and what the client logs. Session previews are kept in memory.
Terminal history, redirected logs and diagnostic output can persist on
your system. Review and remove local copies you no longer need. Keep
credentials and logs out of public issues.

[Codex credentials](authentication.md) are shared with other clients.
Use the account provider's sign-out and access controls to manage them.
Closing or uninstalling opendyv does not delete that account or data held
by a service. For access, retention and deletion requests, contact the
service you used. For the default service, see the data controls in
[OpenAI's privacy policy](https://openai.com/policies/privacy-policy/)
for instructions on exporting or deleting your data and a link to the privacy portal.

For questions about the client, contact the
[project maintainers](https://github.com/OttoOps/opendyv). Report sensitive
security concerns through [private reporting](https://github.com/OttoOps/opendyv/security/advisories/new).
