#!/usr/bin/env bash
# Install Debian/Ubuntu system libraries required for native Linux builds of duthub.
set -euo pipefail

apt-get update
apt-get install -y --no-install-recommends \
    build-essential \
    pkg-config \
    libudev-dev \
    libssl-dev \
    libxkbcommon-dev \
    libxkbcommon-x11-dev \
    libwayland-dev \
    libvulkan-dev \
    libxcb1-dev \
    libfontconfig1-dev \
    musl-tools
