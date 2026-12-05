# Multi-stage build: rust -> slim runtime. The bot is one static-ish binary
# (glibc dynamic because of the bundled Opus build).
FROM rust:1-slim AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
RUN apt-get update && apt-get install -y --no-install-recommends pkg-config libssl-dev \
 && cargo build --release --example webbot \
 && cp target/release/examples/webbot /usr/local/bin/ts6-music-bot

FROM debian:stable-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/ts6-music-bot /usr/local/bin/ts6-music-bot
WORKDIR /data
VOLUME ["/data"]
ENTRYPOINT ["ts6-music-bot"]
