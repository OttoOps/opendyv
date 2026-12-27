# 0005. Enforce one privacy policy before encoding and before input

Date: 2026-12-16

Status: Proposed

## Context

opendyv streams the whole selected display. In
`crates/opendyv-platform/src/capture.rs`,
`H264ScreenCapturer::capture_and_encode_cancellable` resamples the captured
RGBA frame with `resample_rgba_triangle`, converts it with
`YUVBuffer::read_rgba8` and encodes it with `encoder.encode`. Nothing on
that path removes pixels. `DesktopCommandExecutor` in
`crates/opendyv-platform/src/input.rs` checks `--dry-run` and the display
layout, then runs any valid input command without asking which window it
will reach. A password manager, an authenticator or a chat window on the
shared display goes to the service. Text on screen that steers the model
can steer its clicks and keystrokes into any of them.

Epic #180 adds a privacy firewall: chosen windows and regions are hidden
from the stream and refuse input, with saved preferences and a live
masking UI. Sub-issues #182 to #192 each build one part. This ADR sets the
contracts between those parts so each can be built and tested on its own.
None of it ships yet, and `docs/src/security.md` and `docs/src/privacy.md`
mark it as planned.

The sub-issues call this ADR-0004. That number went to fork confinement
first, so this is ADR-0005.

Several names in the issues are new, or differ from the code:

