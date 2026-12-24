#!/usr/bin/env bash
# Installs, upgrades and removes the Windows installer in Wine. This checks the installer and
# that the programs start, but not the folder: Wine has no Cloud Files.
#   tests/packages/msi.sh PATH_OF_DYSKOVA_EXE [OLD_MSI]
# dyskova-tray.exe must be in the same folder. OLD_MSI is an installer of a released version
# with the Windows service (0.2.2 or older); its upgrade is tested as well.
# Needs wine, wixl and msitools.
EXE="$(realpath "${1:?path of dyskova.exe is missing}")"
. "$(dirname "$0")/common.sh"
export WINEPREFIX="$WORK/wine" WINEDEBUG=-all WINEDLLOVERRIDES="mscoree,mshtml=" DISPLAY=
cleanup() {
    code=$?
    if [ $code -ne 0 ]; then
        for log in "$WORK"/*.log "$DATA"/*.log; do echo "--- $log"; tail -n 25 "$log" | tr -d '\0'; done 2>/dev/null
    fi
    wineserver -k 2>/dev/null || true
    rm -rf --one-file-system "$WORK"
    exit $code
}
PROGRAM="$WINEPREFIX/drive_c/Program Files/Dyskova/dyskova.exe"
TRAY="$WINEPREFIX/drive_c/Program Files/Dyskova/dyskova-tray.exe"
DATA="$WINEPREFIX/drive_c/users/$(id -un)/AppData/Local/Dyskova"
OLD_DATA="$WINEPREFIX/drive_c/ProgramData/Dyskova"
RELEASED="${2:+$(realpath "$2")}"
trap cleanup EXIT
# Programs that Wine leaves running keep a pipe open, so the output goes to a file.
run() {
    local code=0 out="$WORK/out.$BASHPID"
    timeout 60 wine "$@" >"$out" 2>>"$WORK/wine.log" </dev/null || code=$?
    tr -d '\r' <"$out"
    return $code
}
service() { run sc query Dyskova; }
running() { service | grep RUNNING >/dev/null; }
absent() { ! service | grep STATE >/dev/null; }
environment() { run reg query 'HKLM\System\CurrentControlSet\Control\Session Manager\Environment' /v PATH; }
# Versions of the listed products with our name.
products() {
    run reg query 'HKLM\Software\Microsoft\Windows\CurrentVersion\Uninstall' /s |
        awk '/^HKEY/ {v=""} /DisplayVersion/ {v=$3} /DisplayName.*Dyskova/ {n=1} n && v {print v; n=0; v=""}'
}

step "installers"
DYSKOVA_DIST="$WORK/old" VERSION=0.2.99 scripts/package-msi.sh "$EXE" >/dev/null
DYSKOVA_DIST="$WORK/new" VERSION="$VERSION" scripts/package-msi.sh "$EXE" >/dev/null
cp "$WORK"/old/*.msi "$WORK/old.msi"; cp "$WORK"/new/*.msi "$WORK/new.msi"
timeout 180 wineboot -i >/dev/null 2>&1
# Wine refuses to start other services while its own ones are still starting.
sleep 15; ok "Wine is ready"
# Windows are created, but nobody sees them.
run reg add 'HKCU\Software\Wine\Drivers' /v Graphics /d null /f >/dev/null
cd "$WORK"

RUN='HKLM\Software\Microsoft\Windows\CurrentVersion\Run'
starts_at_login() { run reg query "$RUN" /v Dyskova | grep -F 'dyskova-tray.exe" --background' >/dev/null; }
shortcut() { find "$WINEPREFIX/drive_c" -iname 'Dyskova.lnk' | grep . >/dev/null; }
answers() { run "$PROGRAM" status; }
silent() { ! answers >/dev/null; }

if [ -n "$RELEASED" ]; then
    step "upgrade from a version with a service"
    cp "$RELEASED" released.msi
    run msiexec /i released.msi /qn && ok "released version is installed"
    wait_for 20 "its service is running" running
    mkdir -p "$OLD_DATA/disks/x"; echo old >"$OLD_DATA/disks/x/file"
    run msiexec /i old.msi /qn && ok "upgrade succeeds"
    wait_for 20 "the service is gone" absent
    eq "$(products)" "0.2.99" "only the new version is listed"
    eq "$(cat "$OLD_DATA/disks/x/file")" old "old data is kept"
else
    step "install"
    run msiexec /i old.msi /qn && ok "installer succeeds"
fi
[ -f "$PROGRAM" ] || fail "client is installed"; ok "client is installed"
[ -f "$TRAY" ] || fail "taskbar program is installed"; ok "taskbar program is installed"
eq "$(run "$PROGRAM" --version)" "dyskova $VERSION" "client starts"
starts_at_login && ok "it starts at sign-in"
shortcut && ok "it is in the start menu"
environment | grep -i 'Program Files.Dyskova' >/dev/null && ok "client is in PATH"
# As Windows does it at sign-in.
timeout 120 wine "$TRAY" --background >"$WORK/tray.log" 2>&1 </dev/null &
wait_for 40 "it starts the client" answers
grep -q "not paired yet" "$DATA/client.log" && ok "the client writes its log"
echo "upload_limit = 1000000" >"$DATA/client.toml"
mkdir -p "$DATA/disks/x"; echo cached >"$DATA/disks/x/file"

step "upgrade"
run msiexec /i new.msi /qn && ok "installer succeeds"
wait_for 20 "the old client was stopped" silent
eq "$(products)" "$VERSION" "only the new version is listed"
eq "$(cat "$DATA/client.toml" "$DATA/disks/x/file")" "upload_limit = 1000000
cached" "settings and cache are kept"
starts_at_login && ok "it still starts at sign-in"
run msiexec /i old.msi /qn || true
eq "$(products)" "$VERSION" "an older version is refused"

step "remove"
run msiexec /x new.msi /qn
wait_for 20 "client is gone" test ! -e "$PROGRAM"
[ ! -e "$TRAY" ] && ok "taskbar program is gone"
if starts_at_login; then fail "nothing starts at sign-in"; fi; ok "nothing starts at sign-in"
if shortcut; then fail "start menu is clean"; fi; ok "start menu is clean"
if environment | grep -i 'Program Files.Dyskova' >/dev/null; then fail "PATH is clean"; fi; ok "PATH is clean"
eq "$(cat "$DATA/disks/x/file")" cached "settings and cache are kept"
echo "PASS Windows installer in Wine"
