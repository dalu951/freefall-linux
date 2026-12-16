#!/usr/bin/env bash
# Install the Freefall AppImage for this user, from a dalu951/freefall-linux
# GitHub release. No sudo; nothing outside the prefix (default ~/.local).
#
#   install-linux.sh [--tag vX.Y.Z] [--prefix DIR] [--from URL|DIR] [--dry-run]
#
#   --tag      the release to install (default: the latest published one)
#   --prefix   where to install (default: ~/.local)
#   --from     take the files from this base URL or folder instead of the
#              release (a mirror, or a local copy for testing)
#   --dry-run  download and verify, then print what would be installed
#
# Download this script, read it, then run it (never pipe it into a shell):
#   curl -fsSL -o install-linux.sh https://raw.githubusercontent.com/dalu951/freefall-linux/main/clients/linux/packaging/install-linux.sh
#   bash install-linux.sh
#
# Installs:
#   PREFIX/bin/freefall                                     the AppImage
#   PREFIX/share/applications/ai.freefall.Linux.desktop              the launcher entry
#   PREFIX/share/icons/hicolor/scalable/apps/freefall.svg   its icon
# The AppImage is installed only if its SHA-256 matches the release's SHA256SUMS.
set -euo pipefail

REPO="dalu951/freefall-linux"
FILE="Freefall-linux-x86_64.AppImage"
TAG=""
PREFIX="${HOME:?}/.local"
FROM=""
DRY=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --tag) TAG="${2:?--tag needs a value}"; shift 2 ;;
    --prefix) PREFIX="${2:?--prefix needs a value}"; shift 2 ;;
    --from) FROM="${2:?--from needs a value}"; shift 2 ;;
    --dry-run) DRY=1; shift ;;
    -h | --help) sed -n '2,22p' "$0"; exit 0 ;;
    *) echo "unknown flag: $1 (see --help)" >&2; exit 2 ;;
  esac
done
if [ -n "$TAG" ] && ! [[ "$TAG" =~ ^v[0-9][A-Za-z0-9.+_-]*$ ]]; then
  echo "not a release tag: $TAG" >&2
  exit 2
fi
if [ "$(id -u)" = 0 ]; then
  echo "run this as your own user, not root: it installs into your home only" >&2
  exit 2
fi
if [ "$(uname -s)-$(uname -m)" != "Linux-x86_64" ]; then
  echo "the Freefall AppImage is for Linux x86_64 only" >&2
  exit 2
fi
for tool in curl sha256sum install; do
  command -v "$tool" >/dev/null || { echo "install-linux.sh needs $tool" >&2; exit 2; }
done

if [ -n "$FROM" ]; then
  BASE="${FROM%/}"
elif [ -n "$TAG" ]; then
  BASE="https://github.com/$REPO/releases/download/$TAG"
else
  BASE="https://github.com/$REPO/releases/latest/download"
fi

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

get() { # name -> $TMP/name
  case "$BASE" in
    https://* | file://*)
      curl -fsSL --proto '=https,file' --retry 3 -o "$TMP/$1" "$BASE/$1" ;;
    /*)
      cp -- "$BASE/$1" "$TMP/$1" ;;
    *)
      echo "--from must be an https:// or file:// URL or an absolute folder: $BASE" >&2
      exit 2 ;;
  esac
}

echo "downloading $FILE and SHA256SUMS from $BASE"
get SHA256SUMS
get "$FILE"

WANT=$(awk -v f="$FILE" '{ n = $2; sub(/^\*/, "", n) } n == f { print $1; exit }' "$TMP/SHA256SUMS")
if ! [[ "$WANT" =~ ^[0-9a-f]{64}$ ]]; then
  echo "SHA256SUMS does not list $FILE: not installing" >&2
  exit 1
fi
HAVE=$(sha256sum "$TMP/$FILE" | cut -d' ' -f1)
if [ "$WANT" != "$HAVE" ]; then
  echo "SHA-256 mismatch for $FILE (expected $WANT, got $HAVE): not installing" >&2
  exit 1
fi
echo "verified: $FILE sha256 $HAVE"

BIN="$PREFIX/bin/freefall"
APPS="$PREFIX/share/applications"
ICONS="$PREFIX/share/icons/hicolor/scalable/apps"
if [ "$DRY" = 1 ]; then
  echo "dry run: would install"
  echo "  $BIN"
  echo "  $APPS/ai.freefall.Linux.desktop"
  echo "  $ICONS/freefall.svg"
  exit 0
fi

mkdir -p "$PREFIX/bin" "$APPS" "$ICONS"
chmod 0755 "$TMP/$FILE"
# The icon comes out of the verified AppImage, not a second download.
if (cd "$TMP" && "./$FILE" --appimage-extract freefall.svg >/dev/null 2>&1) && [ -f "$TMP/squashfs-root/freefall.svg" ]; then
  install -m 0644 "$TMP/squashfs-root/freefall.svg" "$ICONS/freefall.svg"
else
  echo "note: could not read the icon from the AppImage; the launcher has no icon" >&2
fi
install -m 0755 "$TMP/$FILE" "$BIN.new"
mv -f "$BIN.new" "$BIN"
# Exec by full path: ~/.local/bin is not on PATH in every desktop session.
cat >"$APPS/ai.freefall.Linux.desktop.new" <<EOF
[Desktop Entry]
Type=Application
Name=Freefall
Comment=Open-source computer-use agent: full screen by default, Private mode for one app
Exec="$BIN"
Icon=freefall
Terminal=false
StartupWMClass=freefall-linux
Categories=Utility;Accessibility;
EOF
mv -f "$APPS/ai.freefall.Linux.desktop.new" "$APPS/ai.freefall.Linux.desktop"
if command -v update-desktop-database >/dev/null; then update-desktop-database "$APPS" 2>/dev/null || true; fi

echo "installed $BIN"
case ":$PATH:" in
  *":$PREFIX/bin:"*) ;;
  *) echo "note: $PREFIX/bin is not on your PATH; start Freefall from the app menu or by full path" ;;
esac
echo "start it from the app menu, or run: freefall (freefall client --help for the CLI)"
