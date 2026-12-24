#!/usr/bin/env bash
# Installs, upgrades and removes the Windows installer in Wine. This checks the
# installer and the service, but not mounting, which needs the WinFsp driver.
#   tests/packages/msi.sh PATH_OF_DYSKOVA_EXE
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
DATA="$WINEPREFIX/drive_c/ProgramData/Dyskova"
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
DYSKOVA_DIST="$WORK/old" VERSION=0.0.9 scripts/package-msi.sh "$EXE" >/dev/null
DYSKOVA_DIST="$WORK/new" VERSION="$VERSION" scripts/package-msi.sh "$EXE" >/dev/null
cp "$WORK"/old/*.msi "$WORK/old.msi"; cp "$WORK"/new/*.msi "$WORK/new.msi"
timeout 180 wineboot -i >/dev/null 2>&1
# Wine refuses to start other services while its own ones are still starting.
sleep 15; ok "Wine is ready"
cd "$WORK"

step "install"
run msiexec /i old.msi /qn && ok "installer succeeds"
[ -f "$PROGRAM" ] || fail "program is installed"; ok "program is installed"
wait_for 20 "service is running" running
eq "$(run "$PROGRAM" --version)" "dyskova $VERSION" "program starts"
wait_for 10 "service answers" run "$PROGRAM" status
wait_for 10 "service writes its log" grep -q "not paired yet" "$DATA/service.log"
environment | grep -i 'Program Files.Dyskova' >/dev/null && ok "program is in PATH"
echo "upload_limit = 1000000" >"$DATA/client.toml"
mkdir -p "$DATA/disks/x"; echo cached >"$DATA/disks/x/file"

step "upgrade"
run msiexec /i new.msi /qn
wait_for 20 "service is running" running
eq "$(products)" "$VERSION" "only the new version is listed"
eq "$(cat "$DATA/client.toml" "$DATA/disks/x/file")" "upload_limit = 1000000
cached" "settings and cache are kept"
run msiexec /i old.msi /qn || true
eq "$(products)" "$VERSION" "an older version is refused"

step "remove"
run msiexec /x new.msi /qn
wait_for 20 "service is gone" absent
[ ! -e "$PROGRAM" ] && ok "program is gone"
if environment | grep -i 'Program Files.Dyskova' >/dev/null; then fail "PATH is clean"; fi; ok "PATH is clean"
eq "$(cat "$DATA/disks/x/file")" cached "settings and cache are kept"
echo "PASS Windows installer in Wine"
