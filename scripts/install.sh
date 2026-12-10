#!/usr/bin/env sh
set -eu

REPO="${MARKSHEET_REPO:-mattsoldo/marksheet}"
INSTALL_DIR="${MARKSHEET_INSTALL_DIR:-$HOME/.local/bin}"
VERSION="${MARKSHEET_VERSION:-latest}"

uname_s=$(uname -s)
uname_m=$(uname -m)

case "$uname_s" in
  Linux)  os="unknown-linux-gnu" ;;
  Darwin) os="apple-darwin" ;;
  *)
    echo "Unsupported OS: $uname_s" >&2
    exit 1
    ;;
esac

case "$uname_m" in
  x86_64|amd64) arch="x86_64" ;;
  arm64|aarch64) arch="aarch64" ;;
  *)
    echo "Unsupported architecture: $uname_m" >&2
    exit 1
    ;;
esac

target="${arch}-${os}"

if [ "$VERSION" = "latest" ]; then
  tag=$(curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest" \
    | sed -n 's/.*"tag_name":[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)
  if [ -z "$tag" ]; then
    echo "Could not resolve latest release tag for ${REPO}" >&2
    exit 1
  fi
else
  tag="$VERSION"
fi

archive="marksheet-${tag}-${target}.tar.gz"
base_url="https://github.com/${REPO}/releases/download/${tag}"

tmpdir=$(mktemp -d)
trap 'rm -rf "$tmpdir"' EXIT

echo "Downloading ${archive}..."
curl -fsSL "${base_url}/${archive}" -o "${tmpdir}/${archive}"
curl -fsSL "${base_url}/SHA256SUMS" -o "${tmpdir}/SHA256SUMS"

expected=$(grep " ${archive}$" "${tmpdir}/SHA256SUMS" | awk '{print $1}')
if [ -z "$expected" ]; then
  echo "Checksum entry for ${archive} not found in SHA256SUMS" >&2
  exit 1
fi

if command -v sha256sum >/dev/null 2>&1; then
  actual=$(sha256sum "${tmpdir}/${archive}" | awk '{print $1}')
elif command -v shasum >/dev/null 2>&1; then
  actual=$(shasum -a 256 "${tmpdir}/${archive}" | awk '{print $1}')
else
  echo "Neither sha256sum nor shasum found; refusing unverified install" >&2
  exit 1
fi

if [ "$actual" != "$expected" ]; then
  echo "SHA-256 mismatch for ${archive}: expected ${expected}, got ${actual}" >&2
  exit 1
fi

tar -xzf "${tmpdir}/${archive}" -C "$tmpdir"
mkdir -p "$INSTALL_DIR"
install -m 755 "${tmpdir}/marksheet-${tag}-${target}/marksheet" "${INSTALL_DIR}/marksheet"

echo "Installed marksheet ${tag} to ${INSTALL_DIR}/marksheet"
case ":$PATH:" in
  *":${INSTALL_DIR}:"*) ;;
  *) echo "Add ${INSTALL_DIR} to your PATH to run \`marksheet\` directly." ;;
esac
