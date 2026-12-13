#!/usr/bin/env bash
# Back up and verify the Testlab central controller (PostgreSQL 17 + SecretBox key_file
# + optional labd.toml and .env).
#
# Security & recovery invariants:
# - PostgreSQL 17 and `key_file` (32-byte ChaCha20-Poly1305 hex key; see
#   `crates/labd/src/secrets.rs`) MUST be backed up together. Losing `key_file`
#   permanently breaks sealed TOTP enrollments, pack/runbook profile secrets, and
#   stored guest passwords; exposing `key_file` compromises every sealed secret
#   in the database dump.
# - All backup directories are created mode 0700 and all backup files (including
#   `labd_key`, `.env`, and optional `.tar.gz` archives) are created mode 0600
#   under `umask 077`. Encrypt backups before storing them off-host.
# - Staging is atomic: partial dumps are removed on failure and `--retain N`
#   never prunes older backups unless the new backup succeeds and passes `verify`.
#
# Usage:
#   deploy/backup.sh backup [options]
#   deploy/backup.sh verify [options] <backup-dir-or-tar.gz>
#   deploy/backup.sh --help
set -Eeuo pipefail
export LC_ALL=C

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
readonly DEFAULT_COMPOSE_FILE="${SCRIPT_DIR}/compose.yaml"
readonly DEFAULT_COMPOSE_SERVICE="postgres"
readonly DEFAULT_OUT_DIR="./backups"

if [[ -t 1 ]]; then
  B=$'\e[1m' G=$'\e[32m' Y=$'\e[33m' R=$'\e[31m' N=$'\e[0m'
else
  B="" G="" Y="" R="" N=""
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

usage() {
  cat <<'EOF'
Usage:
  deploy/backup.sh backup [options]
  deploy/backup.sh verify [options] <backup-dir-or-tar.gz>
  deploy/backup.sh --help

Subcommands:
  backup    Dump PostgreSQL 17 (`pg_dump --format=custom`), copy `key_file` (mode 0600),
            copy `labd.toml` (if present) and optionally `.env`, write `manifest.sha256`
            inside a timestamped `0700` directory (or `0600` `.tar.gz` with `--archive`),
            self-verify the backup, and optionally prune older local backups (`--retain N`).
  verify    Verify `manifest.sha256`, validate `labd_key` against labd's exact 32-byte
            ChaCha20-Poly1305 hex key format (`crates/labd/src/secrets.rs`), and check
            the PostgreSQL custom dump header (`PGDMP` + `pg_restore --list` when available).

Backup options:
  --out-dir DIR           Destination directory for backups (default: ./backups)
  --compose-file FILE     Docker Compose file (default: deploy/compose.yaml)
  --service NAME          Compose PostgreSQL service name (default: postgres)
  --database-url URL      Dump directly via `pg_dump` using a PostgreSQL URL
                          (defaults to $DATABASE_URL / $LABD_DATABASE_URL if set;
                          otherwise dumps via Docker Compose `postgres` service)
  --pg-user USER          Override PostgreSQL user for Compose `pg_dump`
  --pg-db DB              Override PostgreSQL database name for Compose `pg_dump`
  --key-file FILE         Path to labd SecretBox key file
                          (default: $LABD_KEY_FILE, or deploy/secrets/labd_key in
                          Compose mode, or /etc/labd/key in DATABASE_URL mode)
  --config FILE           Path to labd.toml (auto-copied if present at
                          deploy/labd.toml or /etc/labd/labd.toml)
  --include-env           Also copy `.env` (mode 0600; contains POSTGRES_PASSWORD
                          and optional tokens — encrypt before off-host storage)
  --env-file FILE         Explicit `.env` file path (implies --include-env)
  --archive               Create a mode-0600 `.tar.gz` archive instead of a directory
  --retain N              Keep only the N newest local backups in --out-dir (N >= 1)
  -h, --help              Show this help

Verify options:
  --compose-file FILE     Compose file for fallback `pg_restore --list` inside the
                          `postgres` container if local `pg_restore` is absent
  --service NAME          Compose PostgreSQL service name (default: postgres)
  --require-pg-restore    Fail if `pg_restore` is unavailable for TOC verification
  -h, --help              Show this help

Examples:
  # Docker Compose backup (directory + keep 14 most recent)
  deploy/backup.sh backup --out-dir /var/backups/testlab --retain 14

  # Docker Compose backup as .tar.gz including deploy/.env
  deploy/backup.sh backup --out-dir /var/backups/testlab --include-env --archive --retain 14

  # Bare-metal backup via DATABASE_URL
  DATABASE_URL=postgres://testlab:...@127.0.0.1:5432/testlab \
    deploy/backup.sh backup --key-file /etc/labd/key --out-dir /var/backups/testlab

  # Verify an existing backup directory or .tar.gz archive
  deploy/backup.sh verify /var/backups/testlab/testlab-backup-20260101T020000Z
EOF
}

