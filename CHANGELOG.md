# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.48.0](https://github.com/OttoOps/opendyv/compare/v0.47.1...v0.48.0) - 2026-12-30

### Added

- add opt-in local MCP desktop control

### Fixed

- guard drain handover and poller startup
- pause Windows sessions during UAC
- settle App Lens before clicks and retries

### Other

- stabilize desktop pause polling tests

## [0.47.1](https://github.com/OttoOps/opendyv/compare/v0.47.0...v0.47.1) - 2026-12-28

### Fixed

- force NACK on oversized confirm shutdown
- report approved Skydive confirmations
- distinguish bootstrap and offer size errors

## [0.47.0](https://github.com/OttoOps/opendyv/compare/v0.46.0...v0.47.0) - 2026-12-27

### Added

- *(mcp)* add --context-file to opendyv mcp

### Fixed

- *(mcp)* read --context-file off the polling task, before the session

## [0.46.0](https://github.com/OttoOps/opendyv/compare/v0.45.0...v0.46.0) - 2026-12-27

### Added

- *(mcp)* return the text Skydive writes with ink commands

### Fixed

- *(mcp)* return only the ink text that is drawn
- *(mcp)* redact ink_text after cleaning it
- *(mcp)* drop escape sequences from ink_text
- *(mcp)* keep whitespace in ink_text
- keep X11 App Lens bounds consistent

## [0.45.0](https://github.com/OttoOps/opendyv/compare/v0.44.0...v0.45.0) - 2026-12-23

### Added

- draw annotations on the Windows desktop

## [0.44.0](https://github.com/OttoOps/opendyv/compare/v0.43.2...v0.44.0) - 2026-12-22

### Removed

- [**breaking**] stop shipping Intel Mac archives

## [0.43.2](https://github.com/OttoOps/opendyv/compare/v0.43.1...v0.43.2) - 2026-12-22

### Other

- steady signal chords under load

## [0.43.1](https://github.com/OttoOps/opendyv/compare/v0.43.0...v0.43.1) - 2026-12-22

### Other

- Bump windows-sys from 0.61.2 to 0.101.0
- wait for the lens reshape snapshot
- update Cargo.toml dependencies

## [0.43.0](https://github.com/OttoOps/opendyv/compare/v0.42.0...v0.43.0) - 2026-12-21

### Added

- add --idle-finish to opendyv mcp

### Fixed

- *(mcp)* track active commands during idle finish

## [0.42.0](https://github.com/OttoOps/opendyv/compare/v0.41.0...v0.42.0) - 2026-12-21

### Added

- *(app)* review ghost home edits on exit
- *(app)* add ghost preview takeover
- *(app)* run ghost sessions concurrently
- add copy-on-write ghost homes (ADR-0018)
- *(platform)* add ghost desktop user input

### Fixed

- *(app)* bound session stack use on Windows
- *(app)* block masked ghost pointer targets
- *(platform)* isolate concurrent ghost recovery
- *(platform)* sync ghost keyboard modifiers

### Other

- prove window rectangle geometry with Kani

## [0.41.0](https://github.com/OttoOps/opendyv/compare/v0.40.0...v0.41.0) - 2026-12-18

### Added

- track Windows and macOS windows
- save privacy lenses in profiles

### Fixed

- exempt the X11 overlay from window rules
- *(platform)* sanitize window tracking reasons
- refresh native focus per typed char
- isolate ghost privacy tracking
- *(platform)* probe X11 pointer grab on leaf

### Other

- synchronize post-wait UI shift check
- stabilize fake pf execution
- cover release and sleep with stalled tracker

## [0.40.0](https://github.com/OttoOps/opendyv/compare/v0.39.1...v0.40.0) - 2026-12-18

### Added

- enforce MCP privacy rules
- add live application privacy controls

### Fixed

- revalidate procedure targets and drafts
- harden title globs, reveals and lens sync
- close procedure focus and draft races
- enforce procedure privacy

### Other

- cover stalled tracker window wait

## [0.39.1](https://github.com/OttoOps/opendyv/compare/v0.39.0...v0.39.1) - 2026-12-18

### Fixed

- prevent microphone audio dropouts

