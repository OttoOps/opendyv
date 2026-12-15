#!/usr/bin/env bash
set -euo pipefail
sudo apt-get update -q
sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -q \
  pkg-config \
  libdbus-1-dev \
  libxcb1-dev \
  libxcb-shm0-dev \
  libxcb-randr0-dev \
  libxrandr-dev \
  libpipewire-0.3-dev \
  libclang-dev \
  libasound2-dev \
  libxdo-dev \
  libgl1-mesa-dev \
  libegl1-mesa-dev \
  libxkbcommon-dev \
  libwayland-dev
