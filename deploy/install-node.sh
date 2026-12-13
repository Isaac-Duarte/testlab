#!/usr/bin/env bash
# Install a cryptographically verified `lab-node` worker binary on Linux (x86_64/aarch64)
# or Apple Silicon macOS (arm64) from your self-hosted Testlab controller (or a local
# `deploy/release-node.sh` artifact directory).
#
# Security invariants (DISTRIBUTED-DESIGN.md §7.3 & §8.2):
# - Downloads strictly from your self-hosted controller (`--server-url`, TLS 1.2+ for non-loopback
#   HTTPS unless `--insecure-http` is explicitly passed) authenticated with a one-time join token
#   (`labjoin_...`) or enrolled node token (`labnode_...`), OR installs offline via `--from-dir`.
# - Verifies the `.minisig` Ed25519 signature and signed trusted comment bindings
#   (`version`, `target`, `file`) against the pinned Testlab release public key.
# - Fails closed by default if `minisign` is absent or if signature verification fails.
# - Optional pinned SHA-256 verification (`--allow-sha256-fallback --sha256 <64hex>`) is
#   allowed ONLY when `minisign` is absent and prints a prominent warning; if `minisign`
#   is present and verification fails, this script ALWAYS aborts.
#
# Usage:
#   printf '%s\n' 'labjoin_...' | sudo deploy/install-node.sh --server-url https://testlab.example.com --token-stdin
#   deploy/install-node.sh --server-url https://testlab.example.com --version 0.1.1 --token-file /etc/lab-node/node.token
#   sudo deploy/install-node.sh --from-dir ./dist/releases/v0.1.1 --version 0.1.1
#   deploy/install-node.sh --dry-run --server-url https://testlab.example.com --version 0.1.1
set -Eeuo pipefail

# Pinned Minisign Ed25519 release signing public keys.
# Must match `EMBEDDED_RELEASE_PUBLIC_KEYS` in `crates/lab-node-bin/src/upgrade.rs`.
readonly -a RELEASE_PUBLIC_KEYS=(
  "RWQyWJYrtQ6XcKHMmCHryGyRFAUzoVxQxht1MoqSfOvRD0sg2Clg8Hew"
)

# Active key set: defaults to pinned RELEASE_PUBLIC_KEYS; honors an explicit
# RELEASE_PUBLIC_KEY environment override for testing or custom builds.
ACTIVE_RELEASE_PUBLIC_KEYS=("${RELEASE_PUBLIC_KEYS[@]}")
RELEASE_PUBLIC_KEY_OVERRIDE=0
if [[ -n "${RELEASE_PUBLIC_KEY:-}" ]]; then
  ACTIVE_RELEASE_PUBLIC_KEYS=("$RELEASE_PUBLIC_KEY")
  RELEASE_PUBLIC_KEY_OVERRIDE=1
fi

