# 0008. Run a headless GNOME Shell at 125% as its own lab session

Date: 2026-12-16

Status: Proposed

## Context

Issue #242 asks the validation lab to cover GNOME, the default Ubuntu
desktop, at a fractional scale. The X11 and Wayland sessions use Xvfb and
Sway at scale 1 on Ubuntu 24.04. GNOME differs in what opendyv depends on:
it has no `wlr-layer-shell`, so the desktop overlay of ADR 0007 refuses to
start; it scales Xwayland clients natively, so X11 and Wayland report
different sizes for one monitor; and its screenshot and screen-cast APIs
are its own.

GNOME Shell 51 can run headless with a virtual monitor and a hidden
`--automation-script` option that loads a module into the shell. It aborts
without a system bus, and the stock `dbus-daemon` configuration activates
host services such as GVFS and Evolution. `org.gnome.Shell.Screenshot`
answers only callers it trusts, or any caller in unsafe mode, which also
puts a warning icon in the top bar.

## Decision

`lab/smoke gnome` runs GNOME Shell 51 with `--headless --virtual-monitor
3840x2160` and applies scale 1.25 through `org.gnome.Mutter.DisplayConfig` in
temporary mode.

- The session gets an image of its own, `lab/Containerfile.gnome` on Ubuntu
  26.10, which ships GNOME Shell 51. The other sessions stay on the Ubuntu
  24.04 image that CI shares, and `lab/install-deps.sh gnome` installs the
  GNOME packages in place of theirs.
- The runner starts a private session bus and an empty private system bus
  from configurations with no service directories, so nothing on the host
  can be activated.
- An automation module inside GNOME Shell creates the virtual pointer before
  any client starts and exports a small `org.opendyv.LabShell` service that
  describes the stage, monitors, pointer and focused window. The runner
  reads geometry from that service and from `DisplayConfig`, and looks at
  screen pixels only to check the capture.
- The runner owns `org.gnome.SettingsDaemon.MediaKeys` on the private bus,
  one of the names GNOME Shell trusts for `Shell.Screenshot`, so that GNOME
  Shell never has to run in unsafe mode.
- The container renders on the CPU. A native run uses the host GPU's render
  node, because forcing software rendering beside the NVIDIA driver crashes
  Mutter.

## Consequences

The lab checks GNOME's logical, physical and Xwayland geometry at 125%, the
missing `wlr-layer-shell` and the overlay's refusal, and one compositor
capture, without touching the host display, input or capture. A later change
can add annotation and capture scenarios on this session.

The GNOME image is built separately from the CI image and does not run in CI
yet, so a change that breaks it shows only when someone runs
`lab/container gnome`. The automation option is undocumented and could change
in a later GNOME release. A native run shares `/tmp` with the host for
Xwayland's locks and sockets, which GNOME Shell removes when it exits
cleanly and the runner removes after a failed or interrupted run.
