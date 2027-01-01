#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BINARY_PATH="${1:-${ROOT_DIR}/target/x86_64-unknown-linux-musl/release/telegram-nas}"
OUTPUT_DIR="${2:-${ROOT_DIR}/dist}"
PLATFORM="${FNOS_PLATFORM:-x86}"
FNPACK_BIN="${FNPACK_BIN:-fnpack}"

VERSION="${FNOS_VERSION:-}"
if [ -z "${VERSION}" ]; then
    VERSION="$(sed -n 's/^version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "${ROOT_DIR}/Cargo.toml" | head -n 1)"
fi
if [ -z "${VERSION}" ]; then
    echo "ERROR: Unable to determine version from Cargo.toml" >&2
    exit 1
fi

if [ ! -f "${BINARY_PATH}" ]; then
    echo "ERROR: Compiled binary not found at: ${BINARY_PATH}" >&2
    echo "Hint: CC_x86_64_unknown_linux_musl=musl-gcc cargo build --release --target x86_64-unknown-linux-musl --bin telegram-nas" >&2
    exit 1
fi

if ! command -v "${FNPACK_BIN}" >/dev/null 2>&1 && [ ! -x "${FNPACK_BIN}" ]; then
    echo "ERROR: fnpack CLI not found (${FNPACK_BIN}). Set FNPACK_BIN or install fnpack." >&2
    exit 1
fi

STAGE_DIR="$(mktemp -d "${TMPDIR:-/tmp}/telegram-nas-fpk.XXXXXX")"
trap 'rm -rf "${STAGE_DIR}"' EXIT

PKG_DIR="${STAGE_DIR}/telegram_nas"
cp -a "${ROOT_DIR}/packaging/fnos" "${PKG_DIR}"

mkdir -p "${PKG_DIR}/app/bin"
cp -f "${BINARY_PATH}" "${PKG_DIR}/app/bin/telegram-nas"
chmod 0755 "${PKG_DIR}/app/bin/telegram-nas"
chmod 0755 "${PKG_DIR}/cmd/"*

# Stamp version and platform into manifest.
sed -i \
    -e "s/__VERSION__/${VERSION}/g" \
    -e "s/^platform=.*/platform=${PLATFORM}/" \
    "${PKG_DIR}/manifest"

mkdir -p "${OUTPUT_DIR}"

BUILD_ARGS=(-d "${PKG_DIR}")
if [ -n "${FNPACK_KEY:-}" ] && [ -n "${FNPACK_CERT:-}" ]; then
    BUILD_ARGS+=(--key "${FNPACK_KEY}" --cert "${FNPACK_CERT}")
else
    BUILD_ARGS+=(--nosign)
fi

(
    cd "${STAGE_DIR}"
    "${FNPACK_BIN}" build "${BUILD_ARGS[@]}"
)

BUILT_FPK="$(find "${STAGE_DIR}" -maxdepth 2 -name '*.fpk' | head -n 1)"
if [ -z "${BUILT_FPK}" ] || [ ! -f "${BUILT_FPK}" ]; then
    echo "ERROR: fnpack build did not produce an .fpk file" >&2
    exit 1
fi

ARCH_LABEL="x86_64"
if [ "${PLATFORM}" = "arm" ]; then
    ARCH_LABEL="arm64"
elif [ "${PLATFORM}" = "all" ]; then
    ARCH_LABEL="all"
fi

TARGET_FPK="${OUTPUT_DIR}/telegram-nas-fnos-${ARCH_LABEL}-v${VERSION}.fpk"
cp -f "${BUILT_FPK}" "${TARGET_FPK}"
ls -lh "${TARGET_FPK}"
echo "Built fnOS FPK successfully: ${TARGET_FPK}"