usage() {
  cat <<'EOF'
Usage: deploy/install-node.sh [options]

Download (from your self-hosted Testlab controller) or ingest (from --from-dir),
cryptographically verify, and install the Testlab `lab-node` worker binary for Linux
(x86_64, aarch64) or Apple Silicon macOS (arm64).

Options:
  --server-url URL            Self-hosted Testlab controller URL
                              (default: https://testlab.example.com).
  --version VERSION           Release semver to install (e.g. 0.1.1 or v0.1.1).
                              If omitted, resolves the latest hosted release for this
                              platform from the controller (`/api/node/releases/latest`).
  --token-stdin               Read a `labjoin_...` or `labnode_...` bearer token from stdin
                              (recommended so tokens never appear in shell history or `ps`).
  --token-file PATH           Read a `labjoin_...` or `labnode_...` bearer token from a file.
  --from-dir DIR              Install offline from a local directory containing
                              `lab-node-v<ver>-<triple>` and `.minisig` (skips HTTP).
  --ca-cert PATH              Custom PEM CA bundle trusted for controller HTTPS.
  --insecure-http             Explicitly allow plaintext `http://` to non-loopback controllers.
  --install-dir DIR           Destination directory (or set INSTALL_DIR env var).
                              Defaults: /usr/local/bin on Linux,
                              ~/.local/share/lab-node/bin on macOS (with optional
                              ~/.local/bin/lab-node symlink when ~/.local/bin exists
                              and is writable).
  --allow-sha256-fallback     Permit pinned SHA-256 verification ONLY when `minisign`
                              is not installed (requires --sha256 <64-hex-digest>).
                              Never overrides a failed `minisign` check.
  --sha256 DIGEST             Expected 64-hex SHA-256 digest for --allow-sha256-fallback.
  --dry-run                   Print resolved URLs and steps without downloading or installing.
  -h, --help                  Show this help.

Environment:
  LAB_JOIN_TOKEN              One-time `labjoin_...` token (used if --token-stdin/--token-file omitted).
  LAB_NODE_TOKEN              Enrolled `labnode_...` token (fallback if LAB_JOIN_TOKEN is unset).
  CF_ACCESS_CLIENT_ID         Optional Cloudflare Access Service Token client ID.
  CF_ACCESS_CLIENT_SECRET     Optional Cloudflare Access Service Token secret.
  INSTALL_DIR                 Default destination directory when --install-dir is omitted.
  RELEASE_PUBLIC_KEY          Override embedded Minisign public keys (testing/custom builds).
EOF
}

VERSION=""
INSTALL_DIR="${INSTALL_DIR:-}"
INSTALL_DIR_EXPLICIT=0
if [[ -n "$INSTALL_DIR" ]]; then
  INSTALL_DIR_EXPLICIT=1
fi
SERVER_URL="https://testlab.example.com"
TOKEN_STDIN=0
TOKEN_FILE=""
FROM_DIR=""
CA_CERT=""
INSECURE_HTTP=0
ALLOW_SHA256_FALLBACK=0
EXPECTED_SHA256=""
DRY_RUN=0

while (($#)); do
  case "$1" in
    --version)
      VERSION="${2:?--version requires a semver value}"
      shift
      ;;
    --install-dir)
      INSTALL_DIR="${2:?--install-dir requires a directory path}"
      INSTALL_DIR_EXPLICIT=1
      shift
      ;;
    --server-url)
      SERVER_URL="${2:?--server-url requires a URL}"
      shift
      ;;
    --token-stdin)
      TOKEN_STDIN=1
      ;;
    --token-file)
      TOKEN_FILE="${2:?--token-file requires a file path}"
      shift
      ;;
    --from-dir)
      FROM_DIR="${2:?--from-dir requires a directory path}"
      shift
      ;;
    --ca-cert)
      CA_CERT="${2:?--ca-cert requires a file path}"
      shift
      ;;
    --insecure-http)
      INSECURE_HTTP=1
      ;;
    --allow-sha256-fallback)
      ALLOW_SHA256_FALLBACK=1
      ;;
    --sha256)
      EXPECTED_SHA256="${2:?--sha256 requires a 64-character hex digest}"
      shift
      ;;
    --dry-run)
      DRY_RUN=1
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    *)
      printf 'Unknown option: %s (see --help)\n' "$1" >&2
      exit 64
      ;;
  esac
  shift
done

if [[ -t 1 ]]; then
  B=$'\e[1m' G=$'\e[32m' Y=$'\e[33m' R=$'\e[31m' D=$'\e[2m' N=$'\e[0m'
else
  B="" G="" Y="" R="" D="" N=""
fi

info() { printf '  %s\n' "$*"; }
ok() { printf '  %s✔%s %s\n' "$G" "$N" "$*"; }
warn() { printf '  %s▲ %s%s\n' "$Y" "$*" "$N" >&2; }
die() {
  printf '\n%s✘ %s%s\n' "$R" "$1" "$N" >&2
  if [[ -n "${2:-}" ]]; then
    printf '  Fix: %s\n' "$2" >&2
  fi
  exit 1
}
have() { command -v "$1" >/dev/null 2>&1; }

