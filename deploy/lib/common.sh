#!/usr/bin/env bash
# Shared logging, temp-path cleanup, and SHA-256 helpers for repo-local deploy scripts
# (`deploy/backup.sh`, `deploy/release-node.sh`).
# Note: `deploy/install-node.sh` is embedded/served standalone by `labd` and does not source this file.

if [[ -t 1 ]]; then
  # shellcheck disable=SC2034
  B=$'\e[1m' G=$'\e[32m' Y=$'\e[33m' R=$'\e[31m' D=$'\e[2m' N=$'\e[0m'
else
  # shellcheck disable=SC2034
  B="" G="" Y="" R="" D="" N=""
fi

info() { printf '  %s\n' "$*"; }
ok() { printf '  %s✔%s %s\n' "$G" "$N" "$*"; }
warn() { printf '  %s▲ %s%s\n' "$Y" "$*" "$N" >&2; }
die() {
  printf '\n%s✘ %s%s\n' "$R" "$1" "$N" >&2
  if [[ -n "${2:-}" ]]; then printf '  Fix: %s\n' "$2" >&2; fi
  exit 1
}
have() { command -v "$1" >/dev/null 2>&1; }

declare -a CLEANUP_PATHS=()
register_tmp() { CLEANUP_PATHS+=("$1"); }
cleanup() {
  local p
  for p in "${CLEANUP_PATHS[@]+"${CLEANUP_PATHS[@]}"}"; do
    if [[ -n "$p" && -e "$p" ]]; then rm -rf -- "$p"; fi
  done
}
trap cleanup EXIT

sha256_file() {
  local file="$1"
  if have sha256sum; then
    sha256sum -- "$file" | awk '{print tolower($1)}'
  elif have shasum; then
    shasum -a 256 -- "$file" | awk '{print tolower($1)}'
  else
    die "Neither 'sha256sum' nor 'shasum' is installed." "Install coreutils (sha256sum) or use macOS shasum."
  fi
}
