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

# Regenerate TypeScript API bindings in web/src/lib/api/types/
gen-types:
    cargo test -p lab-core export_bindings
    cargo test -p labd --lib export_bindings