TMP_DIR=""
STAGE_BIN=""
cleanup() {
  if [[ -n "$STAGE_BIN" && -f "$STAGE_BIN" ]]; then
    rm -f -- "$STAGE_BIN"
  fi
  if [[ -n "$TMP_DIR" && -d "$TMP_DIR" ]]; then
    rm -rf -- "$TMP_DIR"
  fi
}
trap cleanup EXIT

detect_target() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  case "$os:$arch" in
    Linux:x86_64 | Linux:amd64)
      printf '%s' "x86_64-unknown-linux-gnu"
      ;;
    Linux:aarch64 | Linux:arm64)
      printf '%s' "aarch64-unknown-linux-gnu"
      ;;
    Darwin:arm64 | Darwin:aarch64)
      printf '%s' "aarch64-apple-darwin"
      ;;
    Darwin:x86_64)
      die "Intel macOS (x86_64) is not supported: Tart requires Apple Silicon (arm64)." \
        "Run lab-node on an Apple Silicon Mac or a Linux KVM host (x86_64/aarch64)."
      ;;
    *)
      die "Unsupported platform: ${os}/${arch}." \
        "Supported targets are Linux (x86_64, aarch64) and Apple Silicon macOS (arm64)."
      ;;
  esac
}

validate_version() {
  local ver="$1"
  ver="${ver#v}"
  if [[ ! "$ver" =~ ^[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]+)?$ ]]; then
    die "Invalid release version '${1}' (expected semver like 0.1.1)." \
      "Pass --version <semver>, e.g. --version 0.1.1."
  fi
  printf '%s' "$ver"
}

