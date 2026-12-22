#!/usr/bin/env bash
# Build Freefall-x86_64.AppImage: the Linux client plus the brain on a
# standalone CPython, in one file. Builds only; never uploads or publishes.
#
#   clients/linux/packaging/build-appimage.sh [--no-pipewire] [--headless|--no-gui]
#                                             [--with-local-stt|--no-local-stt] [--appdir-only]
#
#   --no-pipewire     no Wayland capture (no libpipewire-0.3-dev, no clang needed)
#   --headless        no GTK window (alias --no-gui); the CLI client only
#   --no-local-stt    leave out on-device speech-to-text (pyproject [local-stt],
#                     about 121 MB); the default bundles it, as releases do
#   --appdir-only     stop after the leak check: build-deb.sh reuses the AppDir
#
# The GTK window (cargo feature `gui`, needs libgtk-4-dev) is built when
# clients/linux/Cargo.toml declares that feature and --headless is not given,
# so this script works the same before and after the feature exists.
#
# Linux x86_64 only. Needs: cargo (pinned toolchain), libpipewire-0.3-dev and
# clang (unless --no-pipewire), libgtk-4-dev (with the gui feature), curl,
# sha256sum, tar, file. Every download is pinned and checked against its
# SHA-256 before use; the brain's Python dependencies are the exact pins in
# pyproject.toml, wheels only.
#
# Output: .scratch/appimage/Freefall-x86_64.AppImage
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../../.." && pwd)
OUT="$ROOT/.scratch/appimage"
CACHE="$OUT/cache"
APPDIR="$OUT/Freefall.AppDir"
PIPEWIRE=1 GUI=1 LOCAL_STT=1 APPDIR_ONLY=0
for arg in "$@"; do
  case "$arg" in
    --no-pipewire) PIPEWIRE=0 ;;
    --headless | --no-gui) GUI=0 ;;
    --with-local-stt) LOCAL_STT=1 ;;
    --no-local-stt) LOCAL_STT=0 ;;
    --appdir-only) APPDIR_ONLY=1 ;;
    -h | --help) sed -n '2,25p' "$0"; exit 0 ;;
    *) echo "unknown flag: $arg (see --help)" >&2; exit 2 ;;
  esac
done
# Only ask for `gui` when the crate has it (it lands on its own branch).
if [ "$GUI" = 1 ] && ! sed -n '/^\[features\]/,/^\[/p' "$ROOT/clients/linux/Cargo.toml" | grep -q '^gui *='; then
  echo "note: clients/linux/Cargo.toml has no gui feature yet; building the CLI client only"
  GUI=0
fi
FEATS=()
[ "$PIPEWIRE" = 1 ] && FEATS+=(pipewire)
[ "$GUI" = 1 ] && FEATS+=(gui)
FEATURES=()
[ "${#FEATS[@]}" -gt 0 ] && FEATURES=(--features "$(IFS=,; echo "${FEATS[*]}")")
BRAIN="$ROOT"
[ "$LOCAL_STT" = 1 ] && BRAIN="${ROOT}[local-stt]"

if [ "$(uname -s)-$(uname -m)" != "Linux-x86_64" ]; then
  echo "build-appimage.sh runs on Linux x86_64 only" >&2
  exit 2
fi

# name|url|sha256
PYTHON="cpython-3.12.16+20261124-x86_64-unknown-linux-gnu-install_only.tar.gz|https://github.com/astral-sh/python-build-standalone/releases/download/20261124/cpython-3.12.16%2B20261124-x86_64-unknown-linux-gnu-install_only.tar.gz|6774c7f49ee21c1723f7ac91961a5bf9f3ee3ae6e4d82ff58bd358958b546461"
TOOL="appimagetool-1.9.1-x86_64.AppImage|https://github.com/AppImage/appimagetool/releases/download/1.9.1/appimagetool-x86_64.AppImage|ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0"
RUNTIME="runtime-20251108-x86_64|https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-x86_64|2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d"

fetch() { # spec -> prints the verified local path
  local name url sum
  IFS='|' read -r name url sum <<<"$1"
  mkdir -p "$CACHE"
  if [ ! -f "$CACHE/$name" ]; then
    curl --fail --location --proto '=https' --silent --show-error -o "$CACHE/$name.part" "$url"
    mv "$CACHE/$name.part" "$CACHE/$name"
  fi
  if ! echo "$sum  $CACHE/$name" | sha256sum --check --status; then
    echo "checksum mismatch for $name; deleting it" >&2
    rm -f "$CACHE/$name"
    exit 1
  fi
  echo "$CACHE/$name"
}

echo "1/6 client (release; features: ${FEATS[*]:-none})"
# No build machine paths in the binary (panic locations, debug strings):
# the repo, the cargo home and the home directory are remapped. Whichever
# mapping wins for a path under both, neither real prefix stays.
CARGO_HOME_DIR=${CARGO_HOME:-$HOME/.cargo}
export RUSTFLAGS="--remap-path-prefix=$HOME=/build-home --remap-path-prefix=$CARGO_HOME_DIR=/cargo --remap-path-prefix=$ROOT=/freefall"
# Its own target dir: other RUSTFLAGS would rebuild the normal one.
export CARGO_TARGET_DIR="$OUT/target"
cargo build --locked --release --manifest-path "$ROOT/clients/Cargo.toml" -p freefall-linux "${FEATURES[@]}"

