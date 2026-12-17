# 0012. Judge timed mask reveals when they are read

Date: 2026-12-17

Status: Proposed

Adds the timed reveal that
[ADR-0005, Precedence](0005-privacy-firewall.md#precedence) names to the
policy state in that ADR.

## Context

A user sometimes wants the model to see a masked region or a blocked app
for a moment. Turning the mask off and on again risks leaving it off. A
reveal has to end by itself, with a minimized or stalled launcher, and has
to leave the curtain and every other mask in place.

Temporary scopes already exist for app rules
(`RuleScope::TemporaryUntil`), which the masker compares with its own
clock. A temporary allow rule can't express a reveal: a deny rule wins
over an allow rule, and regions have no allow form. Removing the mask and
adding it back later needs a timer that can fail.

## Decision

Keep a list of reveals in the policy state, next to the policy and outside
it. `PrivacyPolicyState::policy()` still returns every mask, so code that
knows nothing about reveals masks the area. The masker, the input gate and
the pending window list ask for the enforced policy at one instant, which
leaves out only the masks whose reveals hold then. Nothing has to run when
a reveal ends. The masker sees the mask grow, raises the protect epoch and
encodes an IDR, as it does for any other growth.

A reveal names one enabled Exclude region, one enabled deny rule or one
preset. A spotlight shows its own area, so it has nothing to reveal. The
handle refuses a reveal of an entry that a command-line flag locks, and
refuses reveals from MCP clients. The curtain, a profile switch and any
change to the entry end its reveal. Reveals are never saved.

A reveal that lasts until focus loss starts at once, because the launcher
has focus when the user asks for it. It waits up to 15 seconds for a
window under the mask to take focus, then holds only while that same
window, by ID, lifetime and process, keeps focus and stays under the mask.
Each reader needs a snapshot that is fresh and knows the focus, and capture needs the reveal to hold in every reading that brackets the frame's pixels, so a window that takes focus just before a capture stays masked. The
tracker thread ends the reveal for good when focus leaves, the tracker
fails or two readings are further apart than the staleness limit, so a
reveal never resumes after a gap. Where the desktop doesn't report focus,
the handle refuses this kind and the launcher says why.

## Consequences

An input command that starts during a reveal is checked again before each
later driver event, so it stops when the reveal ends. Pixels that were
sent during a reveal can't be recalled.

Reveals live in the session's own policy. The branches of a fork each
have a policy of their own, so a reveal in the launcher leaves them
masked.

While a reveal waits on focus, the tracker keeps polling even when no
other rule needs window positions.
