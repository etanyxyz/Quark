# Multi-stage build: rust -> slim runtime. The bot is one mostly-static binary
# (glibc dynamic because of the bundled Opus build).
FROM rust:1-slim AS build
WORKDIR /src
# git + ca-certificates: tsclientlib is a git dependency; cmake: bundled Opus.
RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config libssl-dev cmake make git ca-certificates \
 && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY examples examples
RUN cargo build --release --example webbot \
 && cp target/release/examples/webbot /usr/local/bin/quark

FROM debian:stable-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/quark /usr/local/bin/quark
WORKDIR /data
VOLUME ["/data"]
ENTRYPOINT ["quark"]