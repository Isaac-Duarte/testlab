#!/usr/bin/env bash
# Gate for every merge.
#   ./ci.sh                  everything, including the browser tests (web/e2e, ~2 min)
#   ./ci.sh --no-e2e         skip the browser tests (or CI_SKIP_E2E=1) for a quick local run
#   ./ci.sh --integration    also the tests that need real libvirt
set -euo pipefail
cd "$(dirname "$0")"

integration=0
e2e=1
for arg in "$@"; do
  case "$arg" in
    --integration) integration=1 ;;
    --no-e2e) e2e=0 ;;
    *) echo "ci.sh: unknown option $arg (use --integration, --no-e2e)" >&2; exit 2 ;;
  esac
done
[[ "${CI_SKIP_E2E:-}" == 1 ]] && e2e=0

# Markers of E2E fake mode (crates/labd/src/e2e.rs). The production binary must have none.
FAKE_MODE_MARKERS=(TESTLAB-E2E-FAKE-MODE x-testlab-test-user testlab_test_user /__test/reset)

cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy -p labd --features e2e --all-targets -- -D warnings
cargo test --workspace
if [[ "$integration" == 1 ]]; then
  cargo test --workspace -- --ignored --test-threads=1
fi

# The default build (what deploy/install.sh ships) must not contain fake mode.
cargo build --quiet -p labd --bin labd
for m in "${FAKE_MODE_MARKERS[@]}"; do
  if grep -aqF -- "$m" target/debug/labd; then
    echo "ci.sh: target/debug/labd contains \"$m\": E2E fake mode leaked into the default build" >&2
    exit 1
  fi
done

if [[ -f web/package.json ]]; then
  (cd web && npm ci --silent && npm run check && npm test && npm run build)
fi

if [[ "$e2e" == 1 && -f web/e2e/playwright.config.ts ]]; then
  chromium=$(cd web && node -e "import('@playwright/test').then(p => console.log(p.chromium.executablePath()))")
  if [[ ! -x "$chromium" ]]; then
    echo "ci.sh: Chromium for Playwright isn't installed. Install it with:" >&2
    echo "  (cd web && npx playwright install chromium)" >&2
    echo "or skip the browser tests: ./ci.sh --no-e2e" >&2
    exit 1
  fi
  cargo build --quiet -p labd --features e2e --bin labd-e2e
  # Sanity check for the grep above: the fake-mode binary does have the markers.
  for m in "${FAKE_MODE_MARKERS[@]}"; do
    grep -aqF -- "$m" target/debug/labd-e2e || { echo "ci.sh: marker \"$m\" not found in labd-e2e; update FAKE_MODE_MARKERS" >&2; exit 1; }
  done
  (cd web && npm run e2e)
fi