TMP_PATHS=()
register_tmp() {
  TMP_PATHS+=("$1")
}

cleanup() {
  local p
  for p in "${TMP_PATHS[@]+"${TMP_PATHS[@]}"}"; do
    if [[ -n "$p" && -e "$p" ]]; then
      rm -rf -- "$p"
    fi
  done
}
trap cleanup EXIT

sha256_file() {
  local file="$1"
  if have sha256sum; then
    sha256sum -- "$file" | awk '{print $1}'
  elif have shasum; then
    shasum -a 256 -- "$file" | awk '{print $1}'
  else
    die "Neither 'sha256sum' nor 'shasum' is installed" "Install coreutils (sha256sum) or perl (shasum)."
  fi
}

sha256_check_manifest() {
  local dir="$1"
  if have sha256sum; then
    (
      cd -- "$dir" || exit 1
      sha256sum -c manifest.sha256 >/dev/null
    )
  elif have shasum; then
    (
      cd -- "$dir" || exit 1
      shasum -a 256 -c manifest.sha256 >/dev/null
    )
  else
    die "Neither 'sha256sum' nor 'shasum' is installed" "Install coreutils (sha256sum) or perl (shasum)."
  fi
}

file_mode_octal() {
  local path="$1"
  if stat -c '%a' -- "$path" >/dev/null 2>&1; then
    stat -c '%a' -- "$path"
  elif stat -f '%Lp' -- "$path" >/dev/null 2>&1; then
    stat -f '%Lp' -- "$path"
  else
    printf ''
  fi
}

is_private_mode() {
  local mode="$1"
  [[ "$mode" =~ ^[0-7]*00$ || "$mode" == "0" ]]
}

