#!/usr/bin/env bash
# Packs the finished dyskova.exe and dyskova-tray.exe from the same folder into a Windows installer. Runs on Linux or WSL and
# needs wixl and msitools (Debian 13: apt install wixl msitools; the wixl of Ubuntu 24.04 is too old). Build the program on Windows:
#   cargo build --release --locked -p dyskova-client -p dyskova-tray
# then:
#   scripts/package-msi.sh target/release/dyskova.exe
set -euo pipefail
cd "$(dirname "$0")/.."
EXE="$(realpath "${1:?path of dyskova.exe is missing}")"
TRAY="$(dirname "$EXE")/dyskova-tray.exe"
[ -f "$TRAY" ] || { echo "$TRAY is missing" >&2; exit 1; }
OUT="${DYSKOVA_DIST:-dist}"
VERSION="${VERSION:-$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)}"
mkdir -p "$OUT"
MSI="$OUT/dyskova-client_${VERSION}_x64.msi"
wixl --arch x64 -D "Version=$VERSION" -D "Exe=$EXE" -D "Tray=$TRAY" -o "$MSI" packaging/client.wxs
# wixl forgets the mark that takes the folder out of PATH again on removal.
msibuild "$MSI" -q "UPDATE \`Environment\` SET \`Name\` = '=-*PATH'"
msiinfo export "$MSI" Environment | grep -qF '=-*PATH' || { echo "PATH entry is wrong" >&2; exit 1; }
# wixl cannot start programs, so these steps are added here. 98 runs a program of the
# installation folder, waits for it and ignores its result; 226 does not wait. Both use the
# account of the user.
#   Quit     before files are replaced or removed: the client saves its state and ends
#   Forget   on removal: the folder leaves Explorer, files with content stay
#   Start    only after an installation with windows, so it runs in the session of the user
action() { # name type arguments sequence number condition
    msibuild "$MSI" -q "INSERT INTO \`CustomAction\` (\`Action\`, \`Type\`, \`Source\`, \`Target\`)
        VALUES ('$1', $2, 'INSTALLDIR', '\"[INSTALLDIR]dyskova-tray.exe\"$3')"
    msibuild "$MSI" -q "INSERT INTO \`$4\` (\`Action\`, \`Condition\`, \`Sequence\`) VALUES ('$1', '$6', $5)"
}
action Quit 98 ' --quit' InstallExecuteSequence 1390 'TRAYINSTALLED'
action Forget 98 ' --forget' InstallExecuteSequence 1391 'REMOVE="ALL" AND NOT UPGRADINGPRODUCTCODE'
action Start 226 '' InstallUISequence 1301 'NOT Installed'
[ "$(msiinfo export "$MSI" CustomAction | grep -c 'dyskova-tray.exe')" = 3 ] ||
    { echo "steps of the installer are missing" >&2; exit 1; }
# Wine accepts conditions that Windows does not; scripts/check-msi.ps1 asks Windows itself.
if msiinfo export "$MSI" InstallExecuteSequence | grep -F '\'; then
    echo "a condition of the installer is damaged" >&2; exit 1
fi
echo "$MSI"
