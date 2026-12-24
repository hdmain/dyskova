#!/usr/bin/env bash
# Packs a finished dyskova.exe into a Windows installer. Runs on Linux or WSL and
# needs wixl and msitools (Debian and Ubuntu: apt install wixl msitools). Build the program on Windows:
#   cargo build --release --locked -p dyskova-client
# then:
#   scripts/package-msi.sh target/release/dyskova.exe
set -euo pipefail
cd "$(dirname "$0")/.."
EXE="$(realpath "${1:?path of dyskova.exe is missing}")"
OUT="${DYSKOVA_DIST:-dist}"
VERSION="${VERSION:-$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)}"
mkdir -p "$OUT"
MSI="$OUT/dyskova-client_${VERSION}_x64.msi"
wixl --arch x64 -D "Version=$VERSION" -D "Exe=$EXE" -o "$MSI" packaging/client.wxs
# wixl forgets the mark that takes the folder out of PATH again on removal.
msibuild "$MSI" -q "UPDATE \`Environment\` SET \`Name\` = '=-*PATH'"
msiinfo export "$MSI" Environment | grep -qF '=-*PATH' || { echo "PATH entry is wrong" >&2; exit 1; }
echo "$MSI"
