#!/usr/bin/env bash
# Builds the Debian packages and the Docker image of the server into dist/.
#   scripts/package.sh [amd64] [arm64]      both by default; needs Docker with buildx
set -euo pipefail
cd "$(dirname "$0")/.."
OUT="${DYSKOVA_DIST:-dist}"
VERSION="${VERSION:-$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)}"
[ $# -gt 0 ] || set -- amd64 arm64
mkdir -p "$OUT"
for arch in "$@"; do
    args=(-f packaging/Dockerfile --platform "linux/$arch" --build-arg "VERSION=$VERSION")
    docker buildx build "${args[@]}" --target packages --output "type=local,dest=$OUT" .
    docker buildx build "${args[@]}" --target server --provenance=false --load \
        -t "dyskova-server:$VERSION" .
    docker save -o "$OUT/dyskova-server_${VERSION}_${arch}.docker.tar" "dyskova-server:$VERSION"
done
(cd "$OUT" && sha256sum dyskova* >SHA256SUMS && cat SHA256SUMS)
