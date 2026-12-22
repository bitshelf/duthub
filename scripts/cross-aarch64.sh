#!/usr/bin/env bash
# Cross-compile a fully static `duthubd` binary for `aarch64-unknown-linux-musl`
# with zero glibc or dynamic library dependencies.
#
# Usage (on x86_64 Linux build host, e.g. loh@192.168.1.171):
#   CARGO_TARGET_DIR=/var/tmp/duthub-target bash scripts/cross-aarch64.sh
set -euo pipefail

export PATH="$HOME/.cargo/bin:$HOME/.local/toolchains/aarch64-linux-musl-cross/bin:$PATH"
TARGET="aarch64-unknown-linux-musl"
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER="${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER:-aarch64-linux-musl-gcc}"
export CC_aarch64_unknown_linux_musl="${CC_aarch64_unknown_linux_musl:-aarch64-linux-musl-gcc}"
export AR_aarch64_unknown_linux_musl="${AR_aarch64_unknown_linux_musl:-aarch64-linux-musl-ar}"
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_RUSTFLAGS:--C target-feature=+crt-static}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target}"
export OPENSSL_STATIC=1

if ! command -v "${CC_aarch64_unknown_linux_musl}" >/dev/null 2>&1; then
    echo "[cross-aarch64] error: ${CC_aarch64_unknown_linux_musl} not found in PATH" >&2
    echo "[cross-aarch64] hint: install aarch64-linux-musl-cross under \$HOME/.local/toolchains/" >&2
    exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
if [[ -z "${ZIG:-}" ]]; then
    LOCAL_ZIG="${REPO_ROOT}/.tools/zig/current/zig"
    if [[ -x "${LOCAL_ZIG}" ]]; then
        export ZIG="${LOCAL_ZIG}"
    elif ! command -v zig >/dev/null 2>&1; then
        echo "[cross-aarch64] hint: Zig not found; run 'cargo xtask setup-zig' if ghostty-vt-sys fails to locate Zig" >&2
    fi
fi

echo "[cross-aarch64] building static duthubd for ${TARGET} (CARGO_TARGET_DIR=${CARGO_TARGET_DIR})..."
cargo --config .cargo/bundle-config.toml build --release --target "${TARGET}" -p duthubd

BIN="${CARGO_TARGET_DIR}/${TARGET}/release/duthubd"
if [[ ! -f "${BIN}" ]]; then
    echo "[cross-aarch64] error: expected binary not found at ${BIN}" >&2
    exit 1
fi

echo "[cross-aarch64] binary size: $(du -h "${BIN}" | awk '{print $1}')"

# Verify zero dynamic interpreter (PT_INTERP) and zero shared library dependencies (DT_NEEDED).
if command -v readelf >/dev/null 2>&1; then
    if readelf -l "${BIN}" 2>/dev/null | grep -q 'INTERP'; then
        echo "[cross-aarch64] error: binary is dynamically linked (PT_INTERP present)" >&2
        exit 1
    fi
    NEEDED=$(readelf -d "${BIN}" 2>/dev/null | grep '(NEEDED)' || true)
    if [[ -n "${NEEDED}" ]]; then
        echo "[cross-aarch64] error: binary has shared library dependencies:" >&2
        echo "${NEEDED}" >&2
        exit 1
    fi
    echo "[cross-aarch64] verified: statically linked ELF (zero glibc / shared library dependencies)"
fi

echo "[cross-aarch64] done: ${BIN}"
