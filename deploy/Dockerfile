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
RUN cargo build --release --bin quark \
 && cp target/release/quark /usr/local/bin/quark

FROM debian:stable-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/quark /usr/local/bin/quark
# Run as non-root; uid 1000 matches the typical host user that owns the
# ../data bind mount (see compose). Anonymous volumes inherit this
# ownership (#17).
RUN mkdir -p /data && chown 1000:1000 /data
WORKDIR /data
VOLUME ["/data"]
USER 1000:1000
ENTRYPOINT ["quark"]