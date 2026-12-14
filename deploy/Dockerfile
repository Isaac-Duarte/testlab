# Multi-stage OCI container build for pure-controller `labd`.
#
# Build from the repository root:
#   docker build -f deploy/Dockerfile -t testlab-labd:latest .
#
# Runtime image invariants:
# - Pure controller only: zero libvirt, qemu, xorriso, or hypervisor packages.
# - Embeds the built SvelteKit SPA (`web/build`) and Starlight docs (`docs-site/dist`).
# - Runs as unprivileged non-root `labd` user (UID/GID 10001).
# - Reads the 32-byte ChaCha20-Poly1305 encryption key from `/run/secrets/labd_key`
#   (mounted mode 0600 via Docker secrets — never via a `LABD_KEY` env var).

# ---------------------------------------------------------------------------
# Stage 1: Build SvelteKit SPA (`web/build`)
# ---------------------------------------------------------------------------
FROM node:24-bookworm-slim AS web-builder
WORKDIR /src/web

COPY web/package.json web/package-lock.json ./
RUN --mount=type=cache,target=/root/.npm npm ci --no-audit --no-fund

COPY design/tokens.css /src/design/tokens.css
COPY web/ ./
RUN npm run build

# ---------------------------------------------------------------------------
# Stage 2: Build Astro Starlight docs (`docs-site/dist`)
# ---------------------------------------------------------------------------
FROM node:24-bookworm-slim AS docs-builder
WORKDIR /src/docs-site

COPY docs-site/package.json docs-site/package-lock.json ./
RUN --mount=type=cache,target=/root/.npm npm ci --no-audit --no-fund

COPY docs/diagrams /src/docs/diagrams
COPY docs-site/ ./
ENV ASTRO_TELEMETRY_DISABLED=1
RUN npm run build

# ---------------------------------------------------------------------------
# Stage 3: Compile pure-controller `labd` binary (release, embedded SPA + docs)
# ---------------------------------------------------------------------------
FROM rust:1.100-bookworm AS rust-builder
WORKDIR /src

# Build tools required by Rust crypto crates (aws-lc-sys). No libvirt/qemu deps.
RUN apt-get update \
    && apt-get install -y --no-install-recommends cmake pkg-config \
    && rm -rf /var/lib/apt/lists/*

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY deploy/install-node.sh ./deploy/install-node.sh
COPY --from=web-builder /src/web/build ./web/build
COPY --from=docs-builder /src/docs-site/dist ./docs-site/dist

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p labd --bin labd \
    && cp /src/target/release/labd /usr/local/bin/labd

# ---------------------------------------------------------------------------
# Stage 4: Minimal pure-controller runtime image
# ---------------------------------------------------------------------------
FROM debian:bookworm-slim AS runtime

LABEL org.opencontainers.image.title="testlab-labd" \
      org.opencontainers.image.description="Testlab central control plane (pure controller: API, MCP, embedded web UI & docs)" \
      org.opencontainers.image.source="https://github.com/Isaac-Duarte/testlab"

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 labd \
    && useradd --system --uid 10001 --gid labd \
         --home-dir /var/lib/testlab \
         --shell /usr/sbin/nologin \
         --comment "Testlab controller" labd \
    && install -d -m 0750 -o labd -g labd /var/lib/testlab /etc/labd

COPY --from=rust-builder --chmod=0755 /usr/local/bin/labd /usr/local/bin/labd

USER labd:labd
WORKDIR /var/lib/testlab

ENV LABD_LISTEN=0.0.0.0:7610 \
    LABD_DATA_DIR=/var/lib/testlab \
    LABD_KEY_FILE=/run/secrets/labd_key \
    LABD_GUACD_ADDR=127.0.0.1:4822 \
    RUST_LOG=info,sqlx=warn

EXPOSE 7610

HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD curl -fsS http://127.0.0.1:7610/api/health >/dev/null || exit 1

ENTRYPOINT ["/usr/local/bin/labd"]
