#!/usr/bin/env bash
# Install Debian/Ubuntu system libraries required for native Linux builds of duthub
# (both headless `duthubd` and combined GPUI desktop + server `duthub`).
set -euo pipefail

apt-get update
apt-get install -y --no-install-recommends \
    build-essential \
    binutils \
    pkg-config \
    libudev-dev \
    libssl-dev \
    libxkbcommon-dev \
    libxkbcommon-x11-dev \
    libwayland-dev \
    libvulkan-dev \
    libxcb1-dev \
    libxcb-render0-dev \
    libxcb-shape0-dev \
    libxcb-xfixes0-dev \
    libfontconfig1-dev \
    musl-tools
