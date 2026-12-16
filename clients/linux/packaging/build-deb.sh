#!/usr/bin/env bash
# Build Freefall-linux-amd64.deb: the same client and bundled brain as the
# AppImage (build-appimage.sh --appdir-only), installed under /opt/freefall.
# Builds only; never installs, uploads or publishes. No sudo: dpkg-deb
# --root-owner-group makes every file root-owned inside the package.
#
#   clients/linux/packaging/build-deb.sh [--no-pipewire] [--headless|--no-gui]
#                                        [--with-local-stt|--no-local-stt] [--version X]
#
# The flags go to build-appimage.sh (see there). --version defaults to the
# version in pyproject.toml; release.yml passes the tag without its "v".
#
# Layout:
#   /opt/freefall/{AppRun,usr/bin/freefall-linux,python/}   the AppDir
#   /usr/bin/freefall          -> /opt/freefall/AppRun (window, brain, client, doctor)
#   /usr/bin/freefall-linux    -> /opt/freefall/usr/bin/freefall-linux
#   /usr/share/applications/ai.freefall.Linux.desktop, /usr/share/icons/hicolor/scalable/apps/freefall.svg
#
# Linux x86_64 only. Needs what build-appimage.sh needs, plus dpkg-deb.
# Output: .scratch/deb/Freefall-linux-amd64.deb
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../../.." && pwd)
PKG="$ROOT/clients/linux/packaging"
OUT="$ROOT/.scratch/deb"
STAGE="$OUT/root"
APPDIR="$ROOT/.scratch/appimage/Freefall.AppDir"
DEB="$OUT/Freefall-linux-amd64.deb"
VERSION=""
PASS=()
while [ "$#" -gt 0 ]; do
  case "$1" in
    --version) VERSION="${2:-}"; shift 2 ;;
    --no-pipewire | --headless | --no-gui | --with-local-stt | --no-local-stt) PASS+=("$1"); shift ;;
    -h | --help) sed -n '2,22p' "$0"; exit 0 ;;
    *) echo "unknown flag: $1 (see --help)" >&2; exit 2 ;;
  esac
done
if [ -z "$VERSION" ]; then
  VERSION=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$ROOT/pyproject.toml" | head -n1)
fi
if ! [[ "$VERSION" =~ ^[0-9][A-Za-z0-9.+~-]*$ ]]; then
  echo "not a Debian version: '$VERSION'" >&2
  exit 2
fi
command -v dpkg-deb >/dev/null || { echo "build-deb.sh needs dpkg-deb" >&2; exit 2; }

echo "1/4 client and brain (build-appimage.sh --appdir-only ${PASS[*]})"
"$PKG/build-appimage.sh" --appdir-only "${PASS[@]}"

echo "2/4 package tree"
rm -rf "$STAGE"
mkdir -p "$STAGE/opt" "$STAGE/usr/bin" "$STAGE/usr/share/applications" \
  "$STAGE/usr/share/icons/hicolor/scalable/apps" "$STAGE/DEBIAN"
cp -a "$APPDIR" "$STAGE/opt/freefall"
# Plain 0755/0644 whatever the build machine's umask (dpkg-deb keeps modes).
chmod -R u+rwX,go+rX,go-w "$STAGE"
ln -s /opt/freefall/AppRun "$STAGE/usr/bin/freefall"
ln -s /opt/freefall/usr/bin/freefall-linux "$STAGE/usr/bin/freefall-linux"
install -m 0644 "$PKG/freefall.desktop" "$STAGE/usr/share/applications/ai.freefall.Linux.desktop"
install -m 0644 "$PKG/freefall.svg" "$STAGE/usr/share/icons/hicolor/scalable/apps/freefall.svg"

FEATURES_FILE="$STAGE/opt/freefall/usr/share/freefall/features"
# The standalone CPython needs only glibc; the rest follows the client's features.
# The client needs the glibc it was built against (build-appimage.sh records it).
GLIBC_MIN=$(cat "$STAGE/opt/freefall/usr/share/freefall/glibc" 2>/dev/null || echo 2.17)
DEPENDS="libc6 (>= $GLIBC_MIN), at-spi2-core"
grep -qx pipewire "$FEATURES_FILE" && DEPENDS="$DEPENDS, libpipewire-0.3-0t64 | libpipewire-0.3-0"
grep -qx gui "$FEATURES_FILE" && DEPENDS="$DEPENDS, libgtk-4-1"
SIZE_KB=$(du -sk --exclude=DEBIAN "$STAGE" | cut -f1)
cat >"$STAGE/DEBIAN/control" <<EOF
Package: freefall-linux
Version: $VERSION
Architecture: amd64
Maintainer: Freefall contributors <noreply@users.noreply.github.com>
Installed-Size: $SIZE_KB
Depends: $DEPENDS
Section: utils
Priority: optional
Homepage: https://github.com/dalu951/freefall-linux
Description: Freefall Linux Edition: voice-and-screen computer-use agent
 Open-source, model-agnostic computer-use agent for Linux (Wayland and X11).
 Dry-run is the default mode. Bundles its own Python brain under
 /opt/freefall; nothing is downloaded at install time.
EOF

echo "3/4 no build machine paths, LAN addresses or pip origins in the package"
FAIL=0
# Build machine paths anywhere in the package, the bundled CPython included.
LEAKS=$({ grep -rlF --binary-files=text -e "$ROOT" "$STAGE";
  # Third-party wheels carry SBOMs written on their own build machines (often
  # the CI runner home on GitHub). They hold no path of ours, except our repo path,
  # which the line above still checks everywhere.
  grep -rlF --binary-files=text --exclude-dir=sboms -e "$HOME" "$STAGE"; } | sort -u || true)
if [ -n "$LEAKS" ]; then
  echo "build machine paths found in:" >&2
  echo "$LEAKS" >&2
  FAIL=1
fi
# pip's record of where a local project came from (build-appimage.sh drops it).
ORIGINS=$(find "$STAGE" -name direct_url.json)
if [ -n "$ORIGINS" ]; then
  echo "direct_url.json found:" >&2
  echo "$ORIGINS" >&2
  FAIL=1
fi
# Private addresses in what we wrote (the standard library names them on purpose).
SITE=$(echo "$STAGE"/opt/freefall/python/lib/python3*/site-packages)
OURS=("$STAGE/DEBIAN" "$STAGE/usr" "$STAGE/opt/freefall/usr" "$STAGE/opt/freefall/AppRun" "$SITE/freefall" "$SITE"/freefall-*.dist-info)
LAN=$(grep -rlE --binary-files=text '(^|[^0-9.])(192\.168|10\.[0-9]{1,3})\.[0-9]{1,3}\.[0-9]{1,3}([^0-9]|$)' "${OURS[@]}" || true)
if [ -n "$LAN" ]; then
  echo "private network addresses found in:" >&2
  echo "$LAN" >&2
  FAIL=1
fi
[ "$FAIL" = 0 ] || exit 1
echo "clean: no $HOME or $ROOT, no direct_url.json, no private addresses"

echo "4/4 .deb"
rm -f "$DEB"
dpkg-deb --root-owner-group -Zxz --build "$STAGE" "$DEB"
dpkg-deb --info "$DEB" | sed -n '/Package:/,/Depends:/p'
sha256sum "$DEB"
echo "built $DEB (not published)"
