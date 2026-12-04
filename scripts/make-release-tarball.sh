#!/usr/bin/env bash
# Builds the generic Linux tarball used by the in-app updater and by install.sh on
# non-Arch systems. Defaults to the binary at target/release/aturmail.
#   scripts/make-release-tarball.sh <version> <out-dir> [binary]
set -Eeuo pipefail
VERSION=${1:?version}; OUT=${2:?out dir}
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BINARY=${3:-"$ROOT/target/release/aturmail"}
NAME="aturmail-$VERSION-x86_64-linux"
STAGE=$(mktemp -d)
trap 'rm -rf "$STAGE"' EXIT
mkdir -p "$STAGE/$NAME/packaging" "$STAGE/$NAME/icons" "$OUT"
install -m755 "$BINARY" "$STAGE/$NAME/aturmail"
cp "$ROOT/packaging/com.atur.aturmail.desktop" "$ROOT/packaging/com.atur.aturmail.metainfo.xml" "$STAGE/$NAME/packaging/"
cp "$ROOT/branding/aturmail/aturmail-app-icon.svg" "$ROOT"/branding/aturmail/aturmail-icon-*.png "$STAGE/$NAME/icons/"
cp "$ROOT/install.sh" "$ROOT/README.md" "$ROOT/LICENSE" "$STAGE/$NAME/"
tar -C "$STAGE" -czf "$OUT/$NAME.tar.gz" "$NAME"
echo "$OUT/$NAME.tar.gz"
