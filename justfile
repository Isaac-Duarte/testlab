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

# Run Clippy across default and e2e targets (warnings denied)
clippy:
    cargo clippy --workspace --all-targets -- -D warnings
    cargo clippy -p labd --features e2e --all-targets -- -D warnings

# Build rustdoc across the workspace, including private items (warnings denied)
doc:
    RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --document-private-items --workspace

# Run unit and integration tests across the workspace
test:
    cargo test --workspace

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
    for s in ci.sh deploy/install.sh deploy/uninstall.sh deploy/libexec/testlab-docker-user; do bash -n "$s"; done
    shellcheck ci.sh deploy/install.sh deploy/uninstall.sh deploy/libexec/testlab-docker-user

# Run Rust, web, and docs checks (fast CI gate, no Playwright E2E)
ci-all: fmt-check clippy doc test test-doc web-ci docs-ci

# Regenerate TypeScript API bindings in web/src/lib/api/types/
gen-types:
    cargo test -p lab-core export_bindings