# Validate `key_file` against the exact format parsed by `crates/labd/src/secrets.rs`:
# `hex::decode(text.trim())` yielding exactly 32 bytes (64 ASCII hexadecimal characters).
validate_key_file() {
  local key_path="$1"
  if [[ ! -f "$key_path" || -L "$key_path" ]]; then
    die "SecretBox key file is missing or not a regular file: $key_path" \
      "Pass --key-file PATH (Compose: deploy/secrets/labd_key, bare metal: /etc/labd/key)."
  fi

  local size nul_count raw trimmed
  size="$(wc -c <"$key_path" | tr -d '[:space:]')"
  if ((size < 64 || size > 256)); then
    die "SecretBox key file has unexpected size (${size} bytes): $key_path" \
      "labd requires a 32-byte key encoded as 64 hex characters (see crates/labd/src/secrets.rs)."
  fi

  nul_count="$(tr -cd '\0' <"$key_path" | wc -c | tr -d '[:space:]')"
  if ((nul_count != 0)); then
    die "SecretBox key file contains binary NUL bytes: $key_path" \
      "labd expects 64 ASCII hex characters (not raw binary bytes); see crates/labd/src/secrets.rs."
  fi

  raw="$(<"$key_path")"
  # Match Rust's `str::trim()`: strip leading and trailing ASCII whitespace only.
  trimmed="${raw#"${raw%%[![:space:]]*}"}"
  trimmed="${trimmed%"${trimmed##*[![:space:]]}"}"

  if [[ ! "$trimmed" =~ ^[0-9a-fA-F]{64}$ ]]; then
    die "SecretBox key file format is invalid: $key_path" \
      "Expected exactly 64 hex characters (32-byte ChaCha20-Poly1305 key, matching crates/labd/src/secrets.rs)."
  fi

  if [[ "$trimmed" =~ ^0{64}$ ]]; then
    warn "SecretBox key file is all zeros — verify this is not a placeholder file."
  fi
}

validate_pg_dump_header() {
  local dump_path="$1"
  if [[ ! -s "$dump_path" ]]; then
    die "PostgreSQL dump is missing or empty: $dump_path"
  fi
  local magic
  magic="$(od -An -tx1 -N5 -- "$dump_path" | tr -d '[:space:]')"
  # ASCII "PGDMP" = 50 47 44 4d 50 (PostgreSQL custom archive format header).
  if [[ "$magic" != "5047444d50" ]]; then
    die "PostgreSQL dump does not have a valid custom-format (PGDMP) header: $dump_path" \
      "Ensure the dump was created with 'pg_dump --format=custom' (-Fc)."
  fi
}

verify_pg_restore_toc() {
  local dump_path="$1"
  local compose_file="$2"
  local pg_service="$3"
  local require_pg_restore="$4"

  local toc_output toc_entries
  if have pg_restore; then
    if ! toc_output="$(pg_restore --list -- "$dump_path")"; then
      die "pg_restore --list failed on $dump_path" "The PostgreSQL dump may be corrupt or truncated."
    fi
    toc_entries="$(printf '%s\n' "$toc_output" | grep -cvE '^[[:space:]]*(;|$)' || true)"
    ok "PostgreSQL dump TOC verified via local pg_restore (${toc_entries} entries)"
    return 0
  fi

  if have docker && [[ -f "$compose_file" ]]; then
    if docker compose -f "$compose_file" ps --status running --services 2>/dev/null | grep -qxF -- "$pg_service"; then
      if ! toc_output="$(docker compose -f "$compose_file" exec -T "$pg_service" pg_restore --list <"$dump_path")"; then
        die "pg_restore --list (via Compose service '$pg_service') failed on $dump_path" \
          "The PostgreSQL dump may be corrupt or truncated."
      fi
      toc_entries="$(printf '%s\n' "$toc_output" | grep -cvE '^[[:space:]]*(;|$)' || true)"
      ok "PostgreSQL dump TOC verified via Compose '${pg_service}' pg_restore (${toc_entries} entries)"
      return 0
    fi
  fi

  if ((require_pg_restore == 1)); then
    die "pg_restore is not available locally and Compose service '${pg_service}' is not running" \
      "Install postgresql-client (pg_restore) or run on a host with the Compose postgres service up."
  fi

  warn "pg_restore not installed locally (and Compose '${pg_service}' not running); verified PGDMP header + SHA-256 only."
}

verify_backup_dir() {
  local dir="$1"
  local compose_file="$2"
  local pg_service="$3"
  local require_pg_restore="$4"

  [[ -d "$dir" ]] || die "Backup directory does not exist: $dir"

  local manifest="${dir}/manifest.sha256"
  [[ -f "$manifest" && ! -L "$manifest" ]] || die "Missing manifest.sha256 in $dir"
  [[ -s "$manifest" ]] || die "manifest.sha256 is empty in $dir"

  local has_dump=0 has_key=0 line_count=0 line
  while IFS= read -r line || [[ -n "$line" ]]; do
    if [[ ! "$line" =~ ^[0-9a-fA-F]{64}[[:space:]][[:space:]][A-Za-z0-9._-]+$ ]]; then
      die "Unsafe or malformed line in manifest.sha256: $line" \
        "manifest.sha256 must contain '<64hex>  <filename>' entries with no path separators."
    fi
    local fname="${line##*  }"
    if [[ "$fname" == "." || "$fname" == ".." ]]; then
      die "Invalid filename in manifest.sha256: $fname"
    fi
    if [[ "$fname" == "testlab.dump" ]]; then
      has_dump=1
    elif [[ "$fname" == "labd_key" ]]; then
      has_key=1
    fi
    line_count=$((line_count + 1))
  done <"$manifest"

  ((has_dump == 1)) || die "manifest.sha256 does not list required file 'testlab.dump'"
  ((has_key == 1)) || die "manifest.sha256 does not list required file 'labd_key'"

  if ! sha256_check_manifest "$dir"; then
    die "SHA-256 checksum verification failed for $manifest" \
      "One or more backup files were modified or corrupted."
  fi
  ok "SHA-256 manifest verified (${line_count} files)"

  local key_path="${dir}/labd_key"
  validate_key_file "$key_path"
  local key_mode
  key_mode="$(file_mode_octal "$key_path")"
  if [[ -n "$key_mode" ]] && ! is_private_mode "$key_mode"; then
    warn "Backup key file permissions are ${key_mode} (readable by group/others); run: chmod 600 ${key_path}"
  fi
  ok "SecretBox key_file verified (valid 32-byte / 64-hex ChaCha20-Poly1305 key)"

  local dump_path="${dir}/testlab.dump"
  validate_pg_dump_header "$dump_path"
  ok "PostgreSQL custom dump header (PGDMP) verified"

  verify_pg_restore_toc "$dump_path" "$compose_file" "$pg_service" "$require_pg_restore"
}

prune_old_backups() {
  local out_dir="$1"
  local retain="$2"
  local -a entries=()
  local item base
  local nullglob_was_set=0

  if shopt -q nullglob; then
    nullglob_was_set=1
  fi
  shopt -s nullglob

  for item in "${out_dir}"/testlab-backup-*; do
    base="$(basename -- "$item")"
    if [[ "$base" =~ ^testlab-backup-[0-9]{8}T[0-9]{6}Z(\.tar\.gz)?$ ]]; then
      entries+=("$item")
    fi
  done

  if ((nullglob_was_set == 0)); then
    shopt -u nullglob
  fi

  local count="${#entries[@]}"
  if ((count <= retain)); then
    return 0
  fi

  local remove_count=$((count - retain))
  local i
  for ((i = 0; i < remove_count; i++)); do
    rm -rf -- "${entries[i]}"
    info "Pruned old backup: ${entries[i]}"
  done
}

print_key_security_warning() {
  printf '\n%s%sSECURITY WARNING — PROTECT THIS BACKUP & `labd_key`%s\n' "$B" "$Y" "$N" >&2
  printf '  • This backup contains `labd_key` (mode 0600), the 32-byte ChaCha20-Poly1305 key\n' >&2
  printf '    that seals TOTP enrollments, pack/runbook secrets, and guest passwords.\n' >&2
  printf '  • Losing `labd_key` permanently breaks decryption of those secrets on restore.\n' >&2
  printf '  • Exposing `labd_key` alongside `testlab.dump` reveals every sealed secret.\n' >&2
  printf '  • Encrypt this backup (e.g. age/GPG/restic/borg) before copying it off-host.\n\n' >&2
}

cmd_backup() {
  local out_dir="$DEFAULT_OUT_DIR"
  local compose_file="$DEFAULT_COMPOSE_FILE"
  local compose_file_explicit=0
  local pg_service="$DEFAULT_COMPOSE_SERVICE"
  local database_url=""
  local database_url_explicit=0
  local pg_user=""
  local pg_db=""
  local key_file=""
  local config_file=""
  local config_file_explicit=0
  local include_env=0
  local env_file=""
  local env_file_explicit=0
  local make_archive=0
  local retain=""

  while (($#)); do
    case "$1" in
      --out-dir)
        out_dir="${2:?--out-dir requires a directory path}"
        shift
        ;;
      --compose-file)
        compose_file="${2:?--compose-file requires a file path}"
        compose_file_explicit=1
        shift
        ;;
      --service)
        pg_service="${2:?--service requires a service name}"
        shift
        ;;
      --database-url)
        database_url="${2:?--database-url requires a PostgreSQL URL}"
        database_url_explicit=1
        shift
        ;;
      --pg-user)
        pg_user="${2:?--pg-user requires a username}"
        shift
        ;;
      --pg-db)
        pg_db="${2:?--pg-db requires a database name}"
        shift
        ;;
      --key-file)
        key_file="${2:?--key-file requires a file path}"
        shift
        ;;
      --config)
        config_file="${2:?--config requires a file path}"
        config_file_explicit=1
        shift
        ;;
      --include-env)
        include_env=1
        ;;
      --env-file)
        env_file="${2:?--env-file requires a file path}"
        env_file_explicit=1
        include_env=1
        shift
        ;;
      --archive | --tar)
        make_archive=1
        ;;
      --retain)
        retain="${2:?--retain requires a positive integer}"
        shift
        ;;
      -h | --help)
        usage
        exit 0
        ;;
      *)
        die "Unknown backup option: $1" "Run 'deploy/backup.sh --help' for usage."
        ;;
    esac
    shift
  done

  if [[ -n "$retain" ]]; then
    if [[ ! "$retain" =~ ^[1-9][0-9]*$ ]]; then
      die "--retain must be a positive integer (>= 1), got: $retain"
    fi
  fi

  if ((compose_file_explicit == 1 && database_url_explicit == 1)); then
    die "Pass either --compose-file or --database-url, not both"
  fi

  # Determine backup mode: URL mode if explicitly requested or DATABASE_URL/LABD_DATABASE_URL is set
  # (unless --compose-file was explicitly requested).
  local mode="compose"
  if ((database_url_explicit == 1)); then
    mode="url"
  elif ((compose_file_explicit == 0)) && [[ -n "${DATABASE_URL:-${LABD_DATABASE_URL:-}}" ]]; then
    database_url="${DATABASE_URL:-${LABD_DATABASE_URL:-}}"
    mode="url"
  fi

  local compose_dir
  compose_dir="$(cd -- "$(dirname -- "$compose_file")" 2>/dev/null && pwd || printf '%s' "$SCRIPT_DIR")"

  # Resolve key_file path.
  if [[ -z "$key_file" ]]; then
    if [[ -n "${LABD_KEY_FILE:-}" ]]; then
      key_file="$LABD_KEY_FILE"
    elif [[ "$mode" == "compose" ]]; then
      key_file="${compose_dir}/secrets/labd_key"
    else
      key_file="/etc/labd/key"
    fi
  fi

  # Resolve optional labd.toml path.
  if ((config_file_explicit == 1)); then
    [[ -f "$config_file" ]] || die "Specified --config file does not exist: $config_file"
  else
    if [[ "$mode" == "compose" && -f "${compose_dir}/labd.toml" ]]; then
      config_file="${compose_dir}/labd.toml"
    elif [[ -f "/etc/labd/labd.toml" ]]; then
      config_file="/etc/labd/labd.toml"
    fi
  fi

  # Resolve optional .env path when --include-env / --env-file is requested.
  if ((include_env == 1)); then
    if ((env_file_explicit == 1)); then
      [[ -f "$env_file" ]] || die "Specified --env-file does not exist: $env_file"
    elif [[ -f "${compose_dir}/.env" ]]; then
      env_file="${compose_dir}/.env"
    elif [[ -f "/etc/labd/env" ]]; then
      env_file="/etc/labd/env"
    else
      die "--include-env requested, but no .env file was found at ${compose_dir}/.env or /etc/labd/env" \
        "Pass --env-file PATH to specify it explicitly."
    fi
  fi

  # Validate source key_file before creating any backup artifacts.
  validate_key_file "$key_file"

  # Ensure strict private permissions (0700 dirs, 0600 files) for everything created below.
  umask 077
  mkdir -p -- "$out_dir"

  local timestamp backup_name final_path
  timestamp="$(date -u +%Y%m%dT%H%M%SZ)"
  backup_name="testlab-backup-${timestamp}"
  if ((make_archive == 1)); then
    final_path="${out_dir}/${backup_name}.tar.gz"
  else
    final_path="${out_dir}/${backup_name}"
  fi
  if [[ -e "$final_path" ]]; then
    die "Backup destination already exists: $final_path" "Wait one second and retry."
  fi

  local stage_root stage_dir
  stage_root="$(mktemp -d "${out_dir}/.testlab-backup.tmp.XXXXXX")"
  register_tmp "$stage_root"
  chmod 700 -- "$stage_root"

  stage_dir="${stage_root}/${backup_name}"
  mkdir -m 700 -- "$stage_dir"

  printf '%sCreating Testlab controller backup (%s)%s\n' "$B" "$backup_name" "$N"

  # 1. Dump PostgreSQL 17 in custom archive format.
  local dump_path="${stage_dir}/testlab.dump"
  if [[ "$mode" == "url" ]]; then
    have pg_dump || die "'pg_dump' is not installed" "Install postgresql-client or back up via Docker Compose (--compose-file)."
    info "Dumping PostgreSQL via DATABASE_URL (pg_dump --format=custom)..."
    pg_dump --format=custom --file="$dump_path" --dbname="$database_url"
  else
    have docker || die "'docker' is not installed" "Pass --database-url URL for bare-metal PostgreSQL backups."
    [[ -f "$compose_file" ]] || die "Compose file not found: $compose_file" "Pass --compose-file PATH or --database-url URL."
    info "Dumping PostgreSQL from Compose service '${pg_service}' (${compose_file})..."
    if [[ -n "$pg_user" || -n "$pg_db" ]]; then
      local eff_user="${pg_user:-testlab}"
      local eff_db="${pg_db:-testlab}"
      docker compose -f "$compose_file" exec -T "$pg_service" \
        pg_dump --format=custom -U "$eff_user" "$eff_db" >"$dump_path"
    else
      # shellcheck disable=SC2016
      docker compose -f "$compose_file" exec -T "$pg_service" \
        sh -c 'pg_dump --format=custom -U "${POSTGRES_USER:-testlab}" "${POSTGRES_DB:-testlab}"' >"$dump_path"
    fi
  fi
  chmod 600 -- "$dump_path"
  validate_pg_dump_header "$dump_path"
  ok "PostgreSQL dump captured (testlab.dump)"

  # 2. Copy SecretBox key_file with strict mode 0600.
  local key_dest="${stage_dir}/labd_key"
  cp -- "$key_file" "$key_dest"
  chmod 600 -- "$key_dest"
  ok "SecretBox key copied with mode 0600 (labd_key)"

  local -a manifest_files=("testlab.dump" "labd_key")

  # 3. Copy optional labd.toml.
  if [[ -n "$config_file" ]]; then
    cp -- "$config_file" "${stage_dir}/labd.toml"
    chmod 600 -- "${stage_dir}/labd.toml"
    manifest_files+=("labd.toml")
    ok "Controller config copied (labd.toml)"
  fi

  # 4. Copy optional .env (only when explicitly opted in via --include-env / --env-file).
  if ((include_env == 1)); then
    cp -- "$env_file" "${stage_dir}/env"
    chmod 600 -- "${stage_dir}/env"
    manifest_files+=("env")
    ok "Environment file copied with mode 0600 (env)"
    warn "Backup includes '.env' (contains POSTGRES_PASSWORD and optional tokens) — encrypt off-host."
  fi

  # 5. Write SHA-256 manifest.
  local manifest_path="${stage_dir}/manifest.sha256"
  : >"$manifest_path"
  chmod 600 -- "$manifest_path"
  local f digest
  for f in "${manifest_files[@]}"; do
    digest="$(sha256_file "${stage_dir}/${f}")"
    printf '%s  %s\n' "$digest" "$f" >>"$manifest_path"
  done
  ok "SHA-256 manifest written (manifest.sha256)"

  # 6. Self-verify staged backup before moving into final destination.
  info "Self-verifying staged backup..."
  verify_backup_dir "$stage_dir" "$compose_file" "$pg_service" 0

  # 7. Atomically finalize directory or .tar.gz archive.
  if ((make_archive == 1)); then
    have tar || die "'tar' is not installed" "Install tar or omit --archive."
    local tmp_archive="${stage_root}/${backup_name}.tar.gz"
    tar -czf "$tmp_archive" -C "$stage_root" "$backup_name"
    chmod 600 -- "$tmp_archive"
    mv -- "$tmp_archive" "$final_path"
    ok "Backup archive created (mode 0600): ${final_path}"
  else
    mv -- "$stage_dir" "$final_path"
    chmod 700 -- "$final_path"
    ok "Backup directory created (mode 0700): ${final_path}"
  fi

  # 8. Prune older local backups only after the new backup succeeded and verified.
  if [[ -n "$retain" ]]; then
    prune_old_backups "$out_dir" "$retain"
  fi

  print_key_security_warning
}

