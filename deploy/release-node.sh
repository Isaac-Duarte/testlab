#!/usr/bin/env bash
# Build, codesign (macOS), Minisign-sign, and verify a local `lab-node` release artifact
# without requiring GitHub Actions CI.
#
# Typical workflow:
#   1. One-time key generation (stored outside the git repository, mode 0600):
#        deploy/release-node.sh --init-key
#      Then paste the printed public key into `crates/lab-node-bin/src/upgrade.rs`
#      and `deploy/install-node.sh`.
#   2. Build & sign for the current host (Linux x86_64/aarch64 or Apple Silicon macOS):
#        deploy/release-node.sh
#   3. Optionally stage atomically into a local `labd` releases directory:
#        deploy/release-node.sh --copy-to /var/lib/testlab/releases
#   4. Or upload manually to GitHub Releases via `gh`:
#        deploy/release-node.sh --gh-release
set -Eeuo pipefail

readonly README_EXAMPLE_KEY="RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3"

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
REPO_ROOT="$(cd -- "${SCRIPT_DIR}/.." && pwd -P)"

usage() {
  cat <<'EOF'
Usage: deploy/release-node.sh [options]

Build (or ingest a prebuilt) `lab-node` worker binary, codesign on macOS, sign with
Minisign pre-hashed Ed25519, immediately verify the signature, and emit release
artifacts (`lab-node-v<ver>-<triple>`, `.minisig`, `SHA256SUMS`).

Modes:
  --init-key                  Generate a new Minisign release signing keypair outside
                              the git repository (default: ~/.config/testlab/release.key)
                              and print the public key snippets for upgrade.rs and
                              deploy/install-node.sh.

Build & Input Options:
  --version VERSION           Release semver (e.g. 0.2.0 or v0.2.0). Defaults to
                              [workspace.package].version from Cargo.toml.
  --target TRIPLE             Target triple:
                                x86_64-unknown-linux-gnu
                                aarch64-unknown-linux-gnu
                                aarch64-apple-darwin
                              Defaults to the current host triple.
  --binary PATH               Use an existing prebuilt/cross-built `lab-node` binary
                              instead of running `cargo build --release`.

Signing & Key Options:
  --key PATH                  Minisign secret key path (or set TESTLAB_RELEASE_KEY).
                              Default: ${XDG_CONFIG_HOME:-~/.config}/testlab/release.key
  --pub-file PATH             Minisign public key file (default: <key>.pub).
  --pub-key BASE64            Explicit Minisign public key base64 line (overrides --pub-file).
  --no-password               With --init-key: create an unencrypted keypair (`minisign -W`).
                              When signing: pass </dev/null (non-interactive unencrypted key).
  --sign-identity ID          macOS codesign identity (or set APPLE_SIGNING_IDENTITY).
                              Default: "-" (ad-hoc signing).
  --force                     With --init-key: allow overwriting an existing keypair.

Output & Delivery Options:
  --out-dir DIR               Output directory (default: ./dist/releases/v<ver>).
  --copy-to DIR               Atomically copy signed artifacts into a local `labd`
                              releases directory (appends /v<ver> if not already present)
                              and update its SHA256SUMS.
  --gh-release                Upload/create the GitHub Release v<ver> via `gh` CLI
                              (requires embedded keys in upgrade.rs and install-node.sh
                              to match the signing public key).
  --draft                     With --gh-release: create the GitHub Release as a draft.
  --prerelease                With --gh-release: mark the GitHub Release as a pre-release.
  --dry-run                   Print resolved inputs, paths, and actions without modifying
                              anything.
  -h, --help                  Show this help.

Environment:
  TESTLAB_RELEASE_KEY         Default Minisign secret key path when --key is omitted.
  MINISIGN_PASSWORD           Optional passphrase piped to `minisign -S` when signing.
  APPLE_SIGNING_IDENTITY      Default macOS codesign identity when --sign-identity is omitted.
EOF
}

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