- `PrivacyPolicy`, `PrivacyPolicyHandle` (#182) and `PrivacyPolicyState`
  (#181) are all new. Here the handle publishes the state, and the state
  holds the effective policy.
- `WindowTracker`, `WindowSnapshot` and `WindowTrackingCapability` (#184)
  are new. `opendyv-platform` tracks displays in `display.rs` and has no
  window tracking.
- The X11 server grab that #184 and #186 describe as the grab "used before
  XTest injection" exists only on the Perfuncted pointer path:
  `perfuncted.rs` calls `capture::x11_dispatch_pointer`, which grabs the
  server, checks the layout and sends XTest events on the same connection.
  The default X11 backend is enigo over libxdo, which takes no grab.
- `ComputerInputNack` (`crates/opendyv-protocol/src/events.rs`) is a batch
  message. The runner sends it through `send_nack(batch_seq, reason)` for
  out-of-order batches and wire-limit failures. A single command reports
  through its `CommandExecutionResult`, whose `error` text goes to the
  service.
- `CapturedFrame` is a private, owned copy of the captured pixels. Painting
  it never changes the user's display.
- Wayland window capture: `capture/wayland_pipewire.rs` asks the portal for
  `SOURCE_TYPE_MONITOR` only and rejects any other `source_type`. The crate
  has no `SourceType` enum.
- `directories` is a workspace dependency that only `opendyv-auth` uses
  today. `opendyv-app` has to add it.
- `SessionHooks.confirm` is `None` in
  `crates/opendyv-app/src/gui/session.rs`, so the GUI has no confirmation
  prompt yet.

## Decision

### Threat model and trust boundary

Protected content is the pixels of denied windows, masked regions, the
area outside a spotlight or lens, notification surfaces under
`mask_notifications`, and the lock screen. Input to those windows and
regions is protected too. The password-field and secret-pattern shields
are detectors on top of that. They hide what they have found, and the
guarantees below do not reach content they have not found yet.

The firewall works in two directions:

1. Outbound confidentiality. Protected pixels never reach the encoder, so
   they never reach the WebRTC track. They never reach any other artifact
   that leaves the machine or outlives the session either, such as
   procedure evidence. This covers windows the model was never shown and
   notifications that appear mid-session. Where window positions are not
   read together with the pixels, window rules meet this within the limits
   in "Window positions and capture time". A password field or secret that
   a detector finds is masked from the first frame its latest result
   covers and can show until then (see "Fail-closed frames").
2. Inbound integrity. No synthetic pointer or keyboard event reaches a
   protected window or region, whatever the command says and whether or
   not the service sent `confirm`. A web page, an email or terminal output
   can tell the model to do anything. The firewall decides locally, from
   the policy, which targets input can reach. X11 pointer input meets this
   exactly. Where the platform cannot check a target and deliver an event
   in one step, one event can land after a focus or stacking change (see
   "Input gate").

The adversary is the remote service and its model, including a model
steered by content on screen. The trust boundary in `.github/SECURITY.md`
stays: other processes running as the same OS user are outside it. Such a
process can set any `WM_CLASS`, `app_id` or title, edit the preferences
file, or inject input itself. App identity rules therefore protect only
against the remote side. Also out of scope: the
compositor and X server, other screen recorders, frames the service
received before a rule took effect, and the user's own monitor, which the
firewall never changes.

Once a part ships, a path that streams a protected pixel or delivers input
to a protected target is a vulnerability in `opendyv-platform`, whose
screen capture, H.264 encoding and input injection `.github/SECURITY.md`
already lists in scope.

Masks are opaque. A masked pixel is a solid fill, optionally with a label
that opendyv draws. Blur, pixelation, mosaics, thumbnails and every other
filter of the hidden pixels are banned, because each one outputs a
function of the hidden content. Blurred or pixelated text can be recovered
by rendering candidate strings and comparing them, and a stream supplies
many frames of the same text to average. Under an opaque mask, the encoder
input depends only on the policy, which sets the fill color, the label
and the geometry, and never on the pixels beneath.

Two things still show: the mask's position and size, which give away where
a hidden window is, and its label. A label is the rule's user-chosen label
or a generic default such as "Hidden window". It is never a window title,
an app ID or detected text. A user who must also hide geometry uses a
spotlight, App Lens or the curtain.

### Pixel firewall in `H264ScreenCapturer`

#### Placement

The masker runs inside `capture_and_encode_cancellable`, after resampling
and before `read_rgba8`. The order becomes:

1. `backend.capture_rgba` returns the owned `CapturedFrame`.
2. `validate_rgba_frame`, the display update, `compute_encoded_dimensions`
   and the encoder rebuild on a size change run as today. App Lens
   computes the dimensions from its crop instead.
3. New: load the privacy view (policy state, window snapshot, lens, shield
   sources) and check every source the policy needs. If one is missing or
   stale, this frame becomes a fail-closed frame (below), and the captured
   pixels are dropped here, before resampling.
4. New: with a lens, crop the source to the lens rectangle.
5. `resample_rgba_triangle`, or the same-size path that uses `frame.rgba`
   directly. Both buffers become mutable.
6. New: paint the encoded mask into that encoded-size RGBA buffer.
7. New: decide whether this frame must be an IDR, and call
   `self.request_keyframe()` if so.
8. `self.yuv_buf.read_rgba8`.
9. The existing cadence IDR every `keyframe_interval` frames.
10. `self.encoder.encode(&self.yuv_buf)`.
11. New: publish the mask this frame carried (`FrameMask`, below) and
    stamp the `EncodedVideoFrame` with the protection epoch it enforced.

Painting after the resampler covers both the resampled and the same-size
paths with one stamp, in the pixel grid the encoder reads. The masker also
paints the source-size buffer, but only when something needs a masked
source-size image, such as procedure evidence or a "view as the model
sees" preview. The ghost launcher preview (`GhostPreview::publish`, called
from `capture/screencopy.rs` before encoding) stays the user's own
unmasked view.

With no active rule, shield, lens or curtain, and no workspace or display
the session excludes, step 3 loads the epoch, the state and the session's
window scope, checks one flag the state computes when it is published and
whether the scope excludes anything, and steps 4 and 6 do nothing.
Step 7 then forces an IDR only while a keyframe at the current epoch is
still unwritten (see "IDR rule"), which happens only after an edit that
could add protection.

Annotations from `OverlayState` (#216) are painted onto the source frame
in step 2, before resampling. The mask in step 6 therefore covers any
annotation inside a protected rectangle, and a fail-closed frame drops
the annotations with the captured pixels.

`request_keyframe()` calls `force_intra_frame()`, so the next `encode`
produces an IDR. Steps 7 and 10 run in the same call, so the IDR is the
frame whose input first carries the new mask.

#### Encoded mask geometry

The resolver (below) returns protected rectangles in desktop coordinates.
The masker converts each one to an encoded rectangle:

1. Desktop to source pixels: intersect the rectangle with the captured
   area, which is the bound display or, with a crop lens, the lens
   rectangle. Subtract that area's desktop origin, such as
   `(display.x, display.y)`, then scale by the ratio of the source frame's
   width and height to the area's. Floor the start edge and ceil the end
   edge. The ratio comes from the frame rather than from `scale_factor`,
   so fractional scales do not drift.
2. Source to encoded, with `k = source / encoded` per axis and
   `r = max(k, 1)`:
   `[floor((x0 - r) / k - 0.5) - 1, ceil((x1 + r) / k - 0.5) + 1)`,
   clamped to the frame.
3. Snap outward to even coordinates on both axes.

The margin in step 2 comes from the resampler. `resample_rgba_triangle`
uses fast_image_resize's `ResizeAlg::Convolution(FilterType::Bilinear)`.
Its `precompute_coefficients` gives encoded pixel `o` the source pixels in
`[floor(c - r), ceil(c + r))`, where `c = (o + 0.5) * k` and the radius
`r` is the bilinear support of 1.0 scaled by `max(k, 1)`, since
convolution resizes widen the kernel when downscaling. A source rectangle
`[x0, x1)` therefore reaches only the encoded pixels in the range of step
2, and painting that range overwrites every encoded pixel a protected
source pixel touched. The extra pixel on each side absorbs floating-point
rounding in the resampler. At the same size or when downscaling, the
range of step 2 stays inside `[floor(x0 / k) - 3, ceil(x1 / k) + 2)`,
and the even snap of step 3 adds at most one pixel on each side. When
upscaling, as for a lens crop smaller than the 16-pixel minimum, one
source pixel spreads over about `1 / k` encoded pixels, and the margin
grows with it.

Step 3 matches `read_rgba8`. The `openh264` crate averages each aligned
2x2 block of RGB into one U and one V sample, so with even edges every
chroma sample inside the mask comes from mask pixels alone. Encoding is
lossy, so the decoded mask matches the fill color only within
quantization error, and nothing in it depends on the pixels beneath. The
verifier in #192 compares decoded mask pixels to the fill color with a
tolerance and checks that they do not follow the decoy under the mask.

The mask is not snapped to 16x16 macroblocks. Once the encoder input holds
no protected pixel, the encoder has nothing to leak: intra prediction, the
deblocking filter and sub-pixel motion compensation read only
reconstructed pixels, which are already masked. The one encoder path that
can still carry hidden content is inter prediction from a reference frame
encoded before the mask grew, and the IDR rule closes it. Snapping to 16
would hide up to 15 more encoded pixels on each side, which is 45 desktop
pixels at a 3:1 downscale, and the input gate would refuse clicks there
too.

A spotlight paints the complement of the union of its rectangles. Each
spotlight rectangle maps inward instead. To source pixels, ceil the start
and floor the end. To encoded pixels, keep only the pixels whose whole
source window lies inside it,
`[ceil((x0 + r) / k - 0.5) + 1, floor((x1 - r) / k - 0.5))`, then snap
inward to even. An edge that lies on the captured area's edge stays on
the frame's edge, since the resampler clamps its windows to the frame.
The visible box never shows a pixel that read from outside it. The
curtain paints the whole frame.

Mask styles are `SolidBlack` and `OpaqueLabeled`. A label is ASCII,
drawn with a built-in bitmap font, sanitized and clipped inside its
rectangle. A label too long for its rectangle is shortened with an
ellipsis, then replaced by a bare `[REDACTED]`, and left out when even
that does not fit.

#### IDR rule

A P-frame is coded as the difference between its input and the encoder's
reference, the last frame it encoded. When the mask grows over pixels the
reference still shows, that difference carries the reference's pixels.
That matters for two reasons:

- The reference may never have reached the service. The capture worker in
  `crates/opendyv-app/src/runner.rs` drops frames with `frame_tx.try_send`
  when its four-frame channel is full, and `SessionVideo` drops a frame
  whose `push_video_frame` fails. The service would then receive a
  difference that encodes pixels it was never sent. `SessionCapture::open`
  forces an IDR after its unsent probe frame for the same reason.
- When the reference did arrive, rate control decides how fast the picture
  converges on the mask, so a faint copy of the newly hidden content can
  stay for several frames.

An IDR codes the frame from its own pixels only. Protection grows when:

- a rule, region, preset, profile switch or session override adds
  protection,
- the curtain or the lock shield engages, or the masker switches to
  fail-closed frames,
- a spotlight or lens shrinks,
- a window starts to match a deny rule (a new window, a title change, an
  app switch in allowlist mode), or the unknown-window shield masks a
  window the previous frame showed,
- a shield source adds a rectangle, such as a password field or a secret
  match,
- the masker masks the whole frame for a moving window (below).

Every growth increases `protect_epoch` in `PrivacyHealth`, a counter that
never goes down. The handle increases it when it publishes an edit that
can add protection: every edit except turning a shield, the curtain or
allowlist mode off, removing a preset, changing the mask style, and
editing input gates or denied hotkeys. Telling exactly which edits grow
the mask would take the window snapshot, and a spare increase costs only
an IDR. The masker increases it, before encoding, when a snapshot, a
shield source or a fail-closed switch adds protection. The policy
revision alone cannot serve here, because a new window or a password
field adds protection without a policy edit.

The masker finds growth by comparing the encoded pixels it masks with
those the previous encoded frame masked. A pixel masked now that the
previous frame showed is growth, and a previous frame of another size,
or none, counts as showing everything. This covers what the handle
cannot see: a snapshot or shield source change, a temporary rule
lapsing, and the switch to fail-closed frames. A fail-closed frame after
a curtain frame is no growth, because the reference already shows
nothing.

The epoch increase is the commit point. Under the writer lock, the handle
swaps in the new state first and then increases the epoch with release
ordering. The masker reads
the epoch with acquire ordering before it loads the state, and stamps the
frame with the epoch it read, so a frame stamped with the new epoch always
enforced the new state. A frame stamped with the old epoch may carry
either state and is dropped once the epoch moves. When the masker itself
adds protection, it increases the epoch before it paints and stamps that
frame with the new value. It increases it by compare-and-swap from the
value it read and, when another writer moved the epoch first, loads the
state again, so its stamp never runs ahead of the state it enforced. The
handle increases the epoch after its swap from whatever value it then
holds, so an edit always commits above any value the masker took from an
older state, and the masker's frame is dropped once the edit commits.
When the epoch already moved since the previous frame, that increase
covers the growth and the masker adds none.

A move or resize of a window that the previous frame already protected
is no growth. The reference held that window's mask, never its pixels,
and the pixels its new position covers were allowed content when the
reference was encoded. Dragging a hidden window would otherwise make
every frame an IDR. The masker tells a move from a new window by the
identity the tracker gives each protected rectangle, which stays the same
across moves and resizes. A newly masked pixel is still growth when any
rectangle covering it has no identity, as regions and shield rectangles
do, or protects a window the previous frame did not. Outside X11 a moving
window masks the whole frame (below), so the saving is mostly on X11.

An IDR only takes effect once it reaches the service, and frames encoded
before the growth may still wait in the runner's channel. Each
`EncodedVideoFrame` carries the epoch it enforced. The send path in
`runner.rs` reads `protect_epoch` as it takes each frame from the
channel, drops any frame stamped with an older epoch, and records in
`PrivacyHealth` the epoch of each keyframe once its write succeeds. The
masker forces an IDR on every frame until a keyframe at the current epoch
has been written, so a dropped flush frame is replaced by the next one. A
write already in progress when the epoch increases is not recalled, so at
most that one frame leaves after the growth. A delivered IDR lost on the
network falls back to the cadence (every `2 * fps` frames, which is two
seconds). The transceiver does not handle picture-loss requests today.

#### Window positions and capture time

A window can move between the moment its pixels were captured and the
moment its position was read, so the masker needs window positions that
are no older than the pixels:

- X11: the tracker reads the window tree on the capture connection, inside
  the same `GrabServer` as the `GetImage` or XShm read.
  `X11CaptureBackend::capture_rgba` takes no grab today; #183 and #184 add
  it. The grab lasts one image read plus the property queries. Until then,
  X11 frames use the bracket below.
- wlroots screencopy, which ghost desktops use: the compositor copies
  pixels between the capture request and the `ready` event, so a snapshot
  before the request and one after `ready` bracket them.
- Portal PipeWire, Windows and macOS: buffers arrive on their own
  schedule, so the pixels date from the moment the buffer arrived, or its
  capture timestamp when the backend reports one. The portal PipeWire
  backend stamps a buffer when it dequeues it, before decoding it.

`WindowSnapshotPublisher` keeps every snapshot published over the last
five seconds, up to 512 of them, and records the newest `taken_at` it
dropped. Five seconds covers a bracket at the largest staleness limit of
two seconds: it starts one limit before the pixels and its wait ends one
limit after them.

The capturer gives the masker the pixels' capture span: the instant a
retained buffer arrived (`frame_received_at`), or, for a backend that
reads pixels during `capture_rgba`, from the moment the call began to the
moment it returned. With the staleness limit `L`, the frame's bracket is
every snapshot taken from `L` before the span began through the first
snapshot taken at or after the span ended, no later than `L` after it:

- When no such closing snapshot is in the history yet, the masker waits
  for one, up to `L` past the span's end. A publish wakes it, and the
  capture's cancel flag stops the wait and fails the capture, which
  encodes nothing. A wait that times out fails closed as `Stale`.
- The newest snapshot taken at or before the span began must be no older
  than `L` at that instant, or the frame fails closed as `Stale`.
- When the publisher has dropped a snapshot taken since the bracket's
  start, the bracket is incomplete and the frame fails closed as `Stale`.
- The masker waits only when the policy needs window tracking.

The masker resolves every snapshot in the bracket and masks the union of
what they protect. A new protected window is masked from the first frame
whose bracket includes it, and a window that vanished stays masked while
earlier snapshots in the bracket still show it. A failed or identity-only
snapshot anywhere in the bracket fails the frame closed. A protected
window counts as still when every snapshot in the bracket that shows it
agrees on its bounds. While any protected window is not still, the masker
masks the whole frame, which is growth (an epoch increase and an IDR), so
the input gate refuses all input too. Once the window settles, the mask
shrinks back to its bounds, which reveals and needs no IDR.

Snapshot age is judged against the pixels, not the encode time: every
snapshot in a bracket is no older than `L` when the pixels were captured.
Rule scopes are still judged at encode time, so a temporary rule that
lapsed after the pixels were captured is applied as it stands when the
frame is encoded. After any wait for a closing snapshot, the masker loads
the policy, the protection epoch and the clock again before it resolves
the bracket, so a rule that lapsed during the wait no longer applies.

A PipeWire stream with a static screen hands back the same buffer, with
the same arrival instant, frame after frame. The masker keeps the bracket
of the last capture span, and a frame with the same span reuses it, so a
static screen keeps its mask after the publisher has dropped those
snapshots. The pixels have not changed since the bracket was taken; the
policy and the window scope still apply as they stand.

A retained buffer whose bracket shows a protected window moving, or
whose bracket fails, keeps that verdict for as long as the screen stays
static. While the masker covers the whole frame, the input gate also
refuses the input that could change the screen. The bracket already
trusts a buffer to arrive within `L` of the screen it shows, and a
compositor sends a new buffer whenever the screen changes. The backend
notes each buffer when it dequeues it, before decoding, so it knows
whether the frame it kept came from the newest buffer or a later one was
dropped or is still being decoded. When the kept frame is still the
newest at the instant `t` a capture begins, the screen has therefore not
changed since `t - L`, and the buffer shows it as it was at `t - L`.
Otherwise the masker keeps only the bracket at the buffer's arrival. When `t - L` is later than the buffer's
arrival, the masker also brackets the pixels at `t - L`. When that
bracket shows no protected window moving, the masker uses it and keeps
it for the buffer. On a static screen, the masker masks a window that
stopped moving at its bounds again two limits after it settled, and a
tracker that failed around the buffer's arrival stops failing the frame
once it reads again.

What remains is a window that moves away and back, or appears and
disappears, between two consecutive snapshots in a bracket. The frame can
catch it where no snapshot saw it. The tracker reads at least once per
frame, so that takes a change shorter than one frame interval, unless the
tracker falls behind, which the limits above bound to `L` on each side of
the pixels. X11 has no such gap once the tracker reads inside the grab.

#### Fail-closed frames

A mask source is anything the active policy needs for the current frame:

- the window snapshot, when app rules, the unknown-window shield,
  self-masking or the focus shield (below) are active,
- AT-SPI password rectangles, with `mask_password_fields`,
- secret-pattern rectangles, with `redact_secret_patterns`,
- the lock state, with `blank_on_screen_lock`,
- the lens target, with a lens.

Each source reports when it was taken and whether its last query failed.
A source older than `max(2 frame intervals, 250 ms)` is stale. For window
snapshots that age is measured at the moment the pixels were captured,
and the bracket above adds the rule on the other side of the pixels.
Staleness bounds how far a source may lag the pixels, and no further. A password
field or a secret that appears between two reads of its detector shows
until the next read reports it, which is within that limit.

When a required source fails or goes stale, the masker:

1. encodes a curtain frame as an IDR: the whole frame solid black, with a
   caption that names the kind of failure and nothing else, drawn
   whatever the mask style,
2. sets the shared fail-closed flag, so the input gate releases held input
   and refuses every input command with `mask_source_unavailable`,
3. records the failed source in `PrivacyHealth` and stamps it on each
   curtain frame, and the runner reports a local `SessionEvent::Privacy`
   that names it, and another without a source once it recovers, as the
   stamp changes on the frames it takes from the channel. The capture
   worker drops frames while the channel is full, but it holds a frame
   whose stamp differs from the last one it queued until there is room,
   so neither change is lost,
4. keeps sending curtain frames, so the session and the WebRTC peer stay
   up, until the source recovers or the user removes the rule that needs
   it.

Entering a failure forces the IDR and an epoch increase even when the
previous frame already covered the whole screen, as a moving-window
frame does. Recovery needs no IDR, because revealing cannot leak. A fault in the
masker itself, such as a buffer it cannot paint or an arithmetic overflow,
returns `PlatformError::Capture` and encodes nothing. The capture worker
already stops on an error. No path encodes the unmasked frame instead.

The same checks run before the first frame. The probe frame that
`SessionCapture::open` encodes before calling `request_keyframe()` is
masked like any other.

The lock shield engages the curtain when the session locks. When it
unlocks, the curtain stays up until the user resumes locally, in the GUI
or at the terminal, so the unlock prompt and the desktop behind it never
stream on their own. The service cannot lift it.

### Shared state between capture and input

#### Objects

- `PrivacyPolicyHandle` (#182) holds the current
  `Arc<PrivacyPolicyState>`. Readers clone the `Arc` and take no lock.
  Writers hold one writer lock while they build the next state from the
  current one, swap it in and increase the epoch, so concurrent edits never
  overwrite each other. No lock is held across a capture, an encode or an
  injection.
- `PrivacyPolicyState` is immutable. It holds `revision: u64`, which
  increases on every change, the effective `PrivacyPolicy`, the fields the
  CLI locked, `curtain_active`, and the session's lens selection.
- `WindowTracker` (#184) publishes `Arc<WindowSnapshot>`: `serial: u64`,
  `taken_at`, `capability`, the windows from top to bottom, and the focused
  window. A failed query publishes a failed state, never an empty `Full`
  snapshot.
- `PrivacyHealth`, which the handle carries, holds the runtime flags: the
  fail-closed reason, `protect_epoch`, the epoch of the last keyframe the
  send path wrote, and the last `FrameMask`.
- `ProtectedSet::resolve(policy, snapshot, context)` is a pure function
  in `opendyv-platform`. The context carries the current time, the
  moment the masked pixels were captured, against which it judges the
  snapshot's age, the display whose region masks apply, the snapshot age
  limit, the
  known-window set the unknown-window shield checks, and the workspaces
  and displays the session excludes. It returns the protected rectangles
  in desktop coordinates, each with a reason code and a label, the
  spotlight boxes, and the protection it decided for every window in the
  snapshot, so the gate can check a focused window that has no rectangle.
  When the policy needs a source it lacks, it returns `Unavailable`
  instead. The masker and the input gate both call it, so they cannot
  disagree about what is protected. #187 adds the lens.
  `ProtectedSet::resolve_bracket` resolves each snapshot of a capture
  bracket with it and returns their union, and names the protected
  windows that moved, which protect every point.
- Region masks need no snapshot. An exclusion becomes a rectangle without
  a window, with the `MaskedRegion` reason, widened to every pixel its
  edges touch. A spotlight box narrows to the pixels wholly inside it, and
  while any box is set every point outside the boxes is protected.
- The curtain and the shields whose sources #185 adds sit outside the
  resolver for now. The masker checks the curtain first and needs no
  source for it. Until #185 lands, an enabled password-field,
  secret-pattern or screen-lock shield counts as a missing source, so its
  frames fail closed.
- A protected window's rectangles are its full bounds less the parts that
  shown windows above it cover, counting only the windows the tracker
  marks `is_opaque`. A translucent window, or one the tracker cannot vouch
  for, covers nothing, so the mask spans the whole protected window
  beneath it.
- A window inherits protection from the windows it is transient for, and
  a popup also from any window of its process, through every level of
  that ownership. In allowlist mode the reverse holds as well: a transient
  window or popup that reaches an allowed owner, and no protected one, is
  shown, so the menus and dialogs of an allowed app stay usable. The
  unknown-window shield treats such a window as covered by its owner's
  allow rule.
- A window on an excluded display is protected, and so is the display's
  whole area. The tracker's display match decides which display a window
  is on; a window without one counts as on every excluded display it
  overlaps.
- The resolver lists as pending every new window the unknown-window
  shield masks, unless a deny rule or preset, an excluded workspace or
  display, the self mask or the notification shield holds it or one of
  its owners, since an approval could not show it. A new window held back
  only by the allowlist, its own or its owners', is listed.
- `WindowSnapshot::focused()` returns the focused window, no window, or
  `FocusUnknown` when the tracker cannot tell, as on X11 without an EWMH
  window manager. While focus is unknown, the focus shield assumes a
  protected window may hold it, so whenever any window is protected, every
  popup whose owner the tracker cannot tell is protected too.
- The X11 tracker is `X11WindowTracker` on its own connection, or
  `X11WindowReader` on a caller's connection inside `GrabServer`. It lists
  each child of the root that can show pixels: mapped `InputOutput`
  windows, and unmapped ones whose client the window manager still manages
  with `WM_STATE` Normal or Iconic. Under a reparenting window manager the
  client is the frame's descendant that carries `WM_STATE`, and when no one
  owns the ICCCM `WM_S<n>` selection, each child of the root is its own
  client. A window's id is its client's, which is the id
  `_NET_ACTIVE_WINDOW` and `WM_TRANSIENT_FOR` name.
- An X11 title is `_NET_WM_NAME`, else `WM_NAME`. The tracker reads a
  `COMPOUND_TEXT` `WM_NAME` without escape sequences as ISO 8859-1, and does
  not decode one that switches character sets, so a title rule can miss a
  legacy client that sets no `_NET_WM_NAME`.
- A sole client reparented into a window manager frame takes that frame's
  outer rectangle as its bounds. That rectangle comes from one server
  geometry read, includes the frame's decorations, and avoids combining
  separate frame and client positions during a move or resize. Unreparented
  windows and clients sharing a multi-client frame use the client's root
  rectangle grown by `_NET_FRAME_EXTENTS`. A window counts as visible while
  its frame is mapped, whatever `_NET_WM_STATE_HIDDEN` says, and as minimized
  only when it is unmapped and iconic or hidden.
- X11 focus counts only when the root's `_NET_SUPPORTING_WM_CHECK` holds a
  live window whose own `_NET_SUPPORTING_WM_CHECK` holds its id, and
  `_NET_SUPPORTED` lists `_NET_ACTIVE_WINDOW`. When the active window is
  missing from the reading, the tracker reports focus as unknown.
  Workspaces need the same check. They come from `_NET_WM_DESKTOP` and
  `_NET_CURRENT_DESKTOP`, take their names from `_NET_DESKTOP_NAMES` or
  numbers counted from 1, and the shown workspace covers the root window.
- `_NET_WM_PID` counts only when `WM_CLIENT_MACHINE` is absent or names
  this host, and the executable is the basename of `/proc/<pid>/exe` when
  it is readable. A client in another PID namespace can still report a PID
  that belongs to an unrelated local process.
- When no grab holds the server, a window can disappear between two
  requests, and the tracker leaves it out of the reading. Any other failed
  request fails the whole reading, once the reader has collected every reply
  it asked for, so no error is left in a caller's event queue. The X11
  tracker never sets `is_opaque`, because it cannot vouch that nothing
  shows through a window.
- The Sway tracker is `SwayWindowTracker`. `from_env` uses the user's
  `$SWAYSOCK`, and `new` takes a ghost's own IPC and Wayland sockets and
  its display list. Each connection checks `SO_PEERCRED`: the IPC socket
  and the Wayland display must belong to the same process, so a stale or
  foreign `$SWAYSOCK` fails the reading. A reading is `GET_WORKSPACES` then
  `GET_TREE` on one connection under a two-second deadline. When the two
  disagree on which workspace each output shows, or a visible window that
  is not sticky sits on a workspace no output shows, the tracker reads
  again, and after three tries the reading fails.
- A Sway window is a container with a `shell`. Its id is the container
  id, its title the container name, and its class, instance, window type
  and transient owner come from `window_properties` for an XWayland
  window. Its bounds are `rect` grown upward by its title bar, which sway
  leaves out of `rect`: `deco_rect.height`, times the number of siblings
  when the parent is stacked. A hidden tab of a shown tabbed or stacked
  parent counts as shown, with bounds equal to its own title, which sits
  at `deco_rect` from the parent's corner, unless a fullscreen window
  hides the titles. Fullscreen windows stack above
  floating ones, which stack above tiled ones; hidden windows come last.
- Sway focus is the view the tree marks `focused`, which follows one
  seat. A layer-shell surface that takes the keyboard does not show in the tree,
  so focus can name a window that has lost the keyboard to a launcher or
  a lock screen. The display of a window on the user's session comes from
  the display discovery the capturer uses, read again whenever sway's
  output layout changes.
- `WindowQuery::popups_known` says whether the tracker lists popups and
  notifications. X11 does; Sway does not. When it is false, a shown
  protected window protects the whole area of every shown workspace it
  overlaps, or the context's display when it overlaps none, with reason
  `unowned_popup`. A window protected only because it is opendyv's own
  keeps its own bounds, because opendyv opens no popups. The notification
  shield refuses such a reading with `NotificationsUntracked`, so a
  session that has it on fails closed.
- `PrivacyMaskProvider` is what `H264ScreenCapturer` masks with: the
  handle, the tracker's `WindowSnapshotPublisher`, and the session's
  `WindowScope`, which holds the known windows and the excluded workspaces
  and displays the context needs.
- `FrameMask` describes the last encoded frame: the policy revision, the
  protection epoch, the newest snapshot serial in the frame's bracket, the
  encoded rectangles and their
  desktop footprint, which is every desktop point whose encoded pixel the
  frame masked. Every encoded frame has one, empty when nothing is masked.
  The masker stores a new one only when a field changes, so an unchanged
  frame keeps the previous value.

#### Runner wiring

`run_on_desktop` in `crates/opendyv-app/src/runner.rs` builds one handle
and one tracker for the session's display. It passes clones to
`SessionCapture::open`, and so to `H264ScreenCapturer`, and to
`DesktopCommandExecutor` through a new `ExecutorConfig` field. Before
`connect_with_capture` opens capture and signaling, it checks the
capabilities the policy needs, listed in the matrix below. If one is missing,
the session stops with an error that names the supported alternatives,
before any frame is encoded or any offer is sent. Procedure runs, MCP
sessions (#191) and ghost sessions get the same binding. A ghost session's
tracker uses the ghost's own sway IPC socket.

As built in #183:

- The handle comes from the saved preferences and `CliPrivacy`, which no
  flag fills yet. A session whose preferences cannot be loaded stops with
  an error that quotes nothing from the file, because an MCP client reads
  it, and points at `opendyv doctor` for the reason. The masker is bound
  before the probe frame.
- A session on the user's desktop picks its tracker the way
  `probe_window_tracking` does. A thread reads it twice per frame
  interval, no more often than every 5 ms, and only while the policy
  needs window tracking, so a session without window rules never queries
  the window system. Ghost sessions have no tracker until #191, so their
  window rules refuse to start.
- The check before signaling refuses an enabled shield whose source does
  not exist yet (#185). It then reads the tracker once and resolves the
  policy as the first frame would, so a missing, failed, identity-only or
  notification-blind source stops the session with the resolver's reason.
  The check runs with `--no-video` too, since the input gate (#186) needs
  the same sources. With `confirm_on_app_switch` or
  `confirm_on_terminal_type` on, it also needs a fresh window snapshot
  with positions and focus, so a session without one stops before
  signaling. Before #186 added this check, such a session started and
  refused each command with `window_tracking_unavailable`.
- A capture cancelled while it waits for a window snapshot, at startup or
  mid-session, is shutdown: the capture worker returns without an error.

#### Unviewable and unaddressable

A desktop point is addressable only if it lies outside both the protected
set resolved from the latest state and the desktop footprint of the last
`FrameMask`. The first check catches a rule that has not reached a frame
yet. The second refuses clicks on anything the model sees masked,
including the resampler and alignment margins. Every protected point is
both unviewable and unaddressable, and the margin pixels around it are
unaddressable too.

### Input gate in `DesktopCommandExecutor`

The gate runs in `execute_inner`, after the overlay, control and `Inspect`
commands return and after the `is_input_command` check, before the
`--dry-run` return, the Perfuncted call and the worker request. Every input
backend passes through that point: enigo, the portal, ydotool, Perfuncted
and the ghost EIS bridge. Overlay and annotation commands inject nothing
and are not gated. `release` is never refused.

For each command the gate loads the state and the snapshot, then:

1. refuses everything while the curtain is up, the fail-closed flag is set
   or a lens is paused or unanchored;
2. refuses when the policy needs window data and the snapshot is missing,
   failed or stale;
3. resolves every desktop point the command will produce, with the same
   functions the driver uses (`resolve_xy`, `resolve_move_target`): both
   ends of a drag and the segment between them, the current pointer
   position for in-place clicks and scrolls, and for a relative move the
   current position, the destination that adding the delta gives with
   checked arithmetic, and the segment between them. When the backend
   cannot read the pointer, as with ydotool, those commands are refused
   while any spatial rule is active;
4. refuses a point that is not addressable, that lies outside an active
   spotlight, geofence or lens, or whose topmost window is denied, outside
   the allowlist, unknown and pending, or opendyv's own window under
   `mask_self`;
5. for keyboard commands, applies the same window checks to the focused
   window, and refuses a `hotkey`, `press` or `hold` whose chord, together
   with the modifiers already in `HeldState`, matches a denied hotkey;
6. for the local confirmation gates (`confirm_on_app_switch`,
   `confirm_on_password_field`, `confirm_on_terminal_type`), releases held
   input and returns a confirmation request to the runner instead of
   calling a driver. The runner asks through its existing confirmation
   path: `SessionHooks.confirm`, the interactive terminal prompt, or MCP
   elicitation. The request carries the state revision, the target
   window's identity and the gate that asked, and an approval covers that
   command ID with those three values, once. With no handler and no
   interactive terminal, the command is refused. While a held key is down,
   the gate refuses with `confirmation_unavailable` instead of asking,
   because the command would run without that key once it is released;
7. records the state revision and snapshot serial it used. If either
   changes before the driver call, steps 1 to 6 run again. A new snapshot
   alone leaves an approval standing while the re-run asks the same gate
   about the same target at the same revision. Any other difference voids
   it, so the command asks again or is refused. A command reads windows
   only from a snapshot taken at least 50 ms after the previous command's
   input ended, and after any approval it uses, so a click, a shortcut or
   an answer that moves focus shows in the windows it is checked against.
   The executor waits for such a snapshot up to the snapshot age limit and
   then refuses with `window_tracking_unavailable`.

A refused command releases every held key and button and calls no driver.
It returns `CommandExecutionResult` with `ok: false`, `error` set to
`blocked_by_privacy_policy:<code>`, and no `output`. The result serializer
in `crates/opendyv-protocol/src/events.rs` sends a failed result's `error`
as the wire `code` and drops any `output` that is not a JSON object, so
that string is the reason the service sees. The codes are
`curtain_active`, `mask_source_unavailable`, `lens_paused`,
`lens_unanchored`, `window_tracking_unavailable`, `pointer_unknown`, `masked_region`,
`outside_geofence`, `denied_app`, `unknown_window`, `self_window`,
`denied_hotkey`, `confirmation_denied`, `confirmation_unavailable` and
`release_uncertain`. The result carries no window title, app ID, rule
label, field contents or matched text. `ComputerInputNack` stays a batch
message. The local audit `SessionEvent::PrivacyAudit` names the code and
the rule label, and adds the window title only with
`--audit-window-titles`, as the flag list below limits it. Each confirmation the gate asks locally writes one
too, naming the gate. Neither reaches the wire or an MCP client.

When a release fails, `HeldState` keeps the entry marked
`release_uncertain`, as it does today, and the gate refuses every command
except `release` with `release_uncertain` until a release succeeds.

The gate also runs under `--dry-run`, so a dry run reports a blocked
command as blocked and an allowed one as `dry-run`.

The check and the delivery are atomic only where the platform allows it:

- X11 pointer commands: while any window rule is active, pointer commands
  go through the grab-verified XTest path (`capture::x11_dispatch_pointer`)
  whatever the selected backend. The window checks run in its `validate`
  callback, against a window tree read on the same connection under the
  grab. enigo cannot take part, because libxdo sends on its own
  connection, which would block behind another connection's grab.
- X11 keyboard commands, Wayland and ghost sessions, Windows and macOS:
  drivers send a command's events one at a time, and the gate re-checks
  the focused window, or the window under the target point, right before
  each one. While a window rule is active, `text` goes to the driver one
  character per call. A failed re-check stops the command and releases
  held input. A window that takes focus or maps under the pointer between
  a check and its event can still receive that one event. The
  unknown-window shield narrows this for new windows, and a `--ghost`
  session keeps the user's protected apps off the desktop the model
  drives.

### Platform capability and fail-closed matrix

`WindowTrackingCapability` has three values. `Full` gives geometry,
identity, stacking and focus. `IdentityOnly` gives identity and focus
without geometry. `Unavailable { reason }` gives nothing.
`opendyv doctor --json` reports it without prompting, with the window
`source` that produced it and the `limits` that source carries.
`probe_window_tracking` picks the source from the session alone: an X11
session reads the X server, a Wayland session with `$SWAYSOCK` reads sway
IPC, and any other session is `Unavailable` with a fixed reason. The probe
takes one bounded reading, so a source that fails reports `Unavailable`
with the error.

| Session | Window source | Capability | Pixel timing | Input check |
| --- | --- | --- | --- | --- |
| X11 | X server tree and EWMH properties | `Full` | Atomic under `GrabServer` | Pointer atomic, keyboard re-checked |
| Sway, and wlroots with sway IPC | `GET_TREE` on `$SWAYSOCK` | `Full` for toplevels | Snapshots around the buffer | Re-checked per event |
| Ghost desktop | `GET_TREE` on the ghost's own IPC socket | `Full` for toplevels | Screencopy bracket | Re-checked per event |
| GNOME, KDE, other Wayland without a geometry IPC | None | `Unavailable` | Not used | Not used |
| Other wlroots with foreign-toplevel only | `zwlr_foreign_toplevel_manager_v1` | `IdentityOnly` | Not used | Focus only |
| Windows | Win32 window enumeration | `Full` | Snapshots around the buffer | Re-checked per event |
| macOS | `CGWindowListCopyWindowInfo` | `Full`, with Screen Recording permission | Snapshots around the buffer | Re-checked per event |

Focus shield: while a protected window has keyboard focus, every popup
surface whose owner the tracker cannot tell is protected. Menus and
tooltips open from the focused window, and most trackers cannot tie them
to it.

- X11: stacking and geometry come from the X server (`QueryTree`,
  `GetGeometry`), which is authoritative, rather than from
  `_NET_CLIENT_LIST_STACKING`, which the window manager maintains and
  which leaves out override-redirect windows. Identity and focus come from
  `WM_CLASS` and EWMH (`_NET_ACTIVE_WINDOW`, `_NET_WM_PID`,
  `_NET_FRAME_EXTENTS`, `_NET_WM_WINDOW_TYPE`), which applications and the
  window manager set. Override-redirect children of the root are menus,
  tooltips and notification bubbles. One inherits protection from a window
  with the same `_NET_WM_PID` or `WM_TRANSIENT_FOR`. Otherwise its owner is
  unknown, and while any protected window is mapped it is protected too.
  Without an EWMH window manager, rules that need focus refuse.
- Sway: `GET_TREE` reports containers only, with logical rectangles that
  include decorations, `app_id` or `window_properties.class`, `pid`,
  `focused`, `visible` and the workspace. It does not report xdg-popup or
  layer-shell surfaces, so a denied app's menus and tooltips, and
  notification daemons such as mako, have no geometry. On the user's own
  Sway session, the user's pointer can open a protected window's popups
  whether or not it has focus, so a protected window that is visible on
  the output protects the whole output. `mask_notifications` is
  `Unavailable` and refuses to start; a region mask over the notification
  corner is the alternative. Reads have a bounded timeout. The doctor
  lists both limits. A tab that holds a split container shows sway's
  summary of it, such as `H[app app]`, in the tab bar. The tracker lists
  only windows, so that tab title is not masked.
- Ghost desktop: the tracker uses the ghost's own `sway-ipc.*.sock`, never
  the host's `$SWAYSOCK`. ADR-0004 keeps that socket away from confined
  branch applications; opendyv itself uses it. A ghost desktop has no
  physical pointer, and opendyv knows where its own pointer is, so the
  whole output is protected only while a protected window has focus or
  lies under the pointer. Otherwise the ghost keeps per-window masks. The
  other Sway gaps apply. #184 adds the constructor that takes the ghost's
  sockets; #191 wires it into ghost sessions and adds the focus and
  pointer relaxation. Until then a ghost tracker covers the whole output
  as the user's session does.
- GNOME, KDE and other Wayland compositors without a geometry IPC withhold
  global window positions from unprivileged clients. GNOME Shell's
  introspection interface and KWin scripting are not used. App, title,
  unknown-window, self-mask and notification rules on full-display capture
  refuse to start before signaling, and the error names the alternatives:
  region masks and spotlight, the curtain, the portal window lens, or
  `--ghost`. X11 queries through XWayland never stand in for native
  windows: a Wayland session without `$SWAYSOCK` is `Unavailable` even
  when `DISPLAY` is set, and the probe gives the same answer every time.
- `IdentityOnly` sessions refuse masking rules the same way. Keyboard focus
  rules may use the identity.
- Windows: `EnumWindows` z-order, `DwmGetWindowAttribute` with
  `DWMWA_EXTENDED_FRAME_BOUNDS` (or `GetWindowRect`) and `DWMWA_CLOAKED`,
  `GetWindowThreadProcessId`, `QueryFullProcessImageNameW`,
  `GetForegroundWindow` and `WindowFromPoint`. Bounds are physical pixels
  only in a per-monitor DPI aware process, and the tracker reports
  `Unavailable` otherwise. Cloaked windows, such as those on other virtual
  desktops, count as hidden.
- macOS: `CGWindowListCopyWindowInfo` with
  `kCGWindowListOptionOnScreenOnly` and
  `kCGWindowListExcludeDesktopElements` gives front-to-back order, bounds
  in points, owner PID and name, and layer. The bundle ID comes from the
  owning application. Without Screen Recording permission window titles
  are missing, so title rules refuse. macOS builds are not in CI until #199
  lands.

Region masks, spotlight and the curtain need no window data and work in
every session that can capture. The lock shield needs a lock source:
logind and `org.freedesktop.ScreenSaver` on Linux (#185), the lock and
unlock events of `WTSRegisterSessionNotification` on Windows, and the
`com.apple.screenIsLocked` and `com.apple.screenIsUnlocked` notifications
on macOS. #191 adds the Windows and macOS sources with its trackers. With
no working lock source, the shield is `Unavailable`, and a session that
has it on refuses to start.

### Coordinate spaces and App Lens

Spaces:

- Desktop: the bound display's `DisplayCoordinateSpace`, which is physical
  root pixels on X11 and Windows and logical pixels on Wayland and macOS,
  with the global origin of `DisplayInfo { x, y, width, height }`. Input
  drivers receive desktop points, from `DisplayInfo::resolve_point` and
  `resolve_frame_point`. The resolver and the gate work here, and every
  tracker converts its own units into it.
- Display-normalized: `[0, 1]` on each axis of the bound display. Saved
  regions use it, so a region survives a resolution or scale change.
- Source: the captured frame, `source_width` by `source_height` in
  `CaptureGeometry`. These are physical pixels, so they differ from the
  desktop on HiDPI Wayland and macOS.
- Encoded: `encoded_width` by `encoded_height`, even, at least 16, capped
  by `max_width` and H.264 Level 3.1 (`compute_encoded_dimensions`).
- Lens: the encoded frame of a lens session, and the coordinates the model
  sends against it.

Rules:

- A protected rectangle converted into any pixel space rounds outward:
  floor the start, ceil the end. A spotlight or lens rectangle rounds
  inward. A fractional scale such as 1.25 grows a mask by under one pixel
  per conversion and never shrinks it.
- The gate tests the exact desktop point the driver will receive, after
  clamping.
- Desktop to source uses the frame-to-display ratio, as above.
  `DisplayDiscovery::physical_sizes` gives exact modes where the compositor
  reports them.
- AT-SPI screen extents are desktop coordinates on X11. A Wayland client
  does not know its global position, so its screen extents cannot be
  trusted there. On Wayland the password and secret shields take extents
  relative to the window and add the tracker's window origin, which needs
  a `Full` tracker.

App Lens (#187):

- Crop lens on X11, Sway and ghost desktops: the tracker gives the target
  window's desktop rectangle. The masker crops the source to it before
  resampling, the encoded size comes from `compute_encoded_dimensions` on
  the crop, and foreign windows that overlap the target are masked inside
  the crop. `LensTransform { revision, origin, size, encoded_width,
  encoded_height }` maps lens coordinates to the desktop with the same
  proportional mapping `resolve_frame_point` uses, with the lens rectangle
  in place of the display. `resolve_encoded_point` goes through it, and
  `Inspect` reports the lens size instead of the display size.
- Portal window lens on GNOME and KDE:
  `H264ScreenCapturer::open_portal_window_cancellable` has `SelectSources`
  ask for window capture (`types` 2) alone, and only when the portal's
  `AvailableSourceTypes` advertises it. Otherwise it fails before any
  chooser shows. It accepts only a stream whose `source_type` is 2, and
  monitor capture keeps rejecting any other `source_type`, so neither mode
  takes the other's stream.
- The portal reports a stream's `position` only for monitors, and only
  once, at `Start`, so a window that moved afterwards would leave it
  stale. A portal window lens never anchors on it, even where a compositor
  sends one. The lens is unanchored: `LensTarget::PortalWindow` with the
  stream's encoded size and no `LensTransform`. The capturer points the
  session's lens slot at it when the lens is set, and follows the window's
  size with a new revision and an IDR. Capture fails while no lens or
  mask stage is set, and a frame streams only while the slot holds that
  unanchored lens; any other state streams a curtain frame. A slot that
  shows a portal window stays on it: it can pause, but never clears or
  takes a desktop rectangle, so its input stays refused.
- An unanchored lens refuses every input command except `release`,
  keyboard included. The gate checks it last in step 1, so
  `release_uncertain`, `mask_source_unavailable`, `curtain_active` and
  `lens_paused` take precedence while they apply, and `lens_unanchored`
  is the code only when none of them does. Each of those refuses the
  command too, so the session stays watch-only whichever code it reports.
  Nothing ties the portal's window to a tracker window, and GNOME and KDE
  have no tracker, so focus cannot be checked. Becoming unanchored releases held input, as a pause does. The
  session is watch-only: `Inspect` reports `lens=watch_only` with the
  window's frame size in its local output, and the frames carry the
  annotations, since the desktop overlay window cannot place them over
  the window.
- Region masks, spotlights, window rules, the password and secret shields,
  and excluded workspaces or displays cannot be placed on a window frame.
  While any of them is active, the frames are labeled curtain frames. The
  curtain and the lock shield work as on any capture. A monitor capture
  never streams through an unanchored lens. A session that needs input on
  one window uses `--ghost`, or a crop lens where a geometry tracker
  runs.
- A move or resize changes `LensTransform`, rebuilds the encoder when the
  encoded size changes, and forces an IDR. When the target is minimized,
  closed, or on a workspace no longer shown, the lens pauses: a labeled
  curtain frame as an IDR, held input released, and every input command
  refused with `lens_paused`. A paused lens never widens to the display.
- The capture loop drives these changes. Before each capture it reads the
  tracker's latest snapshot and moves the lens to the hull of the target's
  shown windows, or of the outputs that show its workspace, clipped to
  the bound display. The frame it then encodes carries the new revision,
  so keys refused for a stale revision pass again one frame later. A
  snapshot without fresh positions leaves the lens as it is, and that
  frame fails closed as any lens frame does. The executor's `follow_lens`
  watches the lens and releases held input whenever it pauses.
- `--app-lens` and `--workspace-lens` turn a lens on for `run`, `gui` and
  `mcp`. `exec` has no video to crop, so it takes neither. The session
  binds its policy and tracker, reads the tracker once, and names the
  target in that reading: a window id must name a window in it, an app must
  have a window in it, and a workspace must be shown or hold a window. An
  app without `FIELD=` takes the first identity field, in `--deny-app`
  order, that one of its windows carries, since a lens holds one
  `AppMatch`. A session without full window tracking, a ghost session,
  whose tracker is not wired yet, and a session with `--no-video` stop
  before signaling. The tracker then reads the windows on every refresh
  period while the lens lasts, whatever the policy needs.
- The capture gets the executor's own slot, so the gate enforces the lens
  the video shows. A desktop lens starts on the whole display, and the
  first frame moves it onto its target, or pauses it, before reading any
  pixel. `run_managed_session_with_audio` drives `follow_lens` beside the
  session loop until the loop ends. `--app-lens portal` opens the capture
  with `open_portal_window_cancellable` and a dry-run executor, so no input
  backend checks the display layout, and the session prints that it is
  watch-only. It starts no desktop overlay window, since nothing says where
  the window sits on the display; the annotations go into its frames.
- The desktop overlay window covers the display, so under a shown lens the
  capture tells it the lens's rectangle with the picture size, and it draws
  the annotations over that rectangle only. A paused lens keeps the last
  rectangle; no lens restores the whole display.

### Preferences, profiles and precedence

#### File

- Location: the `ProjectDirs` config directory for opendyv, such as
  `$XDG_CONFIG_HOME/opendyv` on Linux, or `OPENDYV_CONFIG_DIR` when it is
  set to an absolute path, for tests and isolated runs. The file is
  `preferences.json`.
- Unix: the directory is created with mode `0700` and the file with
  `0600`, at creation rather than by a later `chmod`. A write goes to a
  temporary file in the same directory, is synced, and is renamed over the
  old file, and then the directory is synced. Loading refuses a file or
  directory that another user owns or that is group- or world-writable,
  and does not follow a symlink to the file. Rule names reveal which apps
  the user considers sensitive, so a group- or world-readable file is
  tightened to `0600` through its open descriptor before it is read, and
  loading refuses the file if that fails.
- Windows: the file lives in the user profile and inherits its ACLs.
- Only persistent rules are saved. `Session` and `TemporaryUntil` rules
  live in memory.

#### Schema

```json
{
  "schema": 1,
  "active_profile": "Default",
  "profiles": {
    "Default": {
      "app_policy_mode": "denylist",
      "presets": ["password_managers", "authenticators", "auth_prompts"],
      "app_rules": [
        { "id": "r1", "label": "Vault", "mode": "deny", "match": { "app_id": "org.example.Vault" } },
        { "id": "r2", "label": "Private window", "mode": "deny", "match": { "title_glob": "*Private Browsing*" } }
      ],
      "regions": [
        { "id": "z1", "label": "Chat", "kind": "exclude", "display": "DP-1", "rect": [0.75, 0.0, 0.25, 0.4], "enabled": true }
      ],
      "mask_style": "opaque_labeled",
      "shields": {
        "mask_self": true,
        "mask_notifications": false,
        "mask_password_fields": false,
        "redact_secret_patterns": false,
        "mask_unknown_windows": false,
        "blank_on_screen_lock": true,
        "mute_mic_on_curtain": true
      },
      "input_gates": {
        "confirm_on_app_switch": false,
        "confirm_on_password_field": false,
        "confirm_on_terminal_type": false,
        "denied_hotkeys": ["ctrl+alt+delete", "super+l"]
      }
    }
  }
}
```

`rect` is `[x, y, width, height]` in display-normalized coordinates, and
must be finite, inside `[0, 1]` and non-empty. `display` names the output
by `DisplayInfo::name`; a region without it applies to whatever display
the session binds. All matchers in one rule must match, and deny beats
allow when both match.

Loading fails closed. A missing file means defaults. A file that exists
but cannot be read or parsed, carries a `schema` newer than this build, or
has a field this build does not know stops the session with an error that
names the file and the problem. An unknown field could be a restriction
that a newer version added, so ignoring it could weaken the policy.

#### Precedence

From lowest to highest: built-in defaults, the active profile, session
overrides, CLI flags.

- A toggle takes its value from the highest layer that sets it.
- Lists are unions: app rules, regions, denied hotkeys and presets. A higher
  layer removes a lower layer's entry only by an explicit removal.
- CLI flags only add restrictions or choose the profile, and what they set
  is locked for the session. A session override, a GUI edit, a timed
  reveal or an MCP client may add restrictions on top, but cannot disable,
  remove, shrink or reveal a locked entry, or switch a CLI allowlist back
  to a denylist. The GUI shows locked fields as read-only.
- Session overrides come from the user, through the GUI and the runner's
  `/curtain` command. They may weaken profile and default settings for the
  current session, since the user chooses to. While the curtain is up and
  the `mute_mic_on_curtain` shield is on, the runner drops captured
  microphone frames before they reach the transport. `/privacy` changes nothing.
  It prints the profile, the curtain, how many app rules and regions the
  policy has, which presets, shields and input gates are on and which
  hotkeys it denies, and names no app rule, title pattern or region.
- An MCP client may only add session-scoped restrictions. It may read a
  summary (`curtain_active`, whether app rules or region masks exist), but
  not rule names or window titles. The MCP task accepts only `prompt` and
  `timeout_secs` today, and any privacy argument added later follows this
  rule.
- The remote service cannot change the policy. No wire command reaches
  the handle.

An accepted change increases `revision`. A refused change leaves the state
as it was and returns the lock that refused it.

#### Command-line flags

`run`, `gui`, `exec` and `mcp` take the same privacy flags, and each one
becomes a session-scoped edit with origin `Cli`. `--privacy-profile`
switches the profile first. The restrictions follow: `--deny-app` and
`--deny-title` rules, `--mask-region` regions, the `--spotlight` region,
`--deny-hotkeys` and the three `--confirm-on-*` gates. The `--allow-app`
and `--allow-title` rules come next, followed by the switch to an
allowlist they need, so `only_restricts` sees a denylist when it checks
them. The `--mask-unknown-windows` and `--mask-self` shields come last.
`only_restricts` refuses an allow rule while the unknown-window shield is
on, since the rule would accept windows the shield hides. Putting the
shields last lets a session pass `--mask-unknown-windows` with allow flags,
while a profile that already has the shield on refuses them. An allowlist
also takes the saved allow rules, because lists combine by union.

- A rule or region a flag adds has an id that starts with `cli-`, with a
  `-2`, `-3` or later suffix when a saved rule or region already has that
  id, and an empty label, so its mask shows the generic default. A `--mask-region`
  label is the user's own text. A `--deny-app` or `--allow-app` value
  without a `FIELD=` prefix adds one rule per identity field.
- `--geofence` is another name for `--spotlight`. The policy has no
  input-only fence, and a spotlight already refuses input outside it with
  `outside_geofence`. There is one per session, since a second would
  widen the first.
- An edit the handle refuses stops the session before signaling, with an
  error that names the flag.
- `exec` binds the same policy and tracker for its one command, with no
  one to ask, so a confirmation gate refuses with
  `confirmation_unavailable`.
- `--audit-window-titles`, on `run` and `gui` only, adds window titles to
  the local audit. `mcp` has no such flag. The stderr line names the title
  only when stderr is a file or a pipe, and the launcher log never does,
  since a terminal or launcher on the shared screen streams like any other
  window.

### Boundaries between the sub-issues

| Boundary | Data contract | Failure semantics |
| --- | --- | --- |
| Policy (#182): store, CLI and GUI to `PrivacyPolicyHandle`, and the handle to every consumer | `PrivacyPolicyState` with `revision`, the effective `PrivacyPolicy` and its locks. `update(edit, origin)` returns the new revision or the lock that refused it. | A bad preferences file stops startup with an actionable error. A refused edit changes nothing, and readers never see a partial edit. |
| Window tracker (#184): to the resolver, masker, gate, picker and lens | `WindowSnapshot { serial, taken_at, capability, windows, focused }`, where `focused` can be unknown. Each `WindowInfo` has desktop bounds including frame extents, stacking order, identity, focus and visibility, popup, notification and auth-prompt flags, `is_self`, and `is_opaque`, which a tracker sets only when nothing beneath the window can show through it. | A query error or timeout publishes a failed state, and consumers that need it fail closed. Never an empty `Full` snapshot. `Unavailable` at startup stops a session that needs it, before signaling. |
| Masker (#183): `H264ScreenCapturer` to the transport, gate and UI | Encoded input inside every protected rectangle depends on the policy alone. `FrameMask` after each frame. IDRs per the rule above. The enforced protection epoch on every `EncodedVideoFrame`, and the send path drops frames from an older epoch. | A source failure gives curtain IDRs and sets the fail-closed flag. A masker fault returns `PlatformError::Capture` and encodes nothing. |
| Shields (#185): AT-SPI, the secret scanner and the lock monitor to the resolver, and AT-SPI to the gate | Timestamped rectangle sets with a kind, `is_focused_node_password()`, and the lock state. | With a shield on, an unreachable source stops startup, and mid-session gives fail-closed frames until it recovers or the user turns the shield off. After an unlock the curtain stays up until the user resumes locally. Matched text never leaves the scanner, including in errors and logs. |
| Input gate (#186): executor to the runner and the wire | One decision per command before any driver call, with the codes above, and a re-check before each event where delivery is not atomic. Held input released on every refusal. Dry runs gated. | An error while deciding refuses the command. A failed release refuses every command except `release` until a release succeeds. |
| App Lens (#187): lens to the masker, gate and `Inspect` | `LensTransform` with its revision, and the lens state, active or paused. | A lost target pauses the lens, which never widens. A portal window lens is unanchored and watch-only. |
| Preferences UI (#188, #189, #190): GUI to the handle and the store | An edit applies to the handle first, then persists. The picker resolves identity through the tracker and creates `AppRule` drafts; a sanitized title is shown locally and never sent. The GUI confirm handler denies on close, timeout or revocation. | A locked field refuses the edit. A failed save keeps the live change and shows the error. On an `Unavailable` tracker, the picker offers the portal lens and the app list. |
| MCP, procedures, ghost sessions and `Inspect` (#191): the policy to each | The same handle and gate. Procedure replay stops at a step that targets a protected window or region, and never skips it. Procedures store no frames today (see `docs/src/security.md`), and any later frame evidence comes from the masked buffer. Ghost trackers use only the ghost's socket. Windows and macOS trackers and lock sources. | As each part above. |
| Verifier (#192): `opendyv-lab` against the built binary | Checks each promise here: no decoded decoy pixel at native and downscaled sizes, an IDR on the frame that adds a mask, no input at the decoy, and refusal before signaling on an `Unavailable` tracker. | A failed check fails CI. |

## Consequences

While rules are active, every frame gets a paint pass and a comparison,
and each growth in protection costs an IDR. Dragging a hidden window costs
none on X11. Elsewhere the whole frame is masked while it moves. On X11,
capture holds the server for one image read per frame while window rules
are active, and other X clients wait for that long.

Masks cover a little more than the protected area: the resampler margin,
rounding and even alignment add up to four encoded pixels per side at
the same size or when downscaling, and more when a small lens crop is
upscaled. The gate refuses input there too.

GNOME and KDE users get region masks, spotlight, the curtain and a
watch-only portal lens, but no app rules on full-display capture. On
their own Sway session, users get app rules that blank the output while a
protected window is visible, and no notification shield. Ghost desktops
keep per-window masks. `opendyv doctor` and session start report those
limits.

The remaining risks are named above: outside X11, a window that moves or
appears between two snapshots and is gone by the next one; a password
field or secret shown before its detector's next read; wherever input is
not atomic, the one event that can land between a check and its
delivery; and identity spoofing by local processes, which
`.github/SECURITY.md` leaves out of scope.

The send path has to drop frames from an older epoch and report which
keyframes it delivered, and `EncodedVideoFrame` gains an epoch field.

This ADR stays Proposed while the sub-issues build it. A sub-issue that has
to change a contract here edits this file in the same pull request. #192
marks it Accepted once its verifier passes.