cmd_verify() {
  local compose_file="$DEFAULT_COMPOSE_FILE"
  local pg_service="$DEFAULT_COMPOSE_SERVICE"
  local require_pg_restore=0
  local target=""

  while (($#)); do
    case "$1" in
      --compose-file)
        compose_file="${2:?--compose-file requires a file path}"
        shift
        ;;
      --service)
        pg_service="${2:?--service requires a service name}"
        shift
        ;;
      --require-pg-restore)
        require_pg_restore=1
        ;;
      -h | --help)
        usage
        exit 0
        ;;
      --)
        shift
        if (($# > 0)); then
          target="$1"
          shift
        fi
        if (($# > 0)); then
          die "Unexpected extra arguments to verify: $*"
        fi
        break
        ;;
      -*)
        die "Unknown verify option: $1" "Run 'deploy/backup.sh --help' for usage."
        ;;
      *)
        if [[ -n "$target" ]]; then
          die "verify takes a single backup path, got extra argument: $1"
        fi
        target="$1"
        ;;
    esac
    shift
  done

  [[ -n "$target" ]] || die "verify requires a backup directory or .tar.gz archive path" \
    "Usage: deploy/backup.sh verify <backup-dir-or-tar.gz>"
  [[ -e "$target" ]] || die "Backup path does not exist: $target"

  printf '%sVerifying Testlab backup: %s%s\n' "$B" "$target" "$N"

  if [[ -d "$target" ]]; then
    verify_backup_dir "$target" "$compose_file" "$pg_service" "$require_pg_restore"
    ok "Backup verified cleanly."
    return 0
  fi

  if [[ -f "$target" && "$target" == *.tar.gz ]]; then
    have tar || die "'tar' is not installed; cannot inspect $target"
    local archive_mode
    archive_mode="$(file_mode_octal "$target")"
    if [[ -n "$archive_mode" ]] && ! is_private_mode "$archive_mode"; then
      warn "Backup archive permissions are ${archive_mode} (readable by group/others); run: chmod 600 ${target}"
    fi

    # Guard against absolute paths or parent-directory traversal inside archive members.
    local tar_members member
    if ! tar_members="$(tar -tzf "$target")"; then
      die "Failed to read archive listing (corrupt or invalid .tar.gz): $target"
    fi
    while IFS= read -r member || [[ -n "$member" ]]; do
      if [[ "$member" == /* || "$member" == ".." || "$member" == ../* || "$member" == */../* || "$member" == */.. ]]; then
        die "Refusing to extract archive with unsafe member path: $member"
      fi
    done <<<"$tar_members"

    umask 077
    local extract_dir
    extract_dir="$(mktemp -d "${TMPDIR:-/tmp}/testlab-verify.XXXXXX")"
    register_tmp "$extract_dir"
    chmod 700 -- "$extract_dir"

    tar -xzf "$target" -C "$extract_dir"

    local work_dir=""
    if [[ -f "${extract_dir}/manifest.sha256" ]]; then
      work_dir="$extract_dir"
    else
      local -a subdirs=()
      local d
      local nullglob_was_set=0
      if shopt -q nullglob; then
        nullglob_was_set=1
      fi
      shopt -s nullglob
      for d in "${extract_dir}"/*; do
        if [[ -d "$d" ]]; then
          subdirs+=("$d")
        fi
      done
      if ((nullglob_was_set == 0)); then
        shopt -u nullglob
      fi
      if ((${#subdirs[@]} == 1)) && [[ -f "${subdirs[0]}/manifest.sha256" ]]; then
        work_dir="${subdirs[0]}"
      else
        die "Could not find manifest.sha256 inside archive: $target"
      fi
    fi

    verify_backup_dir "$work_dir" "$compose_file" "$pg_service" "$require_pg_restore"
    ok "Backup archive verified cleanly."
    return 0
  fi

  die "Unsupported backup path (expected a directory or .tar.gz file): $target"
}

main() {
  if (($# == 0)); then
    usage
    exit 64
  fi

  local subcmd="$1"
  shift
  case "$subcmd" in
    backup)
      cmd_backup "$@"
      ;;
    verify)
      cmd_verify "$@"
      ;;
    -h | --help | help)
      usage
      exit 0
      ;;
    *)
      die "Unknown subcommand: ${subcmd}" "Use 'backup', 'verify', or '--help'."
      ;;
  esac
}

main "$@"