## [0.39.0](https://github.com/OttoOps/opendyv/compare/v0.38.0...v0.39.0) - 2026-12-18

### Added

- *(app)* honour screen guards of other runs
- *(app)* draw mask zones on screen
- add interactive window targeting
- *(app)* add an update banner to the launcher
- *(platform)* share guards across processes
- *(platform)* share screen guards across handles
- *(platform)* select mask zones on screen

### Fixed

- gate Linux-only window picker helpers
- reduce annotation latency
- gate Linux-only test import in window_picker

### Other

- *(app)* share the update notice follow loop
- *(lab)* smoke the on-screen mask tools

## [0.38.0](https://github.com/OttoOps/opendyv/compare/v0.37.0...v0.38.0) - 2026-12-17

### Added

- *(app)* add update overlay notice and MCP tools
- add privacy management commands
- *(app)* reveal masked areas for a set time
- *(platform)* draw a notice card in the overlay
- *(platform)* lift one mask for a set time

## [0.37.0](https://github.com/OttoOps/opendyv/compare/v0.36.0...v0.37.0) - 2026-12-17

### Added

- *(app)* add --app-lens and --workspace-lens
- *(app)* add cached update check and CLI notice
- *(platform)* draw lens annotations on the lens

### Fixed

- *(app)* open a portal lens without input
- *(app)* keep a portal lens off the desktop overlay

## [0.36.0](https://github.com/OttoOps/opendyv/compare/v0.35.0...v0.36.0) - 2026-12-17

### Added

- *(app)* draw region masks on a display preview
- *(platform)* add a display still and mask preview
- *(platform)* negotiate portal window capture
- *(platform)* follow lens window lifecycle

## [0.35.0](https://github.com/OttoOps/opendyv/compare/v0.34.0...v0.35.0) - 2026-12-17

### Added

- *(app)* add launcher curtain button and hotkey

### Fixed

- *(app)* extend the curtain to batches and forks
- *(app)* never drop a keyframe on a full queue
- *(platform)* send an IDR when the curtain lowers
- *(platform)* release held input on curtain raise
- *(platform)* make lens revisions process-unique
- *(platform)* refuse lens keys before first frame

## [0.34.0](https://github.com/OttoOps/opendyv/compare/v0.33.0...v0.34.0) - 2026-12-17

### Added

- *(app)* show privacy badge and pending windows
- *(platform)* crop and mask capture to lens

### Fixed

- track X11 lifetimes and keep save retries
- *(platform)* bound workspace lens to its output
- *(platform)* check lens keys against the frame
- *(platform)* spare overlay, tighten lens keys
- *(platform)* close lens move and focus gaps

## [0.33.0](https://github.com/OttoOps/opendyv/compare/v0.32.0...v0.33.0) - 2026-12-17

### Added

- *(app)* edit app rules and mask zones in GUI
- *(app)* add GUI privacy preferences window
- *(platform)* mask secrets before encoding
- *(app)* support named privacy profiles
- *(platform)* mask passwords with AT-SPI2
- *(platform)* blank the stream on screen lock
- *(app)* confirm local input gates in the GUI
- *(platform)* add lens transform and input remap

### Fixed

- *(app)* flag inert rules and locked spotlights
- *(app)* keep save retry across session edits
- *(privacy)* bracket capture with password scans
- *(privacy)* drop muted audio on curtain resume
- *(platform)* guard against lock monitor stalls
- *(privacy)* mask the whole PEM text node
- *(input)* validate dry-run key names and reject duplicate modifiers
- *(wayland)* handle a late seat and wait on demand for the first keyboard

## [0.32.0](https://github.com/OttoOps/opendyv/compare/v0.31.0...v0.32.0) - 2026-12-17

### Added

- *(app)* add privacy CLI flags and commands
- *(platform)* keep refusal detail for local audit

### Fixed

- *(app)* name saved allow rules in allow help
- *(app)* close privacy gaps from review
- *(app)* audit a question only when asked
- *(app)* audit exec refusals and real asks only

## [0.31.0](https://github.com/OttoOps/opendyv/compare/v0.30.1...v0.31.0) - 2026-12-17

### Added

