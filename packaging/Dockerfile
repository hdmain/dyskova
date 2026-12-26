# Builds the Debian packages and the image of the server, for x86_64 and ARM64.
# Use scripts/package.sh.

FROM --platform=$BUILDPLATFORM rust:1-slim-bookworm AS rust

# The oldest supported system, so the programs also run on newer ones.
FROM --platform=$BUILDPLATFORM ubuntu:22.04 AS build
RUN apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq \
        --no-install-recommends ca-certificates g++ make cmake perl xz-utils \
        g++-aarch64-linux-gnu libc6-dev-arm64-cross >/dev/null \
    && rm -rf /var/lib/apt/lists/*
COPY --from=rust /usr/local/rustup /usr/local/rustup
COPY --from=rust /usr/local/cargo /usr/local/cargo
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:/usr/bin:/bin:/usr/sbin:/sbin
RUN rustup target add x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu
WORKDIR /src
COPY . .
ARG TARGETARCH VERSION=
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/target,sharing=locked \
    set -eu; \
    case "$TARGETARCH" in \
        amd64) triple=x86_64-unknown-linux-gnu ;; \
        arm64) triple=aarch64-unknown-linux-gnu ;; \
        *) echo "unsupported architecture $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    cargo build --release --locked --target-dir /target --target "$triple" \
        -p dyskova-server -p dyskova-client; \
    mkdir -p /out/bin /out/deb /out/root/var/lib/dyskova /out/root/etc/dyskova; \
    cp "/target/$triple/release/dyskova-server" "/target/$triple/release/dyskova" /out/bin/; \
    for kind in server client; do \
        sh packaging/build-deb.sh "$kind" "$TARGETARCH" /out/bin /out/deb; \
    done; \
    cp packaging/server/server.toml /out/root/etc/dyskova/

FROM scratch AS packages
COPY --from=build /out/deb/ /

# Contains the C library and root certificates, but no shell.
FROM gcr.io/distroless/cc-debian13 AS server
COPY --from=build /out/bin/dyskova-server /usr/bin/dyskova-server
COPY --from=build /out/root/etc/dyskova /etc/dyskova
COPY --from=build --chown=10001:10001 /out/root/var/lib/dyskova /var/lib/dyskova
USER 10001:10001
VOLUME /var/lib/dyskova
EXPOSE 7443/udp 7443/tcp 8443/tcp 8007/tcp
ENTRYPOINT ["/usr/bin/dyskova-server"]
CMD ["run"]
