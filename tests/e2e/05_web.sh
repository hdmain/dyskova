#!/usr/bin/env bash
# Stage 3: the web panel in a real browser (headless Chromium over HTTPS).
# Chrome aborts running requests with ERR_NETWORK_CHANGED when an interface of the
# machine changes, for example when another suite starts a container. A network
# namespace of its own keeps this suite apart.
if [ -z "${E2E_OWN_NET:-}" ]; then
    E2E_OWN_NET=1 exec unshare --net -- bash "$0" "$@"
fi
ip link set lo up
PORT="${E2E_PORT:-17450}"
. "$(dirname "$0")/common.sh"
command -v chromedriver >/dev/null && python3 -c 'import selenium' 2>/dev/null ||
    skip "chromium-driver or python3-selenium is not installed, the panel was not tested in a browser"

start_server
WEB="https://127.0.0.1:$((PORT + 1))"
curl -sk "$WEB/api/state" | jq -e '.setup and .setup_keys' >/dev/null || fail "no setup page"
if curl -s "$WEB/" >/dev/null 2>&1; then fail "the self-signed certificate was trusted"; fi
if curl -s -m 3 "http://127.0.0.1:$((PORT + 1))/" >/dev/null 2>&1; then fail "the panel answers over plain HTTP"; fi
ok "the panel only speaks HTTPS"
start_client a

DYSKOVA_WEB="$WEB" DYSKOVA_WORK="$WORK" DYSKOVA_CLI="$CLI" DYSKOVA_SRV="$SRV" \
    DYSKOVA_SHOTS="${E2E_SHOTS:-$WORK}" DYSKOVA_PORT="$PORT" python3 "$(dirname "$0")/web.py"