- *(app)* confirm risky input locally
- *(app)* bind the input gate to the session
- *(platform)* gate input on the privacy policy
- *(protocol)* report privacy refusal codes
- *(platform)* ask locally before risky input
- *(platform)* re-check the target per event

### Fixed

- *(platform)* close four confirmation gate gaps
- *(platform)* bind approvals to what was approved
- wait for delayed EIS input devices
- *(platform)* mark input sent after late release
- *(platform)* keep approvals when release fails
- *(platform)* take approvals atomically per run
- *(platform)* spend approvals and recheck midway
- *(platform)* recheck window rules per point
- *(platform)* refuse unchecked chords and presses
- *(platform)* check each press where it lands
- *(platform)* serialize Perfuncted privacy checks

### Other

- *(platform)* republish fresh windows at now
- *(platform)* skip Insert chords on macOS

## [0.30.1](https://github.com/OttoOps/opendyv/compare/v0.30.0...v0.30.1) - 2026-12-17

### Fixed

- *(platform)* share overlay grace across targets

## [0.30.0](https://github.com/OttoOps/opendyv/compare/v0.29.0...v0.30.0) - 2026-12-17

### Added

- *(platform)* draw annotations through XWayland
- *(app)* drop frames from an older protection epoch
- *(app)* record why a session ended
- *(platform)* check privacy sources before start

### Fixed

- *(app)* drop printable signal keys from stdin
- *(app)* drop control chars from stdin lines
- *(app)* report the screen overlay state once
- *(platform)* keep overlay failure reasons fixed
- *(app)* log a failure when teardown finds an error
- *(platform)* guard layout-blind keys, pf holds
- *(platform)* harden the signal key time limit
- *(platform)* cap how long signal keys stay off
- *(platform)* recheck repeats and hotkey prefixes
- *(platform)* treat modified keys as escape seqs
- *(platform)* recheck idle holds, exact key bytes
- *(platform)* refuse text that types a signal key
- *(platform)* guard signal keys in input worker
- *(platform)* hold tty signal keys during chords
- *(platform)* hide overlay until outputs settle
- *(platform)* flush output watch requests
- *(platform)* admit XWayland before sending auth

## [0.29.0](https://github.com/OttoOps/opendyv/compare/v0.28.0...v0.29.0) - 2026-12-17

### Added

- *(app)* report annotation capability in doctor
- probe the window source for doctor
- *(platform)* map the bound output to XWayland
- *(platform)* probe desktop annotation support
- *(platform)* track Sway windows over IPC
- *(platform)* cover outputs when popups are unseen
- *(platform)* track X11 windows
- *(platform)* report unknown focus in snapshots

### Fixed

- *(platform)* judge freshness at pixel time only
- *(platform)* rebracket only the newest buffer
- *(platform)* force an IDR entering fail-closed
- *(platform)* rebracket static buffers on reuse
- *(platform)* bracket capture time with snapshots
- *(platform)* handle Sway tab titles and sticky
- *(platform)* read every X11 atom before failing
- *(platform)* read every X11 reply before failing
- *(platform)* fail X11 readings closed

### Other

- *(audio)* give silent startup a real margin

## [0.28.0](https://github.com/OttoOps/opendyv/compare/v0.27.0...v0.28.0) - 2026-12-17

### Added

- *(platform)* mask frames before H.264 encoding

### Fixed

- *(platform)* clear failures a past stage left
- *(platform)* map mask edges to their own pixel

## [0.27.0](https://github.com/OttoOps/opendyv/compare/v0.26.0...v0.27.0) - 2026-12-17

### Added

- *(app)* show annotations on the Linux desktop
- *(platform)* draw annotations in a desktop window

### Fixed

- *(platform)* harden desktop overlay failure paths

## [0.26.0](https://github.com/OttoOps/opendyv/compare/v0.25.0...v0.26.0) - 2026-12-17

### Added

- *(platform)* add window snapshot and protected set
- *(platform)* add the pre-encoder RGBA masker

### Fixed

- *(cli)* accept private-group install dirs

## [0.25.0](https://github.com/OttoOps/opendyv/compare/v0.24.1...v0.25.0) - 2026-12-16

### Added

- *(app)* persist privacy preferences
- *(platform)* support the ink eraser
- *(platform)* add window tracking capability

