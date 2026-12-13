#!/usr/bin/env bash
# Install a cryptographically verified `lab-node` worker binary on Linux (x86_64/aarch64)
# or Apple Silicon macOS (arm64).
#
# Security invariants (DISTRIBUTED-DESIGN.md §7.3 & §8.2):
# - Downloads strictly over HTTPS (TLS 1.2+) from the pinned official release origin.
# - Verifies the `.minisig` Ed25519 signature and signed trusted comment bindings
#   (`version`, `target`, `file`) against the pinned Testlab release public key.
# - Fails closed by default if `minisign` is absent or if signature verification fails.
# - Optional pinned SHA-256 verification (`--allow-sha256-fallback --sha256 <64hex>`) is
#   allowed ONLY when `minisign` is absent and prints a prominent warning; if `minisign`
#   is present and verification fails, this script ALWAYS aborts.
#
# Usage:
#   deploy/install-node.sh --version 0.1.0
#   deploy/install-node.sh --version 0.1.0 --server-url https://testlab.example.com
#   deploy/install-node.sh --dry-run --version 0.1.0
set -Eeuo pipefail

# Pinned official HTTPS release origin and Minisign Ed25519 release signing public keys.
# Must match `OFFICIAL_RELEASE_ORIGIN` and `EMBEDDED_RELEASE_PUBLIC_KEYS` in
# `crates/lab-node-bin/src/upgrade.rs`.
readonly RELEASE_ORIGIN="https://github.com/Isaac-Duarte/testlab/releases/download"
readonly LATEST_API_URL="https://api.github.com/repos/Isaac-Duarte/testlab/releases/latest"
readonly -a RELEASE_PUBLIC_KEYS=(
  "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3"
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

Download, cryptographically verify, and install the Testlab `lab-node` worker binary
for Linux (x86_64, aarch64) or Apple Silicon macOS (arm64).

Options:
  --version VERSION           Release semver to install (e.g. 0.1.0 or v0.1.0).
                              If omitted, resolves the latest release tag from GitHub.
  --install-dir DIR           Destination directory (or set INSTALL_DIR env var).
                              Defaults: /usr/local/bin on Linux,
                              ~/.local/share/lab-node/bin on macOS (with optional
                              ~/.local/bin/lab-node symlink when ~/.local/bin exists
                              and is writable).
  --server-url URL            Controller URL printed in the `lab-node join` next step
                              (default: https://testlab.example.com).
  --allow-sha256-fallback     Permit pinned SHA-256 verification ONLY when `minisign`
                              is not installed (requires --sha256 <64-hex-digest>).
                              Never overrides a failed `minisign` check.
  --sha256 DIGEST             Expected 64-hex SHA-256 digest for --allow-sha256-fallback.
  --dry-run                   Print resolved URLs and steps without downloading or installing.
  -h, --help                  Show this help.

Environment:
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
    die "Invalid release version '${1}' (expected semver like 0.1.0)." \
      "Pass --version <semver>, e.g. --version 0.1.0."
  fi
  printf '%s' "$ver"
}

resolve_latest_version() {
  local json tag
  have curl || die "curl is required to query the latest Testlab release." "Install curl or pass --version <semver>."
  json="$(curl --proto '=https' --tlsv1.2 -fsSL -H 'Accept: application/vnd.github+json' "$LATEST_API_URL")" ||
    die "Failed to query latest release from $LATEST_API_URL." "Pass --version <semver> explicitly."
  tag="$(printf '%s\n' "$json" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
  if [[ -z "$tag" ]]; then
    die "Could not parse tag_name from $LATEST_API_URL." "Pass --version <semver> explicitly."
  fi
  validate_version "$tag"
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
      "Ensure the official release .minisig file was not modified."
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

  Or, if upgrading an existing installation, use lab-node's built-in Ed25519 verifier:
    lab-node upgrade --version ${expected_ver}

  Manual minisign verification command:
    minisign -V -P ${ACTIVE_RELEASE_PUBLIC_KEYS[0]} -m ${expected_file} -x ${expected_file}.minisig

  To verify against an out-of-band pinned SHA-256 digest without minisign (weaker):
    $0 --version ${expected_ver} --allow-sha256-fallback --sha256 <64-hex-sha256>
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

if [[ -z "$VERSION" ]]; then
  if ((DRY_RUN)); then
    VERSION="0.1.0"
    info "--dry-run without --version: previewing with placeholder version ${VERSION}"
  else
    VERSION="$(resolve_latest_version)"
  fi
else
  VERSION="$(validate_version "$VERSION")"
fi

if [[ "$SERVER_URL" != https://* && "$SERVER_URL" != http://127.0.0.1* && "$SERVER_URL" != http://localhost* && "$SERVER_URL" != "http://[::1]"* ]]; then
  warn "--server-url '${SERVER_URL}' does not use https://; lab-node requires https:// for non-loopback controllers unless --insecure-http is passed."
fi
SERVER_URL="${SERVER_URL%/}"

ASSET_NAME="lab-node-v${VERSION}-${TARGET_TRIPLE}"
BIN_URL="${RELEASE_ORIGIN}/v${VERSION}/${ASSET_NAME}"
SIG_URL="${BIN_URL}.minisig"
DEST_PATH="${INSTALL_DIR%/}/lab-node"

printf '%sTestlab worker installer (lab-node)%s\n' "$B" "$N"
info "Target:      ${TARGET_TRIPLE}"
info "Version:     v${VERSION}"
info "Binary URL:  ${BIN_URL}"
info "Signature:   ${SIG_URL}"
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

have curl || die "curl is required to download release artifacts." "Install curl and re-run."

TMP_DIR="$(umask 077 && mktemp -d "${TMPDIR:-/tmp}/lab-node-install.XXXXXX")"
BIN_TMP="${TMP_DIR}/${ASSET_NAME}"
SIG_TMP="${TMP_DIR}/${ASSET_NAME}.minisig"

info "Downloading ${ASSET_NAME}..."
curl --proto '=https' --tlsv1.2 -fsSL -o "$BIN_TMP" "$BIN_URL" ||
  die "Failed to download ${BIN_URL}." "Verify that version v${VERSION} exists at ${RELEASE_ORIGIN}."

info "Downloading ${ASSET_NAME}.minisig..."
curl --proto '=https' --tlsv1.2 -fsSL -o "$SIG_TMP" "$SIG_URL" ||
  die "Failed to download ${SIG_URL}." "Every official release must publish a .minisig signature."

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
    "Re-run with sudo (e.g. sudo $0 --version ${VERSION}), or pass --install-dir to a writable directory."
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
