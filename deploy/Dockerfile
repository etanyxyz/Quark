# Multi-stage build: rust -> slim runtime. The bot is one mostly-static binary
# (glibc dynamic because of the bundled Opus build).
FROM rust:1-slim AS build
WORKDIR /src
# git + ca-certificates: tsclientlib is a git dependency; cmake/make/pkg-config:
# bundled Opus (audiopus). No libssl-dev: reqwest is built with rustls (#22).
RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config cmake make git ca-certificates \
 && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock ./
# Dependency-cache layer (#23): build the whole dependency tree once against
# stub sources, so code-only changes don't re-resolve/rebuild it (the git
# deps + bundled Opus are the slow part).
RUN mkdir src \
 && echo 'fn main() {}' > src/main.rs \
 && echo '' > src/lib.rs \
 && cargo build --release --bin quark \
 && rm -rf src
COPY src src
# BuildKit preserves context mtimes (and rsync does too), so the synced
# sources can look *older* than the stub build's cargo fingerprints —
# cargo would then skip the real rebuild and the image would ship the
# stub binary. Touch every source to dirty the package; dependencies stay
# cached (#23).
RUN find src -name '*.rs' -exec touch {} + \
 && cargo build --release --bin quark \
 && cp target/release/quark /usr/local/bin/quark

FROM debian:stable-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/quark /usr/local/bin/quark
# Run as non-root; uid 1000 matches the typical host user that owns the
# ../data bind mount (see compose). Anonymous volumes inherit this
# ownership (#17).
RUN mkdir -p /data && chown 1000:1000 /data
WORKDIR /data
VOLUME ["/data"]
USER 1000:1000
# Unauthenticated liveness endpoint (the auth middleware bypasses /healthz).
# Port follows WEB_BIND; the compose contract keeps it 0.0.0.0:8080.
HEALTHCHECK --interval=30s --timeout=3s --start-period=15s --retries=3 \
  CMD P="${WEB_BIND:-0.0.0.0:8080}"; curl -fsS "http://127.0.0.1:${P##*:}/healthz" || exit 1
ENTRYPOINT ["quark"]