declare -a CLEANUP_PATHS=()
cleanup() {
  local p
  if ((${#CLEANUP_PATHS[@]} > 0)); then
    for p in "${CLEANUP_PATHS[@]}"; do
      if [[ -n "$p" && -e "$p" ]]; then
        rm -rf -- "$p"
      fi
    done
  fi
}
trap cleanup EXIT

INIT_KEY=0
VERSION=""
TARGET_TRIPLE=""
BINARY_PATH=""
KEY_FILE="${TESTLAB_RELEASE_KEY:-}"
PUB_FILE=""
PUB_KEY=""
NO_PASSWORD=0
SIGN_IDENTITY="${APPLE_SIGNING_IDENTITY:--}"
FORCE=0
OUT_DIR=""
COPY_TO=""
GH_RELEASE=0
GH_DRAFT=0
GH_PRERELEASE=0
DRY_RUN=0

while (($#)); do
  case "$1" in
    --init-key)
      INIT_KEY=1
      ;;
    --version)
      VERSION="${2:?--version requires a semver value}"
      shift
      ;;
    --target)
      TARGET_TRIPLE="${2:?--target requires a target triple}"
      shift
      ;;
    --binary)
      BINARY_PATH="${2:?--binary requires a file path}"
      shift
      ;;
    --key)
      KEY_FILE="${2:?--key requires a file path}"
      shift
      ;;
    --pub-file)
      PUB_FILE="${2:?--pub-file requires a file path}"
      shift
      ;;
    --pub-key)
      PUB_KEY="${2:?--pub-key requires a base64 public key}"
      shift
      ;;
    --no-password)
      NO_PASSWORD=1
      ;;
    --sign-identity)
      SIGN_IDENTITY="${2:?--sign-identity requires a signing identity}"
      shift
      ;;
    --force)
      FORCE=1
      ;;
    --out-dir)
      OUT_DIR="${2:?--out-dir requires a directory path}"
      shift
      ;;
    --copy-to)
      COPY_TO="${2:?--copy-to requires a directory path}"
      shift
      ;;
    --gh-release)
      GH_RELEASE=1
      ;;
    --draft)
      GH_DRAFT=1
      ;;
    --prerelease)
      GH_PRERELEASE=1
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

detect_host_triple() {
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
        "Run on Apple Silicon macOS or pass --target <triple> with --binary <path>."
      ;;
    *)
      die "Unsupported host platform: ${os}/${arch}." \
        "Pass --target <triple> (and --binary <path> if cross-built)."
      ;;
  esac
}

validate_target_triple() {
  case "$1" in
    x86_64-unknown-linux-gnu | aarch64-unknown-linux-gnu | aarch64-apple-darwin)
      return 0
      ;;
    *)
      die "Unsupported target triple '${1}'." \
        "Use x86_64-unknown-linux-gnu, aarch64-unknown-linux-gnu, or aarch64-apple-darwin."
      ;;
  esac
}

