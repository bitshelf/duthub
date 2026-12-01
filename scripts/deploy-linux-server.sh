#!/usr/bin/env bash
# Idempotently deploy a cross-compiled Linux `duthubd` binary to a remote host
# under `~/.local/bin/duthubd` (safe for volatile overlayfs roots).
#
# Usage:
#   bash scripts/deploy-linux-server.sh <local-duthubd-bin> <user@host> [ssh-port]
set -euo pipefail

if [[ $# -lt 2 ]]; then
    echo "Usage: $0 <local-duthubd-bin> <user@host> [ssh-port]" >&2
    exit 2
fi

LOCAL_BIN="$1"
REMOTE="$2"
PORT="${3:-22}"

if [[ ! -f "${LOCAL_BIN}" ]]; then
    echo "[deploy-linux-server] binary not found: ${LOCAL_BIN}" >&2
    exit 1
fi

echo "[deploy-linux-server] preparing ~/.local/bin on ${REMOTE}:${PORT}..."
ssh -p "${PORT}" "${REMOTE}" 'mkdir -p "$HOME/.local/bin" && chmod 755 "$HOME/.local/bin"'

echo "[deploy-linux-server] uploading ${LOCAL_BIN} -> ${REMOTE}:~/.local/bin/duthubd.new..."
scp -P "${PORT}" "${LOCAL_BIN}" "${REMOTE}:~/.local/bin/duthubd.new"

echo "[deploy-linux-server] atomically installing and restarting any existing duthubd..."
ssh -p "${PORT}" "${REMOTE}" '
    set -euo pipefail
    chmod 755 "$HOME/.local/bin/duthubd.new"
    if [[ -x "$HOME/.local/bin/duthubd" ]]; then
        "$HOME/.local/bin/duthubd" --stop >/dev/null 2>&1 || true
    fi
    mv -f "$HOME/.local/bin/duthubd.new" "$HOME/.local/bin/duthubd"
    "$HOME/.local/bin/duthubd" --help | head -n 1
'

echo "[deploy-linux-server] deployed cleanly to ${REMOTE}"
