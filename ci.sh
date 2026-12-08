#!/usr/bin/env bash
# Gate for every merge. Integration tests that need real libvirt: ./ci.sh --integration
set -euo pipefail
cd "$(dirname "$0")"
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
if [[ "${1:-}" == "--integration" ]]; then
  cargo test --workspace -- --ignored --test-threads=1
fi
if [[ -f web/package.json ]]; then
  (cd web && npm ci --silent && npm run check && npm test && npm run build)
fi
