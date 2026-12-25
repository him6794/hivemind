#!/usr/bin/env bash
# Builds the embedded overlay client for Linux and macOS from the same pinned libtailscale as Windows.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="${SCRIPT_DIR}/.."
VERSION="${LIBTAILSCALE_VERSION:-5e89501def80a6579ca5d0f9a02f336be62b8f2e}"
ARCH="${LIBTAILSCALE_ARCH:-$(uname -m)}"
[[ "${ARCH}" == arm64 ]] && ARCH=aarch64

if [[ "$(uname -s)" == Darwin ]]; then
  PLATFORM="macos"; GOOS_NAME="darwin"; NM_PREFIX="_"
else
  PLATFORM="linux"; GOOS_NAME="linux"; NM_PREFIX=""
fi
case "${PLATFORM}-${ARCH}" in
  macos-x86_64) GOARCH_NAME="amd64"; CC_DEFAULT="clang"; export CGO_CFLAGS="-arch x86_64" CGO_LDFLAGS="-arch x86_64" ;;
  macos-aarch64) GOARCH_NAME="arm64"; CC_DEFAULT="clang"; export CGO_CFLAGS="-arch arm64" CGO_LDFLAGS="-arch arm64" ;;
  linux-x86_64) GOARCH_NAME="amd64"; CC_DEFAULT="gcc"; [[ "$(uname -m)" == x86_64 ]] || CC_DEFAULT="x86_64-linux-gnu-gcc" ;;
  linux-aarch64) GOARCH_NAME="arm64"; CC_DEFAULT="gcc"; [[ "$(uname -m)" == aarch64 ]] || CC_DEFAULT="aarch64-linux-gnu-gcc" ;;
  *) echo "LIBTAILSCALE_ARCH must be x86_64 or aarch64" >&2; exit 1 ;;
esac
CC_NAME="${CC:-${CC_DEFAULT}}"
OUT_DIR="${ROOT_DIR}/vendor/libtailscale/${PLATFORM}-${ARCH}"
SRC_DIR="${ROOT_DIR}/.cache/libtailscale-${VERSION//\//_}-linux"

command -v go >/dev/null || { echo "Go is required to build libtailscale" >&2; exit 1; }
command -v "${CC_NAME}" >/dev/null || { echo "C compiler '${CC_NAME}' is required" >&2; exit 1; }
if [[ ! -d "${SRC_DIR}/.git" ]]; then
  mkdir -p "${ROOT_DIR}/.cache"
  git clone --filter=blob:none --no-checkout --no-tags https://github.com/tailscale/libtailscale.git "${SRC_DIR}"
fi
if ! git -C "${SRC_DIR}" cat-file -e "${VERSION}^{commit}" 2>/dev/null; then
  git -C "${SRC_DIR}" fetch --depth 1 origin "${VERSION}"
fi
git -C "${SRC_DIR}" -c advice.detachedHead=false checkout -f --detach "${VERSION}"
cp "${SCRIPT_DIR}/libtailscale_forward_unix.go" "${SRC_DIR}/hivemind_forward_unix.go"
cp "${SCRIPT_DIR}/libtailscale_windows_forward.c" "${SRC_DIR}/hivemind_forward.c"

mkdir -p "${OUT_DIR}"
(
  cd "${SRC_DIR}"
  GOOS="${GOOS_NAME}" GOARCH="${GOARCH_NAME}" CGO_ENABLED=1 CC="${CC_NAME}" \
    go build -buildmode=c-archive -trimpath -o "${OUT_DIR}/libtailscale.a" .
  cp tailscale.h "${OUT_DIR}/tailscale.h"
)
for symbol in tailscale_new tailscale_up tailscale_close tailscale_loopback tailscale_getips tailscale_listen_forward tailscale_errmsg; do
  nm "${OUT_DIR}/libtailscale.a" 2>/dev/null | grep -E " T ${NM_PREFIX}${symbol}$" >/dev/null || { echo "missing symbol ${symbol}" >&2; exit 1; }
done
echo "Built ${OUT_DIR}/libtailscale.a from libtailscale ${VERSION}"
