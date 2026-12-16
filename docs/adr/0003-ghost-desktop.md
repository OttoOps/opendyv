# 0003. Bind ghost capture and input to private sockets

Date: 2026-12-15

Status: Accepted

## Context

The launcher has to stay on the user's desktop while the session controls
a second desktop. Changing the process environment would redirect other
Wayland clients in the launcher. A fallback to the host after a failed
connection could send a keystroke to the user's focused window.

## Decision

Start headless sway and a private session bus under one supervisor.
Pass the Wayland socket path to display discovery, the wlroots screencopy
client and the virtual input devices. Reuse the lab's EIS bridge on a
private socket so the executor can keep its existing keyboard and pointer
handling. A failed connection ends that operation. Dry runs skip the bridge
and the input worker.

Use a systemd user scope where available. The supervisor also acts as a
child subreaper so it can retain applications that detach on systems
without a user manager. Record its identity before starting any children.
After a crash, the next start checks each directory lock and stops the
abandoned session before removing its files.

## Consequences

The compositor has to support shared memory screencopy and, for live
input, virtual keyboards and pointers. Revisit the capture protocol if
sway drops support for `zwlr_screencopy_manager_v1`.

Applications keep access to the user's home directory. A private browser
profile prevents forwarding a launch to an existing instance, but an edit
to a file in the home directory persists after the ghost exits. Isolating
those edits would require a separate filesystem policy.
