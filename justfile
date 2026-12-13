# Common development tasks. Run `just` to list available recipes.
set shell := ["bash", "-euo", "pipefail", "-c"]

# List available recipes
default:
    @just --list

# Typecheck all workspace crates and targets
check:
    cargo check --workspace --all-targets

# Format all Rust crates
fmt:
    cargo fmt --all

# Check Rust formatting without modifying files
fmt-check:
    cargo fmt --all --check

# Run Clippy across all workspace targets (warnings denied)
clippy:
    cargo clippy --workspace --all-targets -- -D warnings

# Build rustdoc across the workspace, including private items (warnings denied)
doc:
    RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --document-private-items --workspace

# Run unit and integration tests across the workspace
test:
    cargo test --workspace

# Start an ephemeral PostgreSQL 17 test container on tmpfs (port 54329 + /tmp/testlab-pg-sock)
test-db:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p /tmp/testlab-pg-sock
    chmod 1777 /tmp/testlab-pg-sock
    if docker ps -q --filter name=^/testlab-test-db$ | grep -q .; then
        echo "testlab-test-db is already running."
    else
        docker rm -f testlab-test-db >/dev/null 2>&1 || true
        docker run -d --rm --name testlab-test-db \
            --tmpfs /var/lib/postgresql/data:rw,noexec,nosuid \
            -e POSTGRES_USER=testlab \
            -e POSTGRES_PASSWORD=testlab \
            -e POSTGRES_DB=testlab \
            -p 127.0.0.1:54329:5432 \
            -v /tmp/testlab-pg-sock:/var/run/postgresql \
            postgres:17-alpine \
            -c fsync=off -c synchronous_commit=off -c full_page_writes=off -c max_connections=200 >/dev/null
    fi
    for _ in $(seq 1 40); do
        if docker exec testlab-test-db pg_isready -U testlab -d testlab >/dev/null 2>&1; then
            echo "TEST_DATABASE_URL=postgres://testlab:testlab@127.0.0.1:54329/testlab"
            echo "Socket URL:        postgres://testlab:testlab@localhost/testlab?host=/tmp/testlab-pg-sock"
            exit 0
        fi
        sleep 0.25
    done
    echo "Timed out waiting for testlab-test-db to become ready" >&2
    exit 1

# Stop the ephemeral PostgreSQL 17 test container
test-db-stop:
    docker rm -f testlab-test-db >/dev/null 2>&1 || true

# Run rustdoc tests across the workspace
test-doc:
    cargo test --doc --workspace

# Run the full local CI gate (Rust, web, docs, Playwright E2E)
ci:
    ./ci.sh

# Run the local CI gate without Playwright browser tests
ci-fast:
    ./ci.sh --no-e2e

# Format web frontend files with Prettier
web-fmt:
    npm --prefix web run format

# Check web frontend formatting without modifying files
web-fmt-check:
    npm --prefix web run format:check

# Lint web frontend with ESLint (warnings denied)
web-lint:
    npm --prefix web run lint

# Typecheck web frontend with svelte-check (warnings denied)
web-check:
    npm --prefix web run check

# Run web frontend unit tests
web-test:
    npm --prefix web test

# Build the web frontend SPA
web-build:
    npm --prefix web run build

# Run all web frontend CI checks (format, lint, check, test, build)
web-ci: web-fmt-check web-lint web-check web-test web-build

# Format docs site config, components, scripts, and styles with Prettier
docs-fmt:
    npm --prefix docs-site run format

# Run all docs site CI checks (format, build, link check)
docs-ci:
    npm --prefix docs-site run format:check
    ASTRO_TELEMETRY_DISABLED=1 npm --prefix docs-site run build

# Syntax-check and lint shell scripts with bash -n and shellcheck
shellcheck:
    for s in ci.sh deploy/backup.sh deploy/install.sh deploy/install-node.sh deploy/release-node.sh deploy/uninstall.sh deploy/libexec/testlab-docker-user; do bash -n "$s"; done
    shellcheck ci.sh deploy/backup.sh deploy/install.sh deploy/install-node.sh deploy/release-node.sh deploy/uninstall.sh deploy/libexec/testlab-docker-user

# Run the full local CI gate without Playwright E2E (aligned with ./ci.sh --no-e2e)
ci-all: ci-fast

# Regenerate TypeScript API bindings in web/src/lib/api/types/
gen-types:
    cargo test -p lab-core export_bindings
