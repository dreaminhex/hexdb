#!/usr/bin/env bash
# Package one target's built binaries as a release archive (the release workflow):
#   packaging/package-archive.sh <target> <tar.gz|zip>
# Expects target/<target>/release/ built and the admin UI in ./ui. Leaves the folder
# hexdb-<tag>-<target>/ and the archive hexdb-<tag>-<target>.<archive> in the current folder.
set -euo pipefail
TARGET="$1"
ARCHIVE="$2"
name="hexdb-${GITHUB_REF_NAME}-${TARGET}"
mkdir -p "$name"
exe=""; [[ "$TARGET" == *windows* ]] && exe=".exe"
cp "target/$TARGET/release/hexdb_api$exe" "target/$TARGET/release/hexdb$exe" "$name/"
cp -r ui "$name/ui"
cp packaging/hexdb.toml "$name/hexdb.toml"
cp README.md MANUAL.md LICENSE THIRD-PARTY-NOTICES.md "$name/"
# The ODBC driver library (and, on Windows, its installer script).
mkdir -p "$name/odbc"
case "$TARGET" in
  *windows*) cp "target/$TARGET/release/hexdb_odbc.dll" drivers/odbc/install-windows.ps1 "$name/odbc/" ;;
  *apple*) cp "target/$TARGET/release/libhexdb_odbc.dylib" "$name/odbc/" ;;
  *) cp "target/$TARGET/release/libhexdb_odbc.so" "$name/odbc/" ;;
esac
if [ "$ARCHIVE" = zip ]; then 7z a "$name.zip" "$name" >/dev/null; else tar czf "$name.tar.gz" "$name"; fi