is_loopback_http() {
  local url="$1"
  [[ "$url" == http://127.0.0.1* || "$url" == http://localhost* || "$url" == "http://[::1]"* ]]
}

# Build curl arguments (using a private 0600 header config file so Bearer tokens never appear in `ps`).
build_curl_config() {
  local cfg_path="$1" token="$2"
  : >"$cfg_path"
  chmod 0600 "$cfg_path"
  printf 'header = "Authorization: Bearer %s"\n' "$token" >>"$cfg_path"
  if [[ -n "${CF_ACCESS_CLIENT_ID:-}" && -n "${CF_ACCESS_CLIENT_SECRET:-}" ]]; then
    printf 'header = "CF-Access-Client-Id: %s"\n' "$CF_ACCESS_CLIENT_ID" >>"$cfg_path"
    printf 'header = "CF-Access-Client-Secret: %s"\n' "$CF_ACCESS_CLIENT_SECRET" >>"$cfg_path"
  fi
}

curl_controller() {
  local cfg_path="$1"
  shift
  local -a args=(--noproxy '*' -fsS -K "$cfg_path")
  if [[ "$SERVER_URL" == https://* ]]; then
    args+=(--proto '=https' --tlsv1.2)
  elif is_loopback_http "$SERVER_URL" || ((INSECURE_HTTP)); then
    args+=(--proto '=http,https')
  else
    die "Refusing plaintext http:// to non-loopback controller '${SERVER_URL}'." \
      "Use https:// or pass --insecure-http explicitly."
  fi
  if [[ -n "$CA_CERT" ]]; then
    args+=(--cacert "$CA_CERT")
  fi
  curl "${args[@]}" "$@"
}

resolve_auth_token() {
  local tok=""
  if ((TOKEN_STDIN)); then
    IFS= read -r tok || true
  elif [[ -n "$TOKEN_FILE" ]]; then
    [[ -r "$TOKEN_FILE" ]] || die "Cannot read token file '${TOKEN_FILE}'." "Check file permissions."
    tok="$(tr -d '\r\n' <"$TOKEN_FILE")"
  elif [[ -n "${LAB_JOIN_TOKEN:-}" ]]; then
    tok="$LAB_JOIN_TOKEN"
  elif [[ -n "${LAB_NODE_TOKEN:-}" ]]; then
    tok="$LAB_NODE_TOKEN"
  fi
  tok="$(printf '%s' "$tok" | tr -d '\r\n')"
  if [[ -z "$tok" ]]; then
    die "A controller token (labjoin_... or labnode_...) is required to download hosted releases." \
      "Pipe a one-time join token via --token-stdin, pass --token-file <path>, set LAB_JOIN_TOKEN, or install offline with --from-dir <dir>."
  fi
  printf '%s' "$tok"
}

resolve_latest_version() {
  local cfg_path="$1" triple="$2" json ver
  have curl || die "curl is required to query the controller for the latest release." "Install curl or pass --version <semver>."
  local latest_url="${SERVER_URL}/api/node/releases/latest?target=${triple}"
  json="$(curl_controller "$cfg_path" "$latest_url")" ||
    die "Failed to query latest hosted release from ${latest_url}." \
      "Upload a signed release via Admin -> Nodes -> Updates or 'labd node release import', or pass --version <semver>."
  ver="$(printf '%s\n' "$json" | sed -n 's/.*"version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
  if [[ -z "$ver" ]]; then
    die "Could not parse version from ${latest_url}." "Pass --version <semver> explicitly."
  fi
  validate_version "$ver"
}

compute_sha256() {
  local file="$1"
  if have sha256sum; then
    sha256sum -- "$file" | awk '{print tolower($1)}'
  elif have shasum; then
    shasum -a 256 -- "$file" | awk '{print tolower($1)}'
  else
    die "Neither sha256sum nor shasum is installed." "Install coreutils (Linux) or use macOS shasum."
  fi
}

verify_trusted_comment() {
  local sig_file="$1" expected_ver="$2" expected_triple="$3" expected_file="$4"
  local tc_line tok key val got_ver="" got_target="" got_file=""
  local -a tokens=()

  tc_line="$(sed -n '3p' "$sig_file" | tr -d '\r')"
  if [[ "$tc_line" != "trusted comment:"* ]]; then
    die "Signature file is missing a signed trusted comment line." \
      "Ensure the signed release .minisig file was not modified."
  fi
  tc_line="${tc_line#trusted comment:}"
  # Parse whitespace/tab-separated key:value tokens without globbing
  # (matching crates/lab-node-bin/src/upgrade.rs).
  IFS=$' \t' read -r -a tokens <<<"$tc_line"
  for tok in "${tokens[@]}"; do
    if [[ "$tok" == *:* ]]; then
      key="${tok%%:*}"
      val="${tok#*:}"
      case "$key" in
        version) got_ver="${val#v}" ;;
        target) got_target="$val" ;;
        file) got_file="$val" ;;
      esac
    fi
  done

  if [[ "$got_ver" != "$expected_ver" ]]; then
    die "Signed trusted comment version mismatch: expected '${expected_ver}', got '${got_ver}'." \
      "Aborting installation to prevent release replay."
  fi
  if [[ "$got_target" != "$expected_triple" ]]; then
    die "Signed trusted comment target mismatch: expected '${expected_triple}', got '${got_target}'." \
      "Aborting installation to prevent architecture substitution."
  fi
  if [[ "$got_file" != "$expected_file" ]]; then
    die "Signed trusted comment filename mismatch: expected '${expected_file}', got '${got_file}'." \
      "Aborting installation to prevent binary substitution."
  fi
}

verify_release() {
  local bin_file="$1" sig_file="$2" expected_ver="$3" expected_triple="$4" expected_file="$5"

  if have minisign; then
    local pk verified=0
    info "Verifying Ed25519 .minisig signature with minisign..."
    for pk in "${ACTIVE_RELEASE_PUBLIC_KEYS[@]}"; do
      [[ -n "$pk" ]] || continue
      if minisign -V -P "$pk" -m "$bin_file" -x "$sig_file" >/dev/null 2>&1; then
        verified=1
        break
      fi
    done
    if ((!verified)); then
      die "minisign signature verification FAILED for ${expected_file}." \
        "Refusing to install an untrusted binary (fail-closed). Check the release tag and signature."
    fi
    verify_trusted_comment "$sig_file" "$expected_ver" "$expected_triple" "$expected_file"
    ok "minisign Ed25519 signature and trusted comment verified (${expected_file})"
    return 0
  fi

  # minisign is not installed: fail closed unless the operator explicitly opted into pinned SHA-256.
  if ((ALLOW_SHA256_FALLBACK)); then
    if [[ -z "$EXPECTED_SHA256" ]]; then
      die "--allow-sha256-fallback requires --sha256 <64-hex-digest>." \
        "Install minisign (recommended) or supply the release's pinned --sha256 digest."
    fi
    local normalized_expected actual_sha256
    normalized_expected="$(printf '%s' "$EXPECTED_SHA256" | tr '[:upper:]' '[:lower:]')"
    if [[ ! "$normalized_expected" =~ ^[0-9a-f]{64}$ ]]; then
      die "Invalid --sha256 digest (expected 64 lowercase/uppercase hex characters)." \
        "Pass a valid 64-character SHA-256 hex digest."
    fi
    warn "minisign is not installed: skipping cryptographic Ed25519 signature verification and falling back to pinned SHA-256 ONLY because --allow-sha256-fallback was passed."
    actual_sha256="$(compute_sha256 "$bin_file")"
    if [[ "$actual_sha256" != "$normalized_expected" ]]; then
      die "SHA-256 mismatch for ${expected_file}: expected ${normalized_expected}, got ${actual_sha256}." \
        "Refusing to install corrupted or tampered binary."
    fi
    ok "Pinned SHA-256 verified (${actual_sha256})"
    return 0
  fi

  printf '\n%s✘ minisign is not installed — refusing to install unverified binary (fail-closed).%s\n' "$R" "$N" >&2
  cat >&2 <<EOF

  Install minisign and re-run this script:
    macOS (Homebrew):  brew install minisign
    Debian / Ubuntu:   sudo apt install minisign
    openSUSE:          sudo zypper install minisign
    Arch Linux:        sudo pacman -S minisign
    Fedora:            sudo dnf install minisign

  Or, if upgrading an existing enrolled worker, use lab-node's built-in Ed25519 verifier:
    sudo lab-node upgrade --version ${expected_ver}

  Manual minisign verification command:
    minisign -V -P ${ACTIVE_RELEASE_PUBLIC_KEYS[0]} -m ${expected_file} -x ${expected_file}.minisig

  To verify against an out-of-band pinned SHA-256 digest without minisign (weaker):
    $0 --server-url ${SERVER_URL} --version ${expected_ver} --allow-sha256-fallback --sha256 <64-hex-sha256>
EOF
  exit 1
}

maybe_link_macos_bin() {
  local dest_path="$1" symlink_path="$2"
  local symlink_dir
  symlink_dir="$(dirname -- "$symlink_path")"

  if [[ ! -d "$symlink_dir" || ! -w "$symlink_dir" ]]; then
    return 0
  fi
  if [[ -e "$symlink_path" && ! -L "$symlink_path" ]]; then
    warn "Skipping symlink ${symlink_path}: a non-symlink file already exists."
    return 0
  fi
  if ln -sfn -- "$dest_path" "$symlink_path"; then
    ok "Symlinked ${symlink_path} -> ${dest_path}"
  else
    warn "Could not create symlink ${symlink_path} -> ${dest_path}; continuing."
  fi
}

# --- Main ---
TARGET_TRIPLE="$(detect_target)"
HOST_OS="$(uname -s)"

MACOS_SYMLINK_PATH=""
SYMLINK_DIR=""
if [[ -z "$INSTALL_DIR" ]]; then
  if [[ "$HOST_OS" == "Darwin" ]]; then
    if [[ -z "${HOME:-}" ]]; then
      die "HOME is not set; cannot determine default macOS install directory." \
        "Set HOME or pass --install-dir <dir>."
    fi
    INSTALL_DIR="${HOME%/}/.local/share/lab-node/bin"
  else
    INSTALL_DIR="/usr/local/bin"
  fi
fi
if [[ "$HOST_OS" == "Darwin" ]] && ((!INSTALL_DIR_EXPLICIT)) && [[ -n "${HOME:-}" ]]; then
  SYMLINK_DIR="${HOME%/}/.local/bin"
  MACOS_SYMLINK_PATH="${SYMLINK_DIR}/lab-node"
fi

if ((RELEASE_PUBLIC_KEY_OVERRIDE)); then
  warn "Using RELEASE_PUBLIC_KEY environment override instead of embedded release public keys."
fi

if [[ -n "$EXPECTED_SHA256" ]] && ((!ALLOW_SHA256_FALLBACK)); then
  die "--sha256 was provided without --allow-sha256-fallback." \
    "Install minisign (recommended) or pass --allow-sha256-fallback alongside --sha256."
fi

if [[ "$SERVER_URL" != https://* ]] && ! is_loopback_http "$SERVER_URL"; then
  warn "--server-url '${SERVER_URL}' does not use https://; lab-node requires https:// for non-loopback controllers unless --insecure-http is passed."
fi
SERVER_URL="${SERVER_URL%/}"

TMP_DIR="$(umask 077 && mktemp -d "${TMPDIR:-/tmp}/lab-node-install.XXXXXX")"
CURL_CFG="${TMP_DIR}/curl.cfg"

if [[ -n "$FROM_DIR" ]]; then
  if [[ -z "$VERSION" ]]; then
    die "--from-dir requires --version <semver>." "Pass --version <semver> matching the artifact in ${FROM_DIR}."
  fi
  VERSION="$(validate_version "$VERSION")"
else
  if [[ -z "$VERSION" ]]; then
    if ((DRY_RUN)); then
      VERSION="0.1.1"
      info "--dry-run without --version: previewing with placeholder version ${VERSION}"
    else
      AUTH_TOKEN="$(resolve_auth_token)"
      build_curl_config "$CURL_CFG" "$AUTH_TOKEN"
      VERSION="$(resolve_latest_version "$CURL_CFG" "$TARGET_TRIPLE")"
    fi
  else
    VERSION="$(validate_version "$VERSION")"
    if ((!DRY_RUN)); then
      AUTH_TOKEN="$(resolve_auth_token)"
      build_curl_config "$CURL_CFG" "$AUTH_TOKEN"
    fi
  fi
fi

ASSET_NAME="lab-node-v${VERSION}-${TARGET_TRIPLE}"
BIN_URL="${SERVER_URL}/api/node/releases/v${VERSION}/${ASSET_NAME}"
SIG_URL="${BIN_URL}.minisig"
DEST_PATH="${INSTALL_DIR%/}/lab-node"

printf '%sTestlab worker installer (lab-node — self-hosted)%s\n' "$B" "$N"
info "Target:      ${TARGET_TRIPLE}"
info "Version:     v${VERSION}"
if [[ -n "$FROM_DIR" ]]; then
  info "Source dir:  ${FROM_DIR}"
else
  info "Binary URL:  ${BIN_URL}"
  info "Signature:   ${SIG_URL}"
fi
if ((${#ACTIVE_RELEASE_PUBLIC_KEYS[@]} == 1)); then
  info "Public key:  ${ACTIVE_RELEASE_PUBLIC_KEYS[0]}"
else
  info "Public keys: ${ACTIVE_RELEASE_PUBLIC_KEYS[*]}"
fi
info "Destination: ${DEST_PATH}"
if [[ -n "$MACOS_SYMLINK_PATH" ]]; then
  if [[ -d "$SYMLINK_DIR" && -w "$SYMLINK_DIR" ]]; then
    info "Symlink:     ${MACOS_SYMLINK_PATH} -> ${DEST_PATH}"
  else
    info "Symlink:     skipped (${SYMLINK_DIR} not present or not writable)"
  fi
fi

if ((DRY_RUN)); then
  printf '\n%sDry run complete (no files downloaded or modified).%s\n' "$D" "$N"
  exit 0
fi

BIN_TMP="${TMP_DIR}/${ASSET_NAME}"
SIG_TMP="${TMP_DIR}/${ASSET_NAME}.minisig"

if [[ -n "$FROM_DIR" ]]; then
  SRC_BIN="${FROM_DIR%/}/${ASSET_NAME}"
  SRC_SIG="${SRC_BIN}.minisig"
  [[ -f "$SRC_BIN" ]] || die "Binary not found at ${SRC_BIN}." "Build it with deploy/release-node.sh."
  [[ -f "$SRC_SIG" ]] || die "Signature not found at ${SRC_SIG}." "Every release artifact requires a .minisig file."
  cp -- "$SRC_BIN" "$BIN_TMP"
  cp -- "$SRC_SIG" "$SIG_TMP"
else
  have curl || die "curl is required to download release artifacts." "Install curl and re-run."
  info "Downloading ${ASSET_NAME} from controller..."
  curl_controller "$CURL_CFG" -o "$BIN_TMP" "$BIN_URL" ||
    die "Failed to download ${BIN_URL}." \
      "Verify that v${VERSION} (${TARGET_TRIPLE}) is uploaded via Admin -> Nodes -> Updates or 'labd node release import'."

  info "Downloading ${ASSET_NAME}.minisig from controller..."
  curl_controller "$CURL_CFG" -o "$SIG_TMP" "$SIG_URL" ||
    die "Failed to download ${SIG_URL}." "Every hosted release must include a .minisig signature."
fi

verify_release "$BIN_TMP" "$SIG_TMP" "$VERSION" "$TARGET_TRIPLE" "$ASSET_NAME"

# Atomic same-directory install into INSTALL_DIR.
if [[ ! -d "$INSTALL_DIR" ]]; then
  if ! mkdir -p -- "$INSTALL_DIR" 2>/dev/null; then
    if [[ $EUID -ne 0 ]]; then
      die "Destination directory '${INSTALL_DIR}' does not exist and cannot be created without root." \
        "Run with sudo, or pass --install-dir to a writable directory."
    else
      die "Failed to create destination directory '${INSTALL_DIR}'." \
        "Verify the path and parent permissions."
    fi
  fi
fi

if [[ ! -w "$INSTALL_DIR" ]]; then
  die "Cannot write to '${INSTALL_DIR}'." \
    "Re-run with sudo, or pass --install-dir to a writable directory."
fi

STAGE_BIN="$(mktemp "${INSTALL_DIR%/}/.lab-node.XXXXXX")"
cp -- "$BIN_TMP" "$STAGE_BIN"
chmod 0755 "$STAGE_BIN"
mv -f -- "$STAGE_BIN" "$DEST_PATH"
STAGE_BIN=""
ok "Installed ${DEST_PATH}"

if [[ -n "$MACOS_SYMLINK_PATH" ]]; then
  maybe_link_macos_bin "$DEST_PATH" "$MACOS_SYMLINK_PATH"
fi

if "$DEST_PATH" --version >/dev/null 2>&1; then
  ok "Verified binary: $("$DEST_PATH" --version)"
fi

printf '\n%sNext step — enroll this worker node:%s\n' "$B" "$N"
info "1. Mint a one-time join token in the Testlab Web UI (Admin -> Nodes -> Add Node)."
info "2. Enroll this host (token read from stdin so it never appears in ps/history):"
if [[ "$HOST_OS" == "Linux" ]]; then
  info "     printf '%s\\n' 'labjoin_...' | sudo ${DEST_PATH} join ${SERVER_URL} --token-stdin"
else
  info "     printf '%s\\n' 'labjoin_...' | ${DEST_PATH} join ${SERVER_URL} --token-stdin"
  case ":${PATH:-}:" in
    *":${INSTALL_DIR%/}:"*) ;;
    *)
      if [[ -z "$MACOS_SYMLINK_PATH" || ! -L "$MACOS_SYMLINK_PATH" || ":${PATH:-}:" != *":${SYMLINK_DIR}:"* ]]; then
        info "   (Optional: add ${INSTALL_DIR%/} to your PATH so 'lab-node' can be run directly.)"
      fi
      ;;
  esac
fi
info "   (Pass --name <node-name> to set a custom display name, or --ca-cert <path> for private CAs.)"
