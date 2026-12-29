# 0028. Opt-in local desktop control from MCP

Date: 2026-12-29

Status: Proposed

## Context

Issue #425 asks for a way for an MCP caller to run an explicit list of
desktop actions and inspect the resulting screen without opening an OpenAI
Skydive WebRTC session. Today `opendyv mcp` exposes six tools and returns
no screen frames. Only `skydive_task` can drive the desktop, and it sends
every frame and prompt through Skydive.

Returning a screenshot from an MCP tool changes who can see the desktop.
An MCP client can pass tool results, including returned PNG images, to its
own model provider, store them in conversation history, or send them over
the network even when opendyv makes no Skydive connection. Enabling that
output by default would silently widen the MCP disclosure boundary
documented in `docs/src/security.md`.

Reusing `capture_still` directly for MCP output is also unsafe.
`capture_still` reads raw display pixels for the local launcher's mask
editor and opens and closes the capture backend on each call. Sending raw
pixels would bypass the privacy firewall, and reopening capture on every
frame would re-trigger Wayland ScreenCast portal prompts during polling.

## Decision

### Opt-in startup flag

- Add `--allow-control` to `opendyv mcp`, off by default and rejected on
  every other subcommand.
- Without `--allow-control`, `opendyv mcp` stays unchanged. `tools/list`
  returns the existing six tools, `tools/call` for `control` returns JSON-RPC
  `-32602`, and MCP returns no screen frames.
- With `--allow-control`, `tools/list` adds a seventh tool named `control`.

### Tool behavior and validation

- `control` accepts `steps` (1 to 50 ordered items), an optional positive
  `timeout_secs`, and optional additive restrict-only `privacy` rules using
  the same parser as `skydive_task`. Tool arguments can never change the
  input mode, bypass `--dry-run`, bypass `--no-video`, persist preferences,
  or weaken saved rules or CLI locks.
- Each step carries `"kind"` set to `key`, `type`, `click`, `wait`, or
  `wait_still`. The server validates the entire list before initializing
  input or capture, stops on the first failure, and returns per-step status
  lines and structured results. `click` requires an explicit `coordinates`
  mode (`pixels` or `normalized`), validates pixel bounds against the active
  target dimensions before clicking, and maps pixels unambiguously even near
  `(0, 0)` and `(1, 1)`. Typed text is never echoed in step lines, error
  messages, progress messages, or logs.
- `control` shares the server's single active session slot with
  `skydive_task`. A second `control` or `skydive_task` call receives a
  `Session busy` error until the active session finishes cleanup.
  `opendyv_privacy_status` remains callable mid-run and reports the live
  session policy, curtain, lens, and fail-closed state.

### Privacy-filtered capture and local execution

- Keep the implementation inside `opendyv-app` without changing the Skydive
  wire protocol or `opendyv-platform`.
- `control` binds `SessionPrivacy`, checks saved `preferences.json`, CLI
  locks, required shields, window tracking, App Lens targets, and
  authoritative display geometry before running any step. Unsafe or
  unreadable configurations fail closed before input and return no PNG.
- Local `--confirm-on-*` privacy gates route through MCP `elicitation/create`
  with sanitized prompts that omit app names and window titles, and fail
  closed when the client lacks elicitation support or declines. `--dry-run`
  leaves live input backends closed and simulates confirmation approvals
  while still enforcing non-confirmation privacy blocks.
- When video is enabled, `control` opens `H264ScreenCapturer` on a dedicated
  capture thread bound strictly to the session display (or ghost desktop or
  portal window lens), attaches `PrivacyMaskProvider`, `LensSlot`, and
  `GhostPreview`, and captures an opening frame before step 1. That opening
  frame verifies display identity, populates `FrameMask`, initializes any
  App Lens crop, and aligns `DesktopCommandExecutor` coordinates with the
  returned PNG dimensions.
- `wait_still` bounds every capture attempt by `timeout_ms` (default 5000 ms)
  and compares consecutive post-redaction RGB frames until they stay identical
  for `quiet_ms` (default 300 ms) before the deadline elapses. Comparing
  masked frames prevents animations behind a privacy mask or curtain from
  leaking timing changes.
- After the steps run, `control` encodes the final post-redaction RGB frame
  as `image/png` in a base64 MCP image content block alongside the JSON text
  and `structuredContent` summary. If capture fails or a `wait_still` capture
  stalls past `timeout_ms`, `control` stops capture and omits the PNG instead
  of returning a stale frame.
- With `--no-video`, `control` opens no capture backend and returns no PNG.
  Any call containing `wait_still` under `--no-video` fails before step 1.
- `notifications/cancelled`, `timeout_secs`, and stdin EOF interrupt active
  waits, `wait_still`, capture, elicitation, and input commands, skip later
  steps, omit the PNG, release held keys and buttons, stop capture, and
  tear down any ghost desktop before returning or exiting.

## Consequences

- Starting `opendyv mcp --allow-control` creates an explicit disclosure
  boundary between the local desktop and the MCP client's model provider.
  Even with no Skydive connection, every returned PNG can leave the machine
  through the caller.
- Default `opendyv mcp` retains its existing no-frames contract.
- Reusing `H264ScreenCapturer` inside `opendyv-app` avoids duplicating the
  pre-encoder privacy masker and keeps `opendyv-platform` unchanged, at the
  cost of initializing OpenH264 encoder state for local captures. If local
  PNG capture overhead becomes measurable, we can add a dedicated
  privacy-filtered RGBA capture path in `opendyv-platform` in a follow-up.
- Platform privacy limits on GNOME or KDE Wayland, macOS focus tracking,
  and non-atomic input outside X11 pointers apply to `control` identically
  to `skydive_task`.