# The client links against this machine's glibc. Refuse one that needs a
# newer glibc than the oldest supported distribution (Ubuntu 24.04: 2.39);
# FREEFALL_MAX_GLIBC overrides it for a local build.
MAX_GLIBC=${FREEFALL_MAX_GLIBC:-2.39}
NEED_GLIBC=$(objdump -T "$CARGO_TARGET_DIR/release/freefall-linux" | grep -o 'GLIBC_[0-9.]*' | sed 's/GLIBC_//' | sort -uV | tail -n1)
if [ -n "$NEED_GLIBC" ] && [ "$(printf '%s\n%s\n' "$NEED_GLIBC" "$MAX_GLIBC" | sort -V | tail -n1)" != "$MAX_GLIBC" ]; then
  echo "the client needs glibc $NEED_GLIBC, newer than $MAX_GLIBC: build on Ubuntu 24.04 (or set FREEFALL_MAX_GLIBC)" >&2
  exit 1
fi
echo "client needs glibc ${NEED_GLIBC:-?} (limit $MAX_GLIBC)"

echo "2/6 AppDir"
rm -rf "$APPDIR"
mkdir -p "$APPDIR/usr/bin"
install -m 0755 "$CARGO_TARGET_DIR/release/freefall-linux" "$APPDIR/usr/bin/freefall-linux"
install -m 0755 "$ROOT/clients/linux/packaging/AppRun" "$APPDIR/AppRun"
install -m 0644 "$ROOT/clients/linux/packaging/freefall.desktop" "$APPDIR/freefall.desktop"
install -m 0644 "$ROOT/clients/linux/packaging/freefall.svg" "$APPDIR/freefall.svg"
# AppRun starts the window without arguments only when the client has one.
mkdir -p "$APPDIR/usr/share/freefall"
printf '%s\n' "${FEATS[@]}" >"$APPDIR/usr/share/freefall/features"
# build-deb.sh turns this into the libc6 dependency.
echo "${NEED_GLIBC:-2.17}" >"$APPDIR/usr/share/freefall/glibc"
if [ -n "$FEATURES" ]; then
  # AppRun checks for the host's libpipewire before it starts the client
  # and prints the install command when it is missing.
  mkdir -p "$APPDIR/usr/share/freefall"
  : >"$APPDIR/usr/share/freefall/needs-libpipewire"
fi

echo "3/6 standalone CPython"
tar -xzf "$(fetch "$PYTHON")" -C "$APPDIR"   # extracts python/

echo "4/6 brain and its pinned dependencies (wheels only$( [ "$LOCAL_STT" = 1 ] && echo ', local speech-to-text'))"
"$APPDIR/python/bin/python3" -I -m pip install --disable-pip-version-check --no-cache-dir --no-compile \
  --only-binary ':all:' --no-binary freefall "$BRAIN"
# No microphone package, no tests, no caches in the image.
find "$APPDIR/python" -name '__pycache__' -type d -prune -exec rm -rf {} +
# pip records where a local project came from (direct_url.json holds the
# checkout's file:// URL). Drop it, and its line in RECORD.
for f in "$APPDIR"/python/lib/python3*/site-packages/*.dist-info/direct_url.json; do
  [ -e "$f" ] || continue
  dist=$(dirname "$f")
  rm -f "$f"
  sed -i "\#^$(basename "$dist")/direct_url.json,#d" "$dist/RECORD"
done
# pip writes console scripts (python/bin/httpx, ...) with this folder's
# python in the shebang: make them find python3 next to themselves, as the
# standalone CPython's own pip script does, so no build path ships and they
# work wherever the tree lands (AppImage mount, /opt/freefall).
for f in "$APPDIR"/python/bin/*; do
  { [ -f "$f" ] && [ ! -L "$f" ]; } || continue
  head -n1 "$f" | grep -qxF "#!$APPDIR/python/bin/python3" || continue
  {
    echo '#!/bin/sh'
    # shellcheck disable=SC2016  # literal: the script expands it at run time
    echo "'''exec' \"\$(dirname -- \"\$(realpath -- \"\$0\")\")/python3\" \"\$0\" \"\$@\""
    echo "' '''"
    tail -n +2 "$f"
  } >"$f.new"
  chmod 0755 "$f.new"
  mv -f "$f.new" "$f"
done

echo "5/6 no build machine paths in what we ship"
# The whole AppDir: the client, the brain, its metadata and the CPython tree.
LEAKS=$({ grep -rlF --binary-files=text -e "$ROOT" "$APPDIR";
  # Third-party wheels carry SBOMs written on their own build machines (often
  # the CI runner home on GitHub). They hold no path of ours, except our repo path,
  # which the line above still checks everywhere.
  grep -rlF --binary-files=text --exclude-dir=sboms -e "$HOME" "$APPDIR"; } | sort -u || true)
if [ -n "$LEAKS" ]; then
  echo "build machine paths found in:" >&2
  echo "$LEAKS" >&2
  exit 1
fi
echo "clean: no $HOME or $ROOT anywhere in the AppDir"
if [ "$APPDIR_ONLY" = 1 ]; then
  echo "AppDir ready: $APPDIR (no AppImage, --appdir-only)"
  exit 0
fi

echo "6/6 AppImage"
TOOL_PATH=$(fetch "$TOOL")
RUNTIME_PATH=$(fetch "$RUNTIME")
chmod +x "$TOOL_PATH"
# --appimage-extract-and-run: no FUSE needed on build machines.
ARCH=x86_64 "$TOOL_PATH" --appimage-extract-and-run --runtime-file "$RUNTIME_PATH" --no-appstream \
  "$APPDIR" "$OUT/Freefall-x86_64.AppImage"
sha256sum "$OUT/Freefall-x86_64.AppImage"
echo "built $OUT/Freefall-x86_64.AppImage (not published)"