## [0.24.1](https://github.com/OttoOps/opendyv/compare/v0.24.0...v0.24.1) - 2026-12-16

### Fixed

- *(platform)* share drawing colors with preview
- *(platform)* draw annotations into streamed frames
- *(app)* scale preview annotations by the picture
- *(platform)* draw annotation pixels on picture
- *(platform)* charge three passes per shape paint
- *(platform)* count every raster pass in budget
- *(platform)* bound annotation raster work

## [0.24.0](https://github.com/OttoOps/opendyv/compare/v0.23.0...v0.24.0) - 2026-12-16

### Added

- *(platform)* add the privacy policy model

### Fixed

- *(platform)* map picture pixels to the desktop
- *(platform)* harden profile switches and globs

## [0.23.0](https://github.com/OttoOps/opendyv/compare/v0.22.1...v0.23.0) - 2026-12-16

### Added

- *(app)* fork from the GUI and CLI
- *(app)* run fork branches in confined ghosts
- *(platform)* confine and pause ghosts (ADR-0004)

### Fixed

- *(protocol)* enforce valid failure wire codes
- *(app)* harden fork storage, stdout and Esc
- *(app)* drop a fork checkpoint once stopped
- *(app)* skip fork previews with --no-video
- *(app)* run a fork stop before buffered commands
- *(app)* stop forks when their event stream breaks
- *(app)* reap stale ghosts before a fork starts
- *(app)* keep stop and hangup endings
- *(platform)* allowlist ioctls, refuse SysV IPC
- *(platform)* confine apps, freeze via cgroup
- *(platform)* gate evdev keys macOS lacks
- *(platform)* use c_long for the Landlock ABI
- *(platform)* refuse native AIO in branches
- *(platform)* refuse device ioctls in branches
- *(platform)* detach apps from the terminal
- *(platform)* block clone3 cgroup escape
- *(platform)* refuse fs ioctls, record cgroup early

### Other

- *(app)* portable unlaunchable update candidate
- *(app)* check fork ghost previews with video on
- *(platform)* widen ydotool cleanup time slack
- *(platform)* give ydotool budget test headroom

## [0.22.1](https://github.com/OttoOps/opendyv/compare/v0.22.0...v0.22.1) - 2026-12-16

### Fixed

- *(ci)* publish releases when signing is skipped

