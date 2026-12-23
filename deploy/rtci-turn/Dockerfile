# Multi-stage build for the standalone pure-Rust `rtci-turn` server (drop-in coturn replacement).
#
# Build from the repository root:
#   docker build -f deploy/rtci-turn/Dockerfile -t rtci-turn:local .

FROM rust:1-bookworm AS builder

WORKDIR /src
COPY . .

RUN cargo build --release --example turn-server && \
    strip /src/target/release/examples/turn-server

FROM debian:bookworm-slim AS runtime

RUN apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates && \
    rm -rf /var/lib/apt/lists/* && \
    groupadd --system --gid 10001 rtci && \
    useradd --system --uid 10001 --gid rtci --home-dir /nonexistent --shell /usr/sbin/nologin rtci && \
    mkdir -p /etc/rtci-turn && \
    chown rtci:rtci /etc/rtci-turn

COPY --from=builder /src/target/release/examples/turn-server /usr/local/bin/rtci-turn
COPY deploy/rtci-turn/turnserver.conf.example /etc/rtci-turn/turnserver.conf.example

LABEL org.opencontainers.image.title="rtci-turn" \
      org.opencontainers.image.description="Pure-Rust RFC 8656 / RFC 6062 TURN & STUN server (drop-in coturn replacement)" \
      org.opencontainers.image.url="https://github.com/Brainwires/rtci" \
      org.opencontainers.image.source="https://github.com/Brainwires/rtci" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0"

USER rtci:rtci

EXPOSE 3478/udp 3478/tcp 5349/tcp 443/tcp

ENV RUST_LOG=info

ENTRYPOINT ["/usr/local/bin/rtci-turn"]
CMD ["--config", "/etc/rtci-turn/turnserver.conf"]
