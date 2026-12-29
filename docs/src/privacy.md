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
- **Opt-in MCP local control.** Default `opendyv mcp` returns no screen frames.
  If you opt in with `opendyv mcp --allow-control`, the `control` tool runs
  steps locally without contacting Skydive and returns a privacy-filtered PNG
  to the MCP client (unless you pass `--no-video`). Your MCP client may send
  that PNG to its own model provider or keep it in session history.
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

Everything on the selected display that is not masked is streamed. The
[privacy firewall](security.md#privacy-firewall) masks protected regions and
windows with opaque fills before H.264 encoding and refuses input aimed at
them. Rule matchers, window titles, custom secret patterns, and local
confirmation prompts are not sent over the Skydive wire protocol; the remote
service receives opaque masked frames and generic refusal codes. However, any
unmasked window on the shared display is captured in video - including an
`opendyv run` terminal printing a `[privacy]` confirmation prompt (which names
the target app) or an unmasked launcher window - so enable `--mask-self` for
the launcher and keep your session terminal masked or off the shared display.
Under the default `opaque_labeled` mask style, custom labels you give a region
mask or app rule are also drawn into the shared video stream, so keep sensitive
information out of custom labels or choose `solid_black` in **Preferences ->
Desktop Regions**.

- **Preferences and profiles.** Saved settings live in `preferences.json` in
  your opendyv config directory (or `OPENDYV_CONFIG_DIR`), stored with `0600`
  permissions on Unix. Open **Preferences** in the launcher to switch or edit
  profiles (**Profiles**, **Applications**, **Desktop Regions**, **Automatic
  Shields**, and **Action Gates & Hotkeys**), import or export profile JSON, or
  create custom profiles. Four built-in profiles ship by default: `Default`,
  `Strict`, `Coding`, and `Single-App`. `--privacy-profile` and lens flags set
  the session baseline without modifying `preferences.json`; additional
  [CLI privacy options](cli.md#privacy-options) and MCP task restrictions only
  tighten that selected baseline for the session.
- **App rules and presets.** Choose `denylist` or `allowlist` mode, add
  persistent or session-only `Deny` and `Allow` rules matching `app_id`,
  `wm_class`, `executable`, `bundle_id`, and/or `title_glob`, and toggle six
  built-in sensitive-app presets (`password_managers`, `authenticators`,
  `auth_prompts`, `private_browsing`, `chat_mail`, and `terminals`). Use
  **Pick window** or the live **Windows** list in the launcher (or
  [`opendyv privacy`](cli.md#opendyv-privacy) in a terminal) to block or allow
  apps without clicking through to the target window. When a live session
  streams without `mask_self`, the launcher hides local window titles in its
  picker by default.
- **Live masking and temporary reveals.** Open **Masks** before or during a
  session to draw, move, resize, rename, invert, or undo exclusion zones on
  the canvas, or use **Draw on screen** and **Outline zones on screen** on X11
  and `wlr-layer-shell` compositors. Zones can be session-only or saved to
  Preferences; **View as model sees** previews the opaque masks, and **Take
  snapshot** stays local and hides automatically while streaming. Every edit
  takes effect on the next forced keyframe and blocks affected pointer input
  immediately (see [Inbound capability firewall](security.md#inbound-capability-firewall);
  standalone spatial zones do not isolate keyboard focus from a hidden window).
  During
  a session, you can temporarily reveal one unlocked exclusion zone, deny rule,
  or preset from the launcher for 15 seconds, 60 seconds, or until its window
  loses focus; reveals are never saved and end immediately if you raise the
  curtain or edit the mask.
- **Spotlight (geofence).** Switch the mask editor to **Spotlight** or pass
  `--spotlight` / `--geofence` to share only the chosen rectangle(s), paint the
  rest of the display opaque, and refuse pointer input outside them (pair with
  app rules or an App Lens if you also need to block keyboard input into a
  focused window outside the spotlight).
- **Automatic shields and local confirmations.** In **Preferences -> Automatic
  Shields**, enable `mask_self`, `mask_notifications`, `mask_unknown_windows`
  (with a **Pending windows** review queue in the launcher), Linux AT-SPI2
  `mask_password_fields` and `redact_secret_patterns` (with optional custom
  patterns), `blank_on_screen_lock`, and `mute_mic_on_curtain`. In **Action
  Gates & Hotkeys**, block dangerous key chords and require local confirmation
  before switching apps, typing in a terminal, or typing in a password field.
- **Panic curtain.** Enter `/curtain` in a terminal session or launcher prompt,
  click **Curtain** / **CURTAIN ON**, or press `--curtain-hotkey` (default
  `Ctrl+Shift+P` while the launcher has focus; can be armed before connecting).
  Raising the curtain blanks video behind a fresh keyframe, clears active
  reveals, stops running input, releases held keys and buttons, refuses desktop
  input other than `release`, and mutes the microphone when
  `mute_mic_on_curtain` is enabled, while keeping the session connected.
- **App Lens and Workspace Lens.** Use [`--app-lens` or `--workspace-lens`](cli.md#app-lens),
  save a lens in a profile under **Preferences -> Profiles -> Saved App Lens**,
  or choose **Share only this app (App Lens)** from the live picker to crop
  the stream to one app, window, or workspace and refuse input outside it. On
  Wayland desktops without global window tracking (such as GNOME and KDE),
  `--app-lens portal` shares one window watch-only through the desktop portal.
  See [Platform support](platforms.md#privacy-capabilities-by-platform) for
  which privacy controls work on each OS and compositor.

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