v0.21.0 and v0.22.0 were tagged but never published as GitHub Releases ([#202](https://github.com/OttoOps/opendyv/issues/202)). This release is the first published since v0.20.0 and includes every change listed under 0.21.0 and 0.22.0.

## [0.22.0](https://github.com/OttoOps/opendyv/compare/v0.21.0...v0.22.0) - 2026-12-16

### Added

- *(app)* teach, run and verify procedures
- serve Skydive tasks over MCP stdio
- *(app)* run and preview ghost desktops
- *(app)* manage and recover fork sessions
- expose runner events and async confirmation
- *(platform)* add ghost desktops (ADR-0003)
- *(app)* checkpoint and export fork workspaces
- *(app)* draft procedures from session events

### Fixed

- *(app)* ignore zero video capture timestamps in command timing
- *(app)* guard procedure actions and evidence
- *(app)* bind UI scope and check fresh outputs
- report MCP peer disconnects as cancelled
- *(app)* report ghost video scaling
- *(app)* report ghost cleanup and probe limits
- *(platform)* check ghost launches before connect
- report skipped commands on session exit
- *(app)* bind fork review to root permissions
- *(app)* review directory changes before export
- *(app)* handle click variants and session exits
- *(app)* require fresh procedure validation
- *(protocol)* use stable codes for confirmation failures
- *(protocol)* omit local display diagnostics from inspect results
- *(platform)* retain ghost on delay failure
- *(platform)* release held ghost input on exit
- *(platform)* isolate ghost app launches

### Other

- *(app)* cover skipped input after task.finish
- *(platform)* vectorize RGBA triangle resampling

## [0.21.0](https://github.com/OttoOps/opendyv/compare/v0.20.0...v0.21.0) - 2026-12-16

### Added

- show sharing choices before connecting
- launch packaged Windows clients safely

### Fixed

- report Store update checks as unsupported

## [0.20.0](https://github.com/OttoOps/opendyv/compare/v0.19.0...v0.20.0) - 2026-12-16

### Added

- restore Windows MSVC builds and releases
- *(app)* add opt-in outbound audio summaries

### Fixed

- scope native helpers to their platforms
- *(app)* time stalls from microphone startup
- allow mock input drivers on Windows

## [0.19.0](https://github.com/OttoOps/opendyv/compare/v0.18.0...v0.19.0) - 2026-12-16

### Added

- *(app)* summarize inbound audio on request

### Fixed

- *(audio)* retain failure and stall evidence
- *(audio)* reject samples after shutdown

## [0.18.0](https://github.com/OttoOps/opendyv/compare/v0.17.0...v0.18.0) - 2026-12-16

### Added

- trace microphone capture and Opus writes

### Fixed

- preserve Opus gaps and count teardown loss
- preserve RTP timing across callback drops

## [0.17.0](https://github.com/OttoOps/opendyv/compare/v0.16.0...v0.17.0) - 2026-12-16

### Added

- count inbound audio and playback stages

### Fixed

- recheck the display before input
- scope layout warnings to each input session
- guard X11 Shift restore against cancellation
- keep input bound across primary switches

### Other

- exercise malformed ink in dry runs
- synchronize EIS recovery after backpressure

## [0.16.0](https://github.com/OttoOps/opendyv/compare/v0.15.0...v0.16.0) - 2026-12-16

### Added

- *(cli)* verify and apply standalone updates

### Fixed

- *(cli)* respect WinGet portable install roots
- *(cli)* guard update staging and cancellation
- count visible marks and drawing anchors
- render text1 labels and report ink outcomes
- decode ink streams and redact wire errors
- scope Wayland warnings to capture sessions

## [0.15.0](https://github.com/OttoOps/opendyv/compare/v0.14.0...v0.15.0) - 2026-12-16

### Added

- *(cli)* check for opendyv releases
- *(platform)* cancel multi-step Perfuncted input

### Fixed

- *(app)* enable native launcher paste on Wayland
- *(cli)* skip archives for managed updates
- *(cli)* recognize package and Cargo ownership
- *(platform)* recheck the output after EIS setup
- *(platform)* allow fractional Wayland EIS input

## [0.14.0](https://github.com/OttoOps/opendyv/compare/v0.13.0...v0.14.0) - 2026-12-15

### Added

- *(platform)* cancel multi-step ydotool input

### Fixed

- *(platform)* block input on unresolved cleanup

## [0.13.0](https://github.com/OttoOps/opendyv/compare/v0.12.0...v0.13.0) - 2026-12-15

### Added

- *(platform)* cancel multi-step EIS input
- *(platform)* pass cancellation to input drivers

### Fixed

- *(app)* bound exit sends and startup input
- keep controls live during video writes
- *(app)* reconcile events during input cleanup
- *(transceiver)* keep the first overflow error
- *(transceiver)* drain diagnostics in order
- *(platform)* preserve independently held Shift
- *(platform)* sync Shift and retain idle EIS
- *(platform)* recheck EIS state between steps
- *(platform)* restore held Shift on cancellation
- *(platform)* refresh frames on PipeWire resume

### Other

- *(lab)* exercise Linux CLI and dry-run video

## [0.12.0](https://github.com/OttoOps/opendyv/compare/v0.11.0...v0.12.0) - 2026-12-15

### Added

- *(app)* run live sessions in the GUI
- *(app)* preview overlay annotations

### Fixed

- address all HeyDeer review findings on wire schemas
- tolerate live label style and prefixed command_type
- align Skydive command, result, and memory wire schemas
- preserve rectangle and label coordinates
- *(app)* keep startup controls responsive
- *(app)* keep audio live during video startup
- *(app)* bind and join session capture
- address CodeRabbit key-list and point/axis validation
- send event_id and source in input.text.append
- match live Skydive bootstrap and dcid schema
- negotiate the live Skydive channel in-band
- report macos platform on live linux
- *(platform)* bound ydotool held-input release

### Other

- note live session platform limits

## [0.11.0](https://github.com/OttoOps/opendyv/compare/v0.10.0...v0.11.0) - 2026-12-15

### Added

- *(app,lab)* wire session audio and --no-audio

### Fixed

- *(audio)* keep controls live and order flushes

### Other

- *(app)* isolate headless audio sessions

## [0.10.0](https://github.com/OttoOps/opendyv/compare/v0.9.0...v0.10.0) - 2026-12-15

### Added

- *(platform,transceiver)* add Opus audio I/O

### Fixed

- *(platform)* bound X11 grabs during long scrolls
- *(platform)* sync X11 Perfuncted pointer input
- *(app)* observe confirm revocation during wait
- *(platform)* cancel pending Wayland pf scripts
- *(platform)* preserve clicks during X11 probes
- *(platform)* allow time for short X11 scrolls
- *(platform)* budget X11 scroll time by tick

## [0.9.0](https://github.com/OttoOps/opendyv/compare/v0.8.0...v0.9.0) - 2026-12-15

### Added

- *(platform,app)* add Linux probes to doctor

### Fixed

- *(platform)* use pidfd for ydotool probe cleanup
- *(platform,app)* gate PGID kill and /dev/snd
- *(platform,app)* address Round 2 review findings
- *(platform,app)* harden doctor probes and checks

## [0.8.0](https://github.com/OttoOps/opendyv/compare/v0.7.0...v0.8.0) - 2026-12-15

### Added

- *(app)* wire tbo/primary discovery and hints
- *(platform)* add Wayland EIS and ydotool input

### Fixed

- *(app)* complete runner lifecycle and commands
- *(auth,app)* harden discovery logs and redaction

## [0.7.0](https://github.com/OttoOps/opendyv/compare/v0.6.0...v0.7.0) - 2026-12-15

### Added

- *(auth)* detect JWT expiry and refresh tokens
- *(platform)* add Wayland PipeWire capture

### Fixed

- *(platform)* make the X11 input check atomic
- *(platform)* revalidate X11 output before input
- *(transceiver,app)* keep disconnect diagnostics
- *(app)* report Perfuncted deferred overflow
- *(app)* skip unstarted overlay edits on cancel
- *(auth)* harden refresh identity and locks
- *(platform)* map PipeWire MemFd safely
- *(platform)* bound X11 check by queue-time deadline
- *(platform)* count all CRTC outputs, watch Xft.dpi
- *(platform)* watch X11 topology during input check
- *(platform)* check X11 CRTC right before input

### Other

- *(platform)* run X11 timeout test on real clock
- *(platform)* cover stalled X11 check timeout

## [0.6.0](https://github.com/OttoOps/opendyv/compare/v0.5.0...v0.6.0) - 2026-12-15

### Added

- *(platform)* harden H.264 and X11 capture

### Fixed

- *(transceiver)* propagate peer and ICE failures

## [0.5.0](https://github.com/OttoOps/opendyv/compare/v0.4.0...v0.5.0) - 2026-12-15

### Added

- brand opendyv with an open cloud and cursor

## [0.4.0](https://github.com/OttoOps/opendyv/compare/v0.3.0...v0.4.0) - 2026-12-15

### Added

- support opt-in Perfuncted input on X11 and Wayland
- *(platform)* add Linux Wayland/X11 discovery

### Fixed

- *(platform,protocol)* harden input and X11
- *(app)* migrate GUI to eframe 0.38 API

### Other

- update Cargo.toml dependencies
- bump webrtc from 0.17.4 to 0.21.4
- bump openh264 from 0.6.6 to 0.9.10

## [0.3.0](https://github.com/OttoOps/opendyv/compare/v0.2.0...v0.3.0) - 2026-12-15

### Added

- *(transceiver)* add loopback-only peer config

## [0.2.0](https://github.com/OttoOps/opendyv/compare/v0.1.0...v0.2.0) - 2026-12-15

### Added

- make backend and ICE targets configurable

### Fixed

- reject legacy auth overrides

### Other

- *(ci)* lock builds and fix release archives

## [0.1.0](https://github.com/OttoOps/opendyv/releases/tag/v0.1.0) - 2026-12-15

### Other

- mark crates unpublished, inherit metadata
- rename project and crates to opendyv
