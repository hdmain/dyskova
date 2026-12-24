#!/usr/bin/env bash
# Runs the browser suite (05_web) on the test machine in a container that brings
# Chromium along, so nothing has to be installed there. It tests the programs that
# deploy-test.sh installed. Needs Docker on the test machine; see lib.sh for the
# variables. The image dyskova-test-web is kept for the next run.
set -euo pipefail
cd "$(dirname "$0")/.."
. scripts/lib.sh
check_target
DIR="$(echo 'mktemp -d /tmp/dyskova-e2e.XXXXXX' | remote)"
trap 'echo "rm -rf -- \"\$1\"" | remote "$DIR"' EXIT
upload tests/e2e/* "$DIR/"
remote "$DIR" <<'REMOTE'
set -euo pipefail
docker image inspect dyskova-test-web >/dev/null 2>&1 || nice docker build -q -t dyskova-test-web - <<'IMAGE'
FROM debian:13-slim
RUN apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq \
    --no-install-recommends chromium chromium-driver python3-selenium fuse3 jq curl \
    iproute2 procps >/dev/null && rm -rf /var/lib/apt/lists/*
IMAGE
code=0
timeout -k 10 300 docker run --rm --init --name "dyskova-test-web-$$" --network none --memory 1200m \
    --device /dev/fuse --cap-add SYS_ADMIN --cap-add NET_ADMIN --security-opt apparmor=unconfined \
    -e E2E_OWN_NET=1 -v "$1:/e2e:ro" -v /usr/bin/dyskova:/usr/bin/dyskova:ro \
    -v /usr/bin/dyskova-server:/usr/bin/dyskova-server:ro \
    dyskova-test-web bash /e2e/05_web.sh >"$1/log" 2>&1 || code=$?
if [ $code -eq 0 ]; then echo "PASS 05_web ($(grep -c '^  ok' "$1/log") checks)"; else cat "$1/log"; exit $code; fi
REMOTE