validate_version() {
  local ver="${1#v}"
  if [[ ! "$ver" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]; then
    die "Invalid release version '${1}' (expected semver like 0.2.0 or 0.2.0-rc.1)." \
      "Pass --version <semver>."
  fi
  printf '%s' "$ver"
}

read_workspace_version() {
  local cargo_toml="${REPO_ROOT}/Cargo.toml"
  local ver
  [[ -f "$cargo_toml" ]] || die "Cargo.toml not found at ${cargo_toml}." "Pass --version <semver> explicitly."
  ver="$(awk '
    /^\[workspace\.package\]/ { in_sec = 1; next }
    /^\[/ { in_sec = 0 }
    in_sec && /^[[:space:]]*version[[:space:]]*=/ {
      gsub(/^[[:space:]]*version[[:space:]]*=[[:space:]]*"/, "")
      gsub(/".*$/, "")
      print
      exit
    }
  ' "$cargo_toml")"
  if [[ -z "$ver" ]]; then
    die "Could not parse [workspace.package].version from ${cargo_toml}." \
      "Pass --version <semver> explicitly."
  fi
  validate_version "$ver"
}

default_key_file() {
  local config_base
  if [[ -n "${XDG_CONFIG_HOME:-}" ]]; then
    config_base="${XDG_CONFIG_HOME%/}"
  elif [[ -n "${HOME:-}" ]]; then
    config_base="${HOME%/}/.config"
  else
    die "Neither XDG_CONFIG_HOME nor HOME is set; cannot determine default key path." \
      "Pass --key <path> outside the git repository."
  fi
  printf '%s/testlab/release.key' "$config_base"
}

require_minisign() {
  if have minisign; then
    return 0
  fi
  die "minisign is not installed." \
    "Install minisign (macOS: brew install minisign; Debian/Ubuntu: sudo apt install minisign; Arch: sudo pacman -S minisign; Fedora: sudo dnf install minisign)."
}

resolve_abs_path() {
  local p="$1"
  local dir base existing_dir
  if [[ "$p" != /* ]]; then
    p="${PWD}/${p}"
  fi
  dir="$(dirname -- "$p")"
  base="$(basename -- "$p")"
  # Walk up until we find an existing ancestor so symlinks are resolved portably.
  existing_dir="$dir"
  local tail=""
  while [[ ! -d "$existing_dir" && "$existing_dir" != "/" ]]; do
    tail="/$(basename -- "$existing_dir")${tail}"
    existing_dir="$(dirname -- "$existing_dir")"
  done
  existing_dir="$(cd -- "$existing_dir" && pwd -P)"
  printf '%s%s/%s' "${existing_dir%/}" "$tail" "$base"
}

assert_outside_git_repo() {
  local candidate="$1"
  local abs_candidate abs_repo
  abs_candidate="$(resolve_abs_path "$candidate")"
  abs_repo="$REPO_ROOT"
  if have git && git -C "$REPO_ROOT" rev-parse --show-toplevel >/dev/null 2>&1; then
    abs_repo="$(git -C "$REPO_ROOT" rev-parse --show-toplevel)"
    abs_repo="$(cd -- "$abs_repo" && pwd -P)"
  fi
  if [[ "$abs_candidate" == "$abs_repo" || "$abs_candidate" == "${abs_repo}/"* ]]; then
    die "Refusing to store a private signing key inside the git repository (${abs_candidate})." \
      "Use the default path (~/.config/testlab/release.key) or pass --key <path> outside ${abs_repo}."
  fi
}

extract_pubkey_from_file() {
  local pub_file="$1"
  local line
  [[ -f "$pub_file" ]] || die "Minisign public key file not found: ${pub_file}." \
    "Pass --pub-file <path> or --pub-key <base64>."
  line="$(sed -n '2p' "$pub_file" | tr -d '\r\n ')"
  if [[ -z "$line" ]]; then
    die "Could not read base64 public key from line 2 of ${pub_file}." \
      "Ensure ${pub_file} is a valid minisign .pub file."
  fi
  printf '%s' "$line"
}

compute_sha256_file() {
  local file="$1"
  if have sha256sum; then
    sha256sum -- "$file" | awk '{print tolower($1)}'
  elif have shasum; then
    shasum -a 256 -- "$file" | awk '{print tolower($1)}'
  else
    die "Neither sha256sum nor shasum is installed." "Install coreutils (Linux) or use macOS shasum."
  fi
}

write_sha256sums() {
  local dir="$1" ver="$2"
  local -a bins=()
  local f digest tmp_sums
  while IFS= read -r f; do
    [[ -n "$f" ]] || continue
    bins+=("$f")
  done < <(
    cd -- "$dir" || exit 1
    find . -maxdepth 1 -type f -name "lab-node-v${ver}-*" ! -name '*.minisig' | sed 's|^\./||' | LC_ALL=C sort
  )
  if ((${#bins[@]} == 0)); then
    die "No release binaries found in ${dir} to hash into SHA256SUMS."
  fi
  tmp_sums="$(mktemp "${dir%/}/.SHA256SUMS.XXXXXX")"
  CLEANUP_PATHS+=("$tmp_sums")
  : > "$tmp_sums"
  for f in "${bins[@]}"; do
    digest="$(compute_sha256_file "${dir%/}/${f}")"
    printf '%s  %s\n' "$digest" "$f" >> "$tmp_sums"
  done
  chmod 0644 "$tmp_sums"
  mv -f -- "$tmp_sums" "${dir%/}/SHA256SUMS"
}

atomic_copy_file() {
  local src="$1" dest="$2" mode="$3"
  local dest_dir tmp_dest
  dest_dir="$(dirname -- "$dest")"
  tmp_dest="$(mktemp "${dest_dir%/}/.release-copy.XXXXXX")"
  CLEANUP_PATHS+=("$tmp_dest")
  cp -- "$src" "$tmp_dest"
  chmod "$mode" "$tmp_dest"
  mv -f -- "$tmp_dest" "$dest"
}

verify_trusted_comment() {
  local sig_file="$1" expected_ver="$2" expected_triple="$3" expected_file="$4"
  local tc_line tok key val got_ts="" got_ver="" got_target="" got_file=""
  local -a tokens=()

  tc_line="$(sed -n '3p' "$sig_file" | tr -d '\r')"
  if [[ "$tc_line" != "trusted comment:"* ]]; then
    die "Generated .minisig is missing a signed trusted comment line: ${sig_file}."
  fi
  tc_line="${tc_line#trusted comment:}"
  IFS=$' \t' read -r -a tokens <<<"$tc_line"
  if ((${#tokens[@]} > 0)); then
    for tok in "${tokens[@]}"; do
      if [[ "$tok" == *:* ]]; then
        key="${tok%%:*}"
        val="${tok#*:}"
        case "$key" in
          timestamp) got_ts="$val" ;;
          version) got_ver="${val#v}" ;;
          target) got_target="$val" ;;
          file) got_file="$val" ;;
        esac
      fi
    done
  fi

  if [[ ! "$got_ts" =~ ^[0-9]+$ ]]; then
    die "Signed trusted comment timestamp is invalid: '${got_ts}'."
  fi
  if [[ "$got_ver" != "$expected_ver" ]]; then
    die "Signed trusted comment version mismatch: expected '${expected_ver}', got '${got_ver}'."
  fi
  if [[ "$got_target" != "$expected_triple" ]]; then
    die "Signed trusted comment target mismatch: expected '${expected_triple}', got '${got_target}'."
  fi
  if [[ "$got_file" != "$expected_file" ]]; then
    die "Signed trusted comment filename mismatch: expected '${expected_file}', got '${got_file}'."
  fi
}

check_embedded_key_parity() {
  local signing_pk="$1" strict="$2"
  local upgrade_rs="${REPO_ROOT}/crates/lab-node-bin/src/upgrade.rs"
  local install_sh="${REPO_ROOT}/deploy/install-node.sh"

  if [[ "$signing_pk" == "$README_EXAMPLE_KEY" ]]; then
    die "Refusing to sign with the jedisct1/minisign README example key (${README_EXAMPLE_KEY})." \
      "Run '$0 --init-key' to generate a real Testlab release signing keypair."
  fi

  if [[ ! -f "$upgrade_rs" || ! -f "$install_sh" ]]; then
    return 0
  fi

  local missing=0
  if grep -qF -- "$README_EXAMPLE_KEY" "$upgrade_rs" || grep -qF -- "$README_EXAMPLE_KEY" "$install_sh"; then
    if ((strict)); then
      die "upgrade.rs or deploy/install-node.sh still contains the README example key (${README_EXAMPLE_KEY})." \
        "Replace it with '${signing_pk}' in both files before publishing."
    else
      warn "crates/lab-node-bin/src/upgrade.rs or deploy/install-node.sh still contains the README example key."
      missing=1
    fi
  fi

  if ! grep -qF -- "$signing_pk" "$upgrade_rs"; then
    if ((strict)); then
      die "Signing public key '${signing_pk}' is not embedded in crates/lab-node-bin/src/upgrade.rs." \
        "Add '${signing_pk}' to EMBEDDED_RELEASE_PUBLIC_KEYS and rebuild before publishing."
    else
      warn "Signing public key is not yet embedded in crates/lab-node-bin/src/upgrade.rs."
      missing=1
    fi
  fi

  if ! grep -qF -- "$signing_pk" "$install_sh"; then
    if ((strict)); then
      die "Signing public key '${signing_pk}' is not embedded in deploy/install-node.sh." \
        "Add '${signing_pk}' to RELEASE_PUBLIC_KEYS before publishing."
    else
      warn "Signing public key is not yet embedded in deploy/install-node.sh."
      missing=1
    fi
  fi

  if ((missing)); then
    info "Update EMBEDDED_RELEASE_PUBLIC_KEYS (upgrade.rs) and RELEASE_PUBLIC_KEYS (install-node.sh) with:"
    info "  \"${signing_pk}\""
  else
    ok "Signing public key matches embedded keys in upgrade.rs and deploy/install-node.sh"
  fi
}

run_init_key() {
  if [[ -z "$KEY_FILE" ]]; then
    KEY_FILE="$(default_key_file)"
  fi
  if [[ -z "$PUB_FILE" ]]; then
    PUB_FILE="${KEY_FILE}.pub"
  fi

  assert_outside_git_repo "$KEY_FILE"
  assert_outside_git_repo "$PUB_FILE"

  printf '%sTestlab Minisign release key initialization%s\n' "$B" "$N"
  info "Secret key: ${KEY_FILE} (mode 0600)"
  info "Public key: ${PUB_FILE} (mode 0644)"

  if ((DRY_RUN)); then
    printf '\n%sDry run complete (no key generated).%s\n' "$D" "$N"
    exit 0
  fi

  require_minisign

  if [[ -e "$KEY_FILE" || -e "$PUB_FILE" ]] && ((!FORCE)); then
    die "Key file already exists (${KEY_FILE} or ${PUB_FILE})." \
      "Keep your existing key, pass a different --key <path>, or pass --force to overwrite."
  fi

  local key_dir pub_dir
  key_dir="$(dirname -- "$KEY_FILE")"
  pub_dir="$(dirname -- "$PUB_FILE")"
  mkdir -p -- "$key_dir" "$pub_dir"
  chmod 0700 "$key_dir"

  local -a gen_args=(-G)
  if (minisign -h 2>&1 || true) | grep -q -- '-E '; then
    # minisign 2.x defaults to SLH-DSA; -E selects Ed25519 compatible with minisign-verify 0.3.
    gen_args+=(-E)
  fi
  gen_args+=(-p "$PUB_FILE" -s "$KEY_FILE")
  if ((FORCE)); then
    gen_args+=(-f)
  fi
  if ((NO_PASSWORD)); then
    gen_args+=(-W)
  fi

  (
    umask 077
    minisign "${gen_args[@]}"
  )
  chmod 0600 "$KEY_FILE"
  chmod 0644 "$PUB_FILE"

  local pk
  pk="$(extract_pubkey_from_file "$PUB_FILE")"

  ok "Generated Minisign release signing keypair"
  printf '\n%sPublic key (embed in both files below):%s\n' "$B" "$N"
  printf '  %s\n' "$pk"
  printf '\n%s1. crates/lab-node-bin/src/upgrade.rs:%s\n' "$B" "$N"
  cat <<EOF
  pub const EMBEDDED_RELEASE_PUBLIC_KEYS: &[&str] = &[
      "${pk}",
  ];
EOF
  printf '\n%s2. deploy/install-node.sh:%s\n' "$B" "$N"
  cat <<EOF
  readonly -a RELEASE_PUBLIC_KEYS=(
    "${pk}"
  )
EOF
  printf '\n%sSecurity reminder:%s\n' "$B" "$N"
  info "Back up ${KEY_FILE} securely offline and never commit it to git."
}

# --- Main ---
if ((INIT_KEY)); then
  run_init_key
  exit 0
fi

HOST_OS="$(uname -s)"
HOST_TRIPLE=""

if [[ -z "$TARGET_TRIPLE" ]]; then
  HOST_TRIPLE="$(detect_host_triple)"
  TARGET_TRIPLE="$HOST_TRIPLE"
else
  validate_target_triple "$TARGET_TRIPLE"
  HOST_TRIPLE="$(detect_host_triple 2>/dev/null || true)"
fi

if [[ -z "$VERSION" ]]; then
  VERSION="$(read_workspace_version)"
else
  VERSION="$(validate_version "$VERSION")"
fi

if [[ -z "$KEY_FILE" ]]; then
  KEY_FILE="$(default_key_file)"
fi
if [[ -z "$PUB_FILE" ]]; then
  PUB_FILE="${KEY_FILE}.pub"
fi
if [[ -z "$OUT_DIR" ]]; then
  OUT_DIR="${REPO_ROOT}/dist/releases/v${VERSION}"
fi

ASSET_NAME="lab-node-v${VERSION}-${TARGET_TRIPLE}"
OUT_BIN="${OUT_DIR%/}/${ASSET_NAME}"
OUT_SIG="${OUT_BIN}.minisig"

COPY_DEST=""
if [[ -n "$COPY_TO" ]]; then
  COPY_DEST="${COPY_TO%/}"
  if [[ "$(basename -- "$COPY_DEST")" != "v${VERSION}" ]]; then
    COPY_DEST="${COPY_DEST}/v${VERSION}"
  fi
fi

printf '%sTestlab local worker release builder (lab-node)%s\n' "$B" "$N"
info "Version:     v${VERSION}"
info "Target:      ${TARGET_TRIPLE}"
if [[ -n "$BINARY_PATH" ]]; then
  info "Source bin:  ${BINARY_PATH} (prebuilt)"
elif [[ "$TARGET_TRIPLE" == "$HOST_TRIPLE" ]]; then
  info "Build:       cargo build --release --locked -p lab-node-bin --bin lab-node"
else
  info "Build:       cargo build --release --locked --target ${TARGET_TRIPLE} -p lab-node-bin --bin lab-node"
fi
if [[ "$TARGET_TRIPLE" == "aarch64-apple-darwin" ]]; then
  info "macOS sign:  codesign --sign '${SIGN_IDENTITY}' (before Minisign)"
fi
info "Secret key:  ${KEY_FILE}"
info "Output bin:  ${OUT_BIN}"
info "Output sig:  ${OUT_SIG}"
info "Checksums:   ${OUT_DIR%/}/SHA256SUMS"
if [[ -n "$COPY_DEST" ]]; then
  info "Copy to:     ${COPY_DEST}"
fi
if ((GH_RELEASE)); then
  info "GitHub rel:  v${VERSION} (via gh CLI)"
fi

if ((DRY_RUN)); then
  printf '\n%sDry run complete (no files built, signed, or modified).%s\n' "$D" "$N"
  exit 0
fi

require_minisign
[[ -f "$KEY_FILE" ]] || die "Minisign secret key not found: ${KEY_FILE}." \
  "Generate one outside the repo with '$0 --init-key' or pass --key <path>."

if [[ -z "$PUB_KEY" ]]; then
  PUB_KEY="$(extract_pubkey_from_file "$PUB_FILE")"
fi

check_embedded_key_parity "$PUB_KEY" "$GH_RELEASE"

# Step 1: Build or ingest the binary.
BUILT_BIN=""
if [[ -n "$BINARY_PATH" ]]; then
  [[ -f "$BINARY_PATH" ]] || die "Prebuilt binary not found: ${BINARY_PATH}." "Check --binary <path>."
  [[ -s "$BINARY_PATH" ]] || die "Prebuilt binary is empty: ${BINARY_PATH}."
  BUILT_BIN="$BINARY_PATH"
else
  have cargo || die "cargo is required to build lab-node." "Install Rust toolchain or pass --binary <path>."
  info "Building lab-node (${TARGET_TRIPLE})..."
  local_target_dir="${CARGO_TARGET_DIR:-${REPO_ROOT}/target}"
  if [[ "$TARGET_TRIPLE" == "$HOST_TRIPLE" ]]; then
    (cd -- "$REPO_ROOT" && cargo build --release --locked -p lab-node-bin --bin lab-node)
    BUILT_BIN="${local_target_dir%/}/release/lab-node"
  else
    (cd -- "$REPO_ROOT" && cargo build --release --locked --target "$TARGET_TRIPLE" -p lab-node-bin --bin lab-node)
    BUILT_BIN="${local_target_dir%/}/${TARGET_TRIPLE}/release/lab-node"
  fi
  [[ -f "$BUILT_BIN" ]] || die "Expected built binary not found at ${BUILT_BIN}."
  ok "Built ${BUILT_BIN}"
fi

# Step 2: Stage binary into OUT_DIR atomically.
mkdir -p -- "$OUT_DIR"
STAGE_BIN="$(mktemp "${OUT_DIR%/}/.${ASSET_NAME}.XXXXXX")"
CLEANUP_PATHS+=("$STAGE_BIN")
cp -- "$BUILT_BIN" "$STAGE_BIN"
chmod 0755 "$STAGE_BIN"

# Smoke-check --version on native host builds.
if [[ -z "$BINARY_PATH" && "$TARGET_TRIPLE" == "$HOST_TRIPLE" ]]; then
  VER_OUT="$("$STAGE_BIN" --version 2>/dev/null || true)"
  if [[ "$VER_OUT" != *"$VERSION"* ]]; then
    die "Built binary reported '${VER_OUT}', which does not contain expected version '${VERSION}'." \
      "Update Cargo.toml [workspace.package].version or pass matching --version."
  fi
  ok "Binary version check passed: ${VER_OUT}"
fi

# Step 3: On macOS (aarch64-apple-darwin), codesign BEFORE Minisign signing.
if [[ "$TARGET_TRIPLE" == "aarch64-apple-darwin" ]]; then
  if [[ "$HOST_OS" == "Darwin" ]] && have codesign; then
    info "Running macOS codesign (--sign '${SIGN_IDENTITY}') before Minisign..."
    if [[ "$SIGN_IDENTITY" == "-" ]]; then
      codesign --force --sign - "$STAGE_BIN"
    else
      codesign --force --options runtime --timestamp --sign "$SIGN_IDENTITY" "$STAGE_BIN"
    fi
    codesign --verify --strict "$STAGE_BIN"
    ok "macOS codesign verified (${ASSET_NAME})"
  else
    warn "Target is aarch64-apple-darwin on ${HOST_OS}: skipping codesign. Ensure the binary was already codesigned on macOS before Minisign signing."
  fi
fi

mv -f -- "$STAGE_BIN" "$OUT_BIN"
ok "Staged ${OUT_BIN}"

# Step 4: Sign with Minisign pre-hashed Ed25519 and exact trusted comment.
# minisign 2.x defaults to pre-hashed Ed25519 and removed -H from -S; older 0.9-0.12 accepts -S -H.
SIGN_TS="$(date -u +%s)"
TRUSTED_COMMENT="$(printf 'timestamp:%s\tversion:%s\ttarget:%s\tfile:%s' "$SIGN_TS" "$VERSION" "$TARGET_TRIPLE" "$ASSET_NAME")"
UNTRUSTED_COMMENT="signature from Testlab release signing key"

STAGE_SIG="$(mktemp "${OUT_DIR%/}/.${ASSET_NAME}.minisig.XXXXXX")"
CLEANUP_PATHS+=("$STAGE_SIG")

declare -a SIGN_ARGS=(-S)
if ! (minisign -h 2>&1 || true) | grep -q -- '-E '; then
  SIGN_ARGS+=(-H)
fi
SIGN_ARGS+=(-s "$KEY_FILE" -m "$OUT_BIN" -x "$STAGE_SIG" -t "$TRUSTED_COMMENT" -c "$UNTRUSTED_COMMENT")

info "Signing ${ASSET_NAME} with Minisign pre-hashed Ed25519..."
if [[ -n "${MINISIGN_PASSWORD:-}" ]]; then
  printf '%s\n' "$MINISIGN_PASSWORD" | minisign "${SIGN_ARGS[@]}"
elif ((NO_PASSWORD)); then
  minisign "${SIGN_ARGS[@]}" </dev/null
else
  minisign "${SIGN_ARGS[@]}"
fi

chmod 0644 "$STAGE_SIG"
mv -f -- "$STAGE_SIG" "$OUT_SIG"

# Step 5: Immediately verify signature and trusted comment bindings.
info "Verifying ${ASSET_NAME}.minisig against public key..."
if ! minisign -V -P "$PUB_KEY" -m "$OUT_BIN" -x "$OUT_SIG" >/dev/null 2>&1; then
  rm -f -- "$OUT_SIG"
  die "minisign -V verification FAILED for ${OUT_BIN} against public key ${PUB_KEY}." \
    "Ensure ${KEY_FILE} and ${PUB_FILE} (or --pub-key) belong to the same keypair."
fi
verify_trusted_comment "$OUT_SIG" "$VERSION" "$TARGET_TRIPLE" "$ASSET_NAME"

if have python3; then
  python3 - "$OUT_SIG" <<'PY'
import base64
import sys
from pathlib import Path

sig_path = Path(sys.argv[1])
lines = [line.rstrip("\r\n") for line in sig_path.read_text(encoding="utf-8").splitlines()]
if len(lines) < 4:
    sys.exit(f"Invalid .minisig format in {sig_path}")
sig_raw = base64.b64decode(lines[1], validate=True)
if sig_raw[:2] != b"ED":
    sys.exit(f"Expected pre-hashed Ed25519 signature ('ED'), got {sig_raw[:2]!r}")
PY
fi
ok "Verified Minisign pre-hashed Ed25519 signature and trusted comment (${ASSET_NAME}.minisig)"

# Step 6: Generate/update SHA256SUMS in OUT_DIR.
write_sha256sums "$OUT_DIR" "$VERSION"
ok "Wrote ${OUT_DIR%/}/SHA256SUMS"

# Step 7 (optional): Atomic copy into a local labd releases directory.
if [[ -n "$COPY_DEST" ]]; then
  mkdir -p -- "$COPY_DEST"
  atomic_copy_file "$OUT_BIN" "${COPY_DEST}/${ASSET_NAME}" 0755
  atomic_copy_file "$OUT_SIG" "${COPY_DEST}/${ASSET_NAME}.minisig" 0644
  write_sha256sums "$COPY_DEST" "$VERSION"
  ok "Copied release artifacts atomically to ${COPY_DEST}"
fi

# Step 8 (optional): Upload/create GitHub Release manually via gh CLI.
if ((GH_RELEASE)); then
  have gh || die "gh CLI is required for --gh-release." "Install GitHub CLI (https://cli.github.com/) and authenticate with 'gh auth login'."
  TAG="v${VERSION}"
  if gh release view "$TAG" >/dev/null 2>&1; then
    info "Release ${TAG} exists; uploading assets with --clobber..."
    gh release upload "$TAG" "$OUT_BIN" "$OUT_SIG" "${OUT_DIR%/}/SHA256SUMS" --clobber
  else
    declare -a GH_ARGS=(
      "$TAG"
      "$OUT_BIN"
      "$OUT_SIG"
      "${OUT_DIR%/}/SHA256SUMS"
      --title "Testlab ${TAG}"
      --generate-notes
    )
    if ((GH_DRAFT)); then
      GH_ARGS+=(--draft)
    fi
    if ((GH_PRERELEASE)) || [[ "$VERSION" == *-* ]]; then
      GH_ARGS+=(--prerelease)
    fi
    gh release create "${GH_ARGS[@]}"
  fi
  ok "Published release assets to GitHub Release ${TAG}"
fi

printf '\n%sRelease artifacts ready:%s\n' "$B" "$N"
info "${OUT_BIN}"
info "${OUT_SIG}"
info "${OUT_DIR%/}/SHA256SUMS"
