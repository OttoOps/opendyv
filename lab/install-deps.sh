#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)

bash "$root/.cargo-lane/golden-setup.sh"

sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -q --no-install-recommends \
  python3 \
  xvfb \
  openbox \
  xcompmgr \
  x11-apps \
  x11-utils \
  wmctrl \
  xdotool \
  sway \
  grim \
  dbus-daemon \
  dbus-bin \
  pipewire \
  pipewire-bin \
  wireplumber \
  xdg-desktop-portal \
  xdg-desktop-portal-wlr \
  libx11-xcb1 \
  libxcursor1 \
  libxi6 \
  libxrandr2 \
  libxkbcommon-x11-0 \
  libwayland-client0 \
  libwayland-cursor0
