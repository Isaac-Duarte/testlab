#!/usr/bin/env bash
# Install or upgrade the pure-controller Testlab server (`labd` + `labctl`) on bare metal.
# Safe to re-run: every step is idempotent, and an upgrade is just running it again from a
# newer checkout.
#
# Compute workloads (Linux KVM/libvirt and macOS Tart) run separately on outbound `lab-node`
# worker daemons — install and enroll workers with `deploy/install-node.sh` + `lab-node join`.
# For container deployments (recommended), see `deploy/compose.yaml` and `deploy/README.md`.
#
#   sudo deploy/install.sh             install / upgrade, expose via Caddy (default)
#   deploy/install.sh --dry-run        print what it would do; changes nothing, no root needed
#   deploy/install.sh --help           all options
set -Eeuo pipefail

usage() {
  cat <<'EOF'
Usage: sudo deploy/install.sh [options]

Install or upgrade the pure-controller Testlab server (`labd` + `labctl`) on bare metal.
Compute nodes run separately via `deploy/install-node.sh` and `lab-node join`.

  --dry-run                    Print every step and command; change nothing (no root needed).
  --user NAME                  Run labd as NAME (default: labd, a system user created if missing).
                               `labd` is a pure controller and is NOT added to the `libvirt` group.
  --expose MODE                caddy (default): print instructions for bundled labd.Caddyfile
                               cloudflared:     install optional cloudflared-testlab.service
                               none:            don't expose (labd stays on 127.0.0.1 only)
  --public-url URL             Public portal URL (e.g. https://testlab.example.com). Used to set
                               public_origin and allowed_hosts in an initial /etc/labd/labd.toml.
  --database-url URL           PostgreSQL 17 connection URL (postgres://...) for an initial
                               /etc/labd/labd.toml.
  --tunnel-token-file PATH     File containing the Cloudflare Tunnel token (raw token, or an env
                               file with TUNNEL_TOKEN= / CF_TUNNEL_TOKEN=). Used with
                               --expose cloudflared; installed to /etc/cloudflared/testlab.env
                               (mode 0600, root-owned) and enables cloudflared-testlab.service.
  --cf-team-domain DOMAIN      Optional Cloudflare Access team domain for an initial labd.toml.
  --cf-aud AUD                 Optional Cloudflare Access AUD tag (repeatable or comma-separated).
  --allowed-email EMAIL        Optional allowlisted email for Cloudflare Access (repeatable or CSV).
  --skip-build                 Install binaries already in target/release (no npm/cargo run).
  --skip-doctor                Don't run `labctl doctor` first.
  --force                      Continue even if `labctl doctor` reports failures, or dev settings
                               are enabled in labd.toml.
  --destdir DIR                Test install into DIR (a fake root): copies files only; no user,
                               systemd, Docker, or tunnel service changes; no root needed.
  -h, --help                   This help.
EOF
}

# ---------------------------------------------------------------- options ---
ORIG_ARGS=("$@")
DRY_RUN=0
SVC_USER=labd
EXPOSE=caddy
PUBLIC_URL=
DATABASE_URL=
TUNNEL_TOKEN_FILE=
CF_TEAM_DOMAIN=
CF_AUDS=()
ALLOWED_EMAILS=()
SKIP_BUILD=0
SKIP_DOCTOR=0
FORCE=0
DESTDIR=

trim_ws() {
  local s="$1"
  s="${s#"${s%%[![:space:]]*}"}"
  s="${s%"${s##*[![:space:]]}"}"
  printf '%s' "$s"
}

append_csv_items() { # array_name csv_string
  local -n target_arr="$1"
  local raw="$2" item existing found
  local -a parts=()
  IFS=',' read -r -a parts <<<"$raw"
  for item in "${parts[@]}"; do
    item="$(trim_ws "$item")"
    [[ -n "$item" ]] || continue
    found=0
    if ((${#target_arr[@]})); then
      for existing in "${target_arr[@]}"; do
        if [[ "$existing" == "$item" ]]; then
          found=1
          break
        fi
      done
    fi
    ((found)) || target_arr+=("$item")
  done
}

while (($#)); do
  case "$1" in
    --dry-run) DRY_RUN=1 ;;
    --user) SVC_USER="${2:?--user needs a name}"; shift ;;
    --expose) EXPOSE="${2:?--expose needs caddy|cloudflared|none}"; shift ;;
    --public-url) PUBLIC_URL="${2:?--public-url needs a URL}"; shift ;;
    --database-url) DATABASE_URL="${2:?--database-url needs a PostgreSQL URL}"; shift ;;
    --tunnel-token-file) TUNNEL_TOKEN_FILE="${2:?--tunnel-token-file needs a path}"; shift ;;
    --cf-team-domain) CF_TEAM_DOMAIN="${2:?--cf-team-domain needs a domain}"; shift ;;
    --cf-aud) append_csv_items CF_AUDS "${2:?--cf-aud needs an AUD tag}"; shift ;;
    --allowed-email) append_csv_items ALLOWED_EMAILS "${2:?--allowed-email needs an email}"; shift ;;
    --skip-build) SKIP_BUILD=1 ;;
    --skip-doctor) SKIP_DOCTOR=1 ;;
    --force) FORCE=1 ;;
    --destdir) DESTDIR="${2:?--destdir needs a directory}"; shift ;;
    -h | --help) usage; exit 0 ;;
    *) echo "Unknown option: $1 (see --help)" >&2; exit 64 ;;
  esac
  shift
done

case "$EXPOSE" in
  caddy | cloudflared | none) ;;
  *) echo "--expose must be caddy, cloudflared or none" >&2; exit 64 ;;
esac

if [[ -n "$PUBLIC_URL" ]]; then
  PUBLIC_URL="${PUBLIC_URL%/}"
  if [[ ! "$PUBLIC_URL" =~ ^https?://[A-Za-z0-9._:-]+$ ]]; then
    echo "--public-url must be an origin like https://testlab.example.com (no path), got: $PUBLIC_URL" >&2
    exit 64
  fi
fi

if [[ -n "$DATABASE_URL" ]]; then
  if [[ "$DATABASE_URL" != postgres://* && "$DATABASE_URL" != postgresql://* ]]; then
    echo "--database-url must start with postgres:// or postgresql://" >&2
    exit 64
  fi
fi

if [[ -n "$CF_TEAM_DOMAIN" ]]; then
  CF_TEAM_DOMAIN="${CF_TEAM_DOMAIN#https://}"
  CF_TEAM_DOMAIN="${CF_TEAM_DOMAIN#http://}"
  CF_TEAM_DOMAIN="${CF_TEAM_DOMAIN%/}"
  if [[ ! "$CF_TEAM_DOMAIN" =~ ^[A-Za-z0-9.-]+$ ]]; then
    echo "--cf-team-domain must be a hostname like team.cloudflareaccess.com, got: $CF_TEAM_DOMAIN" >&2
    exit 64
  fi
fi

if [[ -n "$DESTDIR" ]]; then
  DESTDIR="$(realpath -m -- "$DESTDIR")"
  [[ "$DESTDIR" != / ]] || { echo "--destdir / is a real install; leave it out" >&2; exit 64; }
fi

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DEPLOY="$REPO/deploy"
TARGET_DIR="${CARGO_TARGET_DIR:-$REPO/target}"

# Installed locations (all under $DESTDIR when testing).
BIN_DIR=/usr/local/bin
SHARE_DIR=/usr/local/share/testlab
LIBEXEC_DIR=/usr/local/libexec/testlab
ETC_DIR=/etc/labd
CONFIG=$ETC_DIR/labd.toml
UNIT_DIR=/etc/systemd/system
DROPIN_DIR=$UNIT_DIR/labd.service.d
CF_ENV_DIR=/etc/cloudflared
CF_ENV_FILE=$CF_ENV_DIR/testlab.env
CF_UNIT=cloudflared-testlab.service
CF_DROPIN_DIR=$UNIT_DIR/$CF_UNIT.d

# ---------------------------------------------------------------- output ---
if [[ -t 1 ]]; then B=$'\e[1m' G=$'\e[32m' Y=$'\e[33m' R=$'\e[31m' D=$'\e[2m' N=$'\e[0m'; else B= G= Y= R= D= N=; fi
STEPS=(
  "Preflight: tools, root, repository"
  "Build the web UI, docs and release binaries"
  "Check controller readiness (labctl doctor)"
  "Install labd, labctl, and deploy assets"
  "Service user (pure controller, no libvirt group)"
  "Config (/etc/labd/labd.toml), encryption key, and data directory"
  "guacd (browser consoles)"
  "systemd unit: enable and (re)start labd"
  "Expose the portal"
  "Health check"
)
STEP=0
TMP_FILES=()
cleanup() {
  local f
  for f in "${TMP_FILES[@]}"; do
    if [[ -n "$f" ]]; then
      rm -f -- "$f"
    fi
  done
}
trap cleanup EXIT

step() { STEP=$((STEP + 1)); printf '\n%s[%d/%d] %s%s\n' "$B" "$STEP" "${#STEPS[@]}" "${STEPS[STEP - 1]}" "$N"; }
info() { printf '  %s\n' "$*"; }
ok() { printf '  %s✔%s %s\n' "$G" "$N" "$*"; }
warn() { printf '  %s▲ %s%s\n' "$Y" "$*" "$N"; }
die() { # message, fix hint
  printf '\n%s✘ %s%s\n' "$R" "$1" "$N" >&2
  [[ -n "${2:-}" ]] && printf '  Fix: %s\n' "$2" >&2
  exit 1
}
run() {
  printf '  %s+ %s%s\n' "$D" "$(printf '%q ' "$@")" "$N"
  ((DRY_RUN)) || "$@"
}
sys() {
  if [[ -n "$DESTDIR" ]]; then
    printf '  %s(destdir: skip) %s%s\n' "$D" "$(printf '%q ' "$@")" "$N"
    return 0
  fi
  run "$@"
}
# Write stdin to a file atomically (shown, and skipped on --dry-run).
# NEVER pass secrets through write_file: --dry-run prints the content.
write_file() { # path mode
  local path="$1" mode="$2" content line tmp dir
  content="$(cat)"
  printf '  %s+ write %s (mode %s)%s\n' "$D" "$path" "$mode" "$N"
  if ((DRY_RUN)); then
    while IFS= read -r line; do
      printf '      %s|%s %s\n' "$D" "$N" "$line"
    done <<<"$content"
  else
    dir="$(dirname "$path")"
    if [[ ! -d "$dir" ]]; then
      install -d -m 755 "$dir"
    fi
    tmp="$(mktemp "$dir/.tmp.XXXXXX")"
    TMP_FILES+=("$tmp")
    printf '%s\n' "$content" >"$tmp"
    chmod "$mode" "$tmp"
    mv -f -- "$tmp" "$path"
  fi
}
# Write stdin containing sensitive values (e.g. database_url password) atomically without echoing on --dry-run.
write_secret_file() { # path mode description
  local path="$1" mode="$2" desc="$3" content tmp dir
  content="$(cat)"
  printf '  %s+ write %s (mode %s, %s)%s\n' "$D" "$path" "$mode" "$desc" "$N"
  if ((DRY_RUN)); then
    return 0
  fi
  dir="$(dirname "$path")"
  if [[ ! -d "$dir" ]]; then
    install -d -m 750 "$dir"
  fi
  tmp="$(umask 077 && mktemp "$dir/.tmp.XXXXXX")"
  TMP_FILES+=("$tmp")
  (umask 077 && printf '%s\n' "$content" >"$tmp")
  chmod "$mode" "$tmp"
  mv -f -- "$tmp" "$path"
}
have() { command -v "$1" >/dev/null 2>&1; }
on_error() {
  local code="$1" label="preflight"
  if ((STEP > 0 && STEP <= ${#STEPS[@]})); then
    label="${STEPS[STEP - 1]}"
  fi
  printf '\n%s✘ Step %d (%s) failed: exit %d.%s\n' "$R" "$STEP" "$label" "$code" "$N" >&2
  printf '  Fix the error above and re-run: every step is safe to repeat.\n' >&2
}
trap 'on_error $?' ERR

# Value of a top-level `key = "string"` in a TOML file (stops at the first [table] header;
# last uncommented assignment wins).
toml_get() { # file key
  [[ -r "$1" ]] || return 0
  awk -v k="$2" '
    /^[[:space:]]*\[/ { exit }
    {
      line = $0
      sub(/^[[:space:]]+/, "", line)
      if (substr(line, 1, 1) == "#") next
      if (index(line, k) == 1) {
        rest = substr(line, length(k) + 1)
        if (rest ~ /^[[:space:]]*=[[:space:]]*"/) {
          sub(/^[[:space:]]*=[[:space:]]*"/, "", rest)
          sub(/".*/, "", rest)
          val = rest
        }
      }
    }
    END { if (val != "") print val }
  ' "$1"
}

# True when a top-level boolean key is explicitly set to `true` in a TOML file.
toml_is_true() { # file key
  [[ -r "$1" ]] || return 1
  awk -v k="$2" '
    /^[[:space:]]*\[/ { exit }
    {
      line = $0
      sub(/^[[:space:]]+/, "", line)
      if (substr(line, 1, 1) == "#") next
      if (index(line, k) == 1) {
        rest = substr(line, length(k) + 1)
        if (rest ~ /^[[:space:]]*=[[:space:]]*true([[:space:]]*(#.*)?)?$/) {
          val = 1
        } else if (rest ~ /^[[:space:]]*=[[:space:]]*false([[:space:]]*(#.*)?)?$/) {
          val = 0
        }
      }
    }
    END { exit (val == 1 ? 0 : 1) }
  ' "$1"
}

toml_quote() {
  local s="$1"
  s="${s//\\/\\\\}"
  s="${s//\"/\\\"}"
  printf '"%s"' "$s"
}

toml_array() {
  local out="[" first=1 item
  for item in "$@"; do
    ((first)) || out+=", "
    first=0
    out+="$(toml_quote "$item")"
  done
  out+="]"
  printf '%s' "$out"
}

# Extract a Cloudflare Tunnel token from a file containing either:
# - an env assignment (`TUNNEL_TOKEN=...` or `CF_TUNNEL_TOKEN=...`, with optional `export`), or
# - a single raw token line.
extract_tunnel_token() { # path
  local path="$1" line stripped val="" raw_count=0 raw_line=""
  [[ -r "$path" ]] || return 1
  while IFS= read -r line || [[ -n "$line" ]]; do
    line="${line%$'\r'}"
    stripped="$(trim_ws "$line")"
    [[ -n "$stripped" && "${stripped:0:1}" != "#" ]] || continue
    stripped="${stripped#export }"
    stripped="$(trim_ws "$stripped")"
    if [[ "$stripped" == TUNNEL_TOKEN=* ]]; then
      val="${stripped#TUNNEL_TOKEN=}"
      break
    elif [[ "$stripped" == CF_TUNNEL_TOKEN=* ]]; then
      val="${stripped#CF_TUNNEL_TOKEN=}"
      break
    else
      raw_count=$((raw_count + 1))
      raw_line="$stripped"
    fi
  done <"$path"
  if [[ -z "$val" && "$raw_count" -eq 1 ]]; then
    val="$raw_line"
  fi
  val="$(trim_ws "$val")"
  if [[ "${#val}" -ge 2 ]]; then
    if [[ "${val:0:1}" == '"' && "${val: -1}" == '"' ]]; then
      val="${val:1:${#val}-2}"
    elif [[ "${val:0:1}" == "'" && "${val: -1}" == "'" ]]; then
      val="${val:1:${#val}-2}"
    fi
  fi
  [[ -n "$val" && "$val" != *[[:space:]]* ]] || return 1
  printf '%s' "$val"
}

write_tunnel_env() { # dest_path token
  local path="$1" token="$2" dir tmp
  printf '  %s+ write %s (mode 0600, TUNNEL_TOKEN=<redacted>)%s\n' "$D" "$path" "$N"
  if ((DRY_RUN)); then
    return 0
  fi
  dir="$(dirname "$path")"
  install -d -m 755 "$dir"
  tmp="$(umask 077 && mktemp "$dir/.tmp.XXXXXX")"
  TMP_FILES+=("$tmp")
  (umask 077 && printf 'TUNNEL_TOKEN=%s\n' "$token" >"$tmp")
  chmod 600 "$tmp"
  if [[ -z "$DESTDIR" ]]; then
    chown root:root "$tmp"
  fi
  mv -f -- "$tmp" "$path"
}

# Render an initial labd.toml from labd.example.toml, overriding data_dir, database_url,
# public_origin/allowed_hosts, and optional Cloudflare Access settings cleanly.
render_initial_config() { # example_path
  local example="$1"
  local public_host="" set_pub=0 set_db=0 set_cf=0
  local pub_origin_line="" allowed_hosts_line="" db_url_line="" data_dir_line="" cf_block=""

  data_dir_line="data_dir = $(toml_quote "$DATA_DIR")"

  if [[ -n "$DATABASE_URL" ]]; then
    db_url_line="database_url = $(toml_quote "$DATABASE_URL")"
    set_db=1
  fi

  if [[ -n "$PUBLIC_URL" ]]; then
    local -a hosts=()
    public_host="${PUBLIC_URL#*://}"
    public_host="${public_host%%/*}"
    hosts=("$public_host")
    if [[ -n "${LISTEN:-}" && "$LISTEN" != "$public_host" ]]; then
      hosts+=("$LISTEN")
    fi
    if [[ -n "${PORT:-}" && "127.0.0.1:$PORT" != "$public_host" && "127.0.0.1:$PORT" != "${LISTEN:-}" ]]; then
      hosts+=("127.0.0.1:$PORT")
    fi
    pub_origin_line="public_origin = $(toml_quote "$PUBLIC_URL")"
    allowed_hosts_line="allowed_hosts = $(toml_array "${hosts[@]}")"
    set_pub=1
  fi

  if [[ -n "$CF_TEAM_DOMAIN" ]] || ((${#CF_AUDS[@]})) || ((${#ALLOWED_EMAILS[@]})); then
    set_cf=1
    cf_block=$'\n[auth.cloudflare_access]\n'
    if [[ -n "$CF_TEAM_DOMAIN" ]]; then
      cf_block+="team_domain = $(toml_quote "$CF_TEAM_DOMAIN")"$'\n'
    else
      cf_block+='# team_domain = "<team>.cloudflareaccess.com"'$'\n'
    fi
    if ((${#CF_AUDS[@]})); then
      cf_block+="aud = $(toml_array "${CF_AUDS[@]}")"$'\n'
    else
      cf_block+='# aud = ["<app-aud-tag>"]'$'\n'
    fi
    if ((${#ALLOWED_EMAILS[@]})); then
      cf_block+="allowed_emails = $(toml_array "${ALLOWED_EMAILS[@]}")"$'\n'
    else
      cf_block+='# allowed_emails = ["you@example.com"]'$'\n'
    fi
  fi

  awk \
    -v data_dir_line="$data_dir_line" \
    -v set_db="$set_db" \
    -v db_url_line="$db_url_line" \
    -v set_pub="$set_pub" \
    -v pub_origin_line="$pub_origin_line" \
    -v allowed_hosts_line="$allowed_hosts_line" \
    -v set_cf="$set_cf" \
    '
    BEGIN { in_table = 0; skip_cf = 0; emitted_pub = 0; emitted_data = 0; emitted_db = 0 }
    /^[[:space:]]*\[/ {
      if (!in_table) {
        if (!emitted_data) {
          print data_dir_line
          emitted_data = 1
        }
        if (set_db && !emitted_db) {
          print db_url_line
          emitted_db = 1
        }
        if (set_pub && !emitted_pub) {
          print ""
          print "# Configured by deploy/install.sh"
          print pub_origin_line
          print allowed_hosts_line
          print ""
          emitted_pub = 1
        }
      }
      in_table = 1
      if (set_cf && $0 ~ /^[[:space:]]*\[auth\.cloudflare_access\][[:space:]]*(#.*)?$/) {
        skip_cf = 1
        next
      }
      skip_cf = 0
    }
    skip_cf { next }
    !in_table && $0 ~ /^[[:space:]]*data_dir[[:space:]]*=/ {
      print data_dir_line
      emitted_data = 1
      next
    }
    !in_table && set_db && $0 ~ /^[[:space:]]*database_url[[:space:]]*=/ {
      print db_url_line
      emitted_db = 1
      next
    }
    !in_table && set_pub && $0 ~ /^[[:space:]]*(public_origin|allowed_hosts)[[:space:]]*=/ { next }
    { print }
    END {
      if (!in_table) {
        if (!emitted_data) print data_dir_line
        if (set_db && !emitted_db) print db_url_line
        if (set_pub && !emitted_pub) {
          print ""
          print "# Configured by deploy/install.sh"
          print pub_origin_line
          print allowed_hosts_line
        }
      }
    }
    ' "$example"

  if ((set_cf)); then
    printf '%s' "$cf_block"
  fi
}

ver_ge() { # have want
  local h_maj h_min w_maj w_min
  IFS=. read -r h_maj h_min _ <<<"$1"
  IFS=. read -r w_maj w_min _ <<<"$2"
  h_maj="${h_maj%%[^0-9]*}"; h_min="${h_min%%[^0-9]*}"
  w_maj="${w_maj%%[^0-9]*}"; w_min="${w_min%%[^0-9]*}"
  h_maj="${h_maj:-0}"; h_min="${h_min:-0}"
  w_maj="${w_maj:-0}"; w_min="${w_min:-0}"
  ((h_maj > w_maj || (h_maj == w_maj && h_min >= w_min)))
}

BUILDER="${SUDO_USER:-$(id -un)}"
run_as_builder_raw() {
  if [[ $EUID -eq 0 && "$BUILDER" != root ]]; then
    # Single quotes are intentional: $1, $HOME and "$@" expand inside the inner bash, not here.
    # shellcheck disable=SC2016
    sudo -u "$BUILDER" -H bash -lc '
      for d in "$HOME/.cargo/bin" "$HOME/.local/share/mise/shims" "$HOME/.local/bin"; do
        if [[ -d "$d" && ":$PATH:" != *":$d:"* ]]; then PATH="$d:$PATH"; fi
      done
      export PATH
      cd "$1" && shift && "$@"
    ' _ "$REPO" "$@"
  else
    (cd "$REPO" && "$@")
  fi
}
as_builder() {
  printf '  %s+ (as %s, in %s) %s%s\n' "$D" "$BUILDER" "$REPO" "$(printf '%q ' "$@")" "$N"
  ((DRY_RUN)) && return 0
  run_as_builder_raw "$@"
}

RW_PATHS=()
add_rw_path() {
  local p="$1" existing
  for existing in "${RW_PATHS[@]}"; do
    [[ "$existing" == "$p" ]] && return 0
  done
  RW_PATHS+=("$p")
}

dry_note=
((DRY_RUN)) && dry_note=', DRY RUN: nothing will be changed'
dest_note=
[[ -n "$DESTDIR" ]] && dest_note=", destdir $DESTDIR"
printf '%sTestlab controller install%s  (repo %s%s%s)\n' "$B" "$N" "$REPO" "$dry_note" "$dest_note"
for i in "${!STEPS[@]}"; do printf '  %2d. %s\n' "$((i + 1))" "${STEPS[i]}"; done

# ------------------------------------------------------------- 1 preflight ---
step
[[ -f "$REPO/Cargo.toml" && -f "$DEPLOY/labd.service" ]] ||
  die "Run this from a Testlab checkout (couldn't find Cargo.toml and deploy/labd.service under $REPO)."
if [[ $EUID -ne 0 && $DRY_RUN -eq 0 && -z "$DESTDIR" ]]; then
  rerun="sudo $0"
  ((${#ORIG_ARGS[@]})) && rerun+=" ${ORIG_ARGS[*]}"
  die "Installing needs root." "$rerun  (or add --dry-run to see what it would do)"
fi
missing=()
need=(install sed awk curl)
[[ -z "$DESTDIR" ]] && need+=(systemctl)
[[ -z "$DESTDIR" && "$EXPOSE" == cloudflared ]] && need+=(cloudflared)
for t in "${need[@]}"; do have "$t" || missing+=("$t"); done
if ((${#missing[@]})); then
  die "Missing tools: ${missing[*]}" "Install the missing tools (note: pure-controller labd does NOT require libvirt, qemu, or iptables; install cloudflared only when using --expose cloudflared), then re-run."
fi
TUNNEL_TOKEN=""
if [[ -n "$TUNNEL_TOKEN_FILE" ]]; then
  if [[ "$EXPOSE" != cloudflared ]]; then
    warn "--tunnel-token-file ignored because --expose is '$EXPOSE'"
  else
    [[ -r "$TUNNEL_TOKEN_FILE" ]] ||
      die "Cannot read --tunnel-token-file: $TUNNEL_TOKEN_FILE" "Check the file path and permissions."
    TUNNEL_TOKEN="$(extract_tunnel_token "$TUNNEL_TOKEN_FILE")" ||
      die "No valid tunnel token found in $TUNNEL_TOKEN_FILE." "Put either the raw token on a single line or TUNNEL_TOKEN=<token> (or CF_TUNNEL_TOKEN=<token>) in the file."
  fi
fi
if ((!SKIP_BUILD)); then
  builder_missing=()
  for t in cargo rustc node npm; do
    run_as_builder_raw command -v "$t" >/dev/null 2>&1 || builder_missing+=("$t")
  done
  if ((${#builder_missing[@]})); then
    die "Missing build tools for '$BUILDER': ${builder_missing[*]}" "Install Rust (>= 1.94) and Node.js (>= 24) for '$BUILDER', or pass --skip-build if binaries are already in $TARGET_DIR/release."
  fi
  min_rust="$(sed -n '/^[[:space:]]*rust-version[[:space:]]*=/{s/^[[:space:]]*rust-version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p;q;}' "$REPO/Cargo.toml")"
  min_rust="${min_rust:-1.94}"
  rust_ver="$(run_as_builder_raw rustc --version | awk '{print $2}')"
  if ! ver_ge "$rust_ver" "$min_rust"; then
    die "Rust $rust_ver is too old (Cargo.toml requires >= $min_rust)." "Update Rust for '$BUILDER' (e.g. rustup update stable) and re-run."
  fi
  min_node=24
  node_ver="$(run_as_builder_raw node --version)"
  node_ver="${node_ver#v}"
  if ! ver_ge "$node_ver" "$min_node.0"; then
    die "Node.js $node_ver is too old (web/ and docs-site/ require >= $min_node)." "Install Node.js $min_node+ for '$BUILDER' and re-run."
  fi
fi
ok "tools present; building as '$BUILDER'"

# --------------------------------------------------------------- 2 build ---
step
if ((SKIP_BUILD)); then
  info "--skip-build: using the binaries already in $TARGET_DIR/release"
else
  # labd embeds web/build and docs-site/dist at compile time (rust-embed).
  as_builder npm --prefix web ci --no-audit --no-fund
  as_builder npm --prefix web run build
  as_builder npm --prefix docs-site ci --no-audit --no-fund
  as_builder env ASTRO_TELEMETRY_DISABLED=1 npm --prefix docs-site run build
  as_builder cargo build --release --locked -p labd --bin labd -p labctl
fi
if ((!DRY_RUN)); then
  for b in labd labctl; do
    [[ -x "$TARGET_DIR/release/$b" ]] || die "$TARGET_DIR/release/$b wasn't built." "cargo build --release -p labd --bin labd -p labctl (after building web/ and docs-site/)"
  done
  [[ -f "$REPO/web/build/index.html" ]] || warn "web/build/index.html is missing: the portal will show 'UI not built yet'."
  [[ -f "$REPO/docs-site/dist/index.html" ]] || warn "docs-site/dist/index.html is missing: /docs/ will say the docs weren't built."
  ok "built $("$TARGET_DIR/release/labd" --version)"
fi

# Config values decide paths below. An existing config in the target root wins over defaults.
CFG_SRC="${DESTDIR}$CONFIG"
if [[ -r "$CFG_SRC" ]]; then
  DATA_DIR="$(toml_get "$CFG_SRC" data_dir)"
  DATA_DIR="${DATA_DIR:-/var/lib/testlab}"
else
  CFG_SRC="$REPO/crates/labd/labd.example.toml"
  DATA_DIR="/var/lib/testlab"
fi
DATA_DIR="${DATA_DIR%/}"
LISTEN="$(toml_get "$CFG_SRC" listen)"
LISTEN="${LISTEN:-127.0.0.1:7610}"
PORT="${LISTEN##*:}"

if [[ "$CFG_SRC" == "${DESTDIR}$CONFIG" ]]; then
  if [[ -n "$(toml_get "$CFG_SRC" dev_user)" ]]; then
    why="every visitor would be signed in as the same user"
    ((FORCE)) || die "$CONFIG sets dev_user, a DEV ONLY setting: $why." "Comment it out in $CONFIG, or re-run with --force."
    warn "$CONFIG sets dev_user (DEV ONLY: $why); continuing because of --force"
  fi
  if toml_is_true "$CFG_SRC" dev_fake_provider; then
    why="machines would be simulated, not real"
    ((FORCE)) || die "$CONFIG sets dev_fake_provider = true, a DEV ONLY setting: $why." "Set it to false or comment it out in $CONFIG, or re-run with --force."
    warn "$CONFIG sets dev_fake_provider = true (DEV ONLY: $why); continuing because of --force"
  fi
fi

# -------------------------------------------------------------- 3 doctor ---
step
LABCTL="$TARGET_DIR/release/labctl"
[[ -x "$LABCTL" ]] || LABCTL="$TARGET_DIR/debug/labctl"
[[ -x "$LABCTL" ]] || LABCTL="$(command -v labctl || true)"
if ((SKIP_DOCTOR)); then
  info "--skip-doctor"
elif [[ -z "$LABCTL" || ! -x "$LABCTL" ]]; then
  info "(no labctl binary yet, so controller doctor runs after the build on a real install)"
else
  doctor_args=(doctor --config "$CFG_SRC" --data-dir "$DATA_DIR" --url "http://$LISTEN")
  printf '  %s+ %s %s%s\n' "$D" "$LABCTL" "${doctor_args[*]}" "$N"
  "$LABCTL" "${doctor_args[@]}" | sed 's/^/  /' || true
  doctor_json="$("$LABCTL" --json "${doctor_args[@]}" 2>/dev/null || true)"
  # Ignore checks that this installer fixes (labd not running yet, data_dir creation) or
  # hypervisor-only checks (now owned by `lab-node doctor` on worker hosts).
  fails="$(awk -F'"' '/"id":/ {id=$4} /"status": *"fail"/ {print id}' <<<"$doctor_json" |
    grep -vxE 'docker-forward|labd|storage-data|libvirt|kvm|swtpm|ovmf' | tr '\n' ' ' || true)"
  if [[ -n "$fails" ]]; then
    if ((FORCE || DRY_RUN)); then
      if ((DRY_RUN)); then
        reason="a real run stops here"
      else
        reason="--force: continuing"
      fi
      warn "doctor failures: $fails($reason)"
    else
      die "labctl doctor found problems: $fails" "Apply each 'Fix:' line above, then re-run (or --force to install anyway)."
    fi
  else
    ok "controller host is ready"
  fi
fi

# ------------------------------------------------------------- 4 install ---
step
run install -d -m 755 "${DESTDIR}$BIN_DIR" "${DESTDIR}$SHARE_DIR/guacd" "${DESTDIR}$LIBEXEC_DIR"
run install -m 755 "$TARGET_DIR/release/labd" "$TARGET_DIR/release/labctl" "${DESTDIR}$BIN_DIR/"
run install -m 644 "$DEPLOY/README.md" "$DEPLOY/compose.yaml" "$DEPLOY/compose.r2.yaml" "$DEPLOY/.env.example" "${DESTDIR}$SHARE_DIR/"
run install -m 644 "$DEPLOY/guacd/compose.yaml" "$DEPLOY/guacd/README.md" "${DESTDIR}$SHARE_DIR/guacd/"
run install -m 644 "$DEPLOY/labd.Caddyfile" "${DESTDIR}$SHARE_DIR/labd.Caddyfile"
run install -m 644 "$DEPLOY/cloudflared-testlab.service" "${DESTDIR}$SHARE_DIR/cloudflared-testlab.service"
run install -m 755 "$DEPLOY/install-node.sh" "${DESTDIR}$SHARE_DIR/install-node.sh"
run install -m 755 "$DEPLOY/uninstall.sh" "${DESTDIR}$SHARE_DIR/uninstall.sh"
# Helper used by `lab-node service install` on Linux KVM hosts that also run Docker.
run install -m 755 "$DEPLOY/libexec/testlab-docker-user" "${DESTDIR}$LIBEXEC_DIR/testlab-docker-user"

# ---------------------------------------------------------------- 5 user ---
# Pure-controller `labd` never connects to libvirtd, never runs qemu-img/xorriso/tc, and
# must NOT be added to the root-equivalent `libvirt` or `docker` groups.
step
SVC_GROUP="$SVC_USER"
if id "$SVC_USER" >/dev/null 2>&1; then
  SVC_GROUP="$(id -gn "$SVC_USER")"
  ok "user '$SVC_USER' exists (group '$SVC_GROUP')"
elif [[ "$SVC_USER" == labd ]]; then
  sys useradd --system --user-group --home-dir /nonexistent --no-create-home \
    --shell "$(command -v nologin || echo /usr/sbin/nologin)" --comment "Testlab controller daemon" labd
else
  die "User '$SVC_USER' doesn't exist." "Create it, or leave out --user to create the 'labd' system user."
fi

# ------------------------------------------------------ 6 config + data ---
step
run install -d -m 750 "${DESTDIR}$ETC_DIR"
sys chown "root:$SVC_GROUP" "$ETC_DIR"
if [[ -e "${DESTDIR}$CONFIG" ]]; then
  ok "$CONFIG exists; kept as is (compare with $SHARE_DIR/labd.example.toml after upgrades)"
  if [[ -n "$PUBLIC_URL" || -n "$DATABASE_URL" || -n "$CF_TEAM_DOMAIN" ]] || ((${#CF_AUDS[@]})) || ((${#ALLOWED_EMAILS[@]})); then
    warn "Initial config flags (--public-url, --database-url, --cf-*) apply only when creating a new $CONFIG; edit $CONFIG directly."
  fi
else
  if [[ -z "$DESTDIR" && -t 0 && -t 1 ]] && ((!DRY_RUN)); then
    if [[ -z "$PUBLIC_URL" ]]; then
      read -r -p "  Public portal URL (e.g. https://testlab.example.com, Enter to skip): " reply || reply=""
      reply="$(trim_ws "$reply")"
      if [[ -n "$reply" ]]; then
        reply="${reply%/}"
        if [[ "$reply" =~ ^https?://[A-Za-z0-9._:-]+$ ]]; then
          PUBLIC_URL="$reply"
        else
          warn "Ignoring invalid URL '$reply'; set public_origin and allowed_hosts in $CONFIG later."
        fi
      fi
    fi
    if [[ "$EXPOSE" == cloudflared ]]; then
      if [[ -z "$CF_TEAM_DOMAIN" ]]; then
        read -r -p "  Cloudflare Access team domain (e.g. team.cloudflareaccess.com, Enter to skip): " reply || reply=""
        reply="$(trim_ws "$reply")"
        reply="${reply#https://}"
        reply="${reply#http://}"
        reply="${reply%/}"
        if [[ "$reply" =~ ^[A-Za-z0-9.-]+$ ]]; then
          CF_TEAM_DOMAIN="$reply"
        elif [[ -n "$reply" ]]; then
          warn "Ignoring invalid team domain '$reply'; set team_domain in $CONFIG later."
        fi
      fi
      if ((!${#CF_AUDS[@]})); then
        read -r -p "  Cloudflare Access AUD tag(s), comma-separated (Enter to skip): " reply || reply=""
        append_csv_items CF_AUDS "$reply"
      fi
      if ((!${#ALLOWED_EMAILS[@]})); then
        read -r -p "  Allowed email(s) for Cloudflare Access, comma-separated (Enter to skip): " reply || reply=""
        append_csv_items ALLOWED_EMAILS "$reply"
      fi
    fi
  fi

  if [[ -n "$DATABASE_URL" ]]; then
    render_initial_config "$REPO/crates/labd/labd.example.toml" | write_secret_file "${DESTDIR}$CONFIG" 640 "redacted: contains database_url"
  else
    render_initial_config "$REPO/crates/labd/labd.example.toml" | write_file "${DESTDIR}$CONFIG" 640
  fi
  sys chown "root:$SVC_GROUP" "$CONFIG"
  ok "wrote initial $CONFIG"
  if [[ -z "$DATABASE_URL" ]]; then
    warn "Verify PostgreSQL 17 database_url in $CONFIG before starting labd."
  fi
fi
run install -m 644 "$REPO/crates/labd/labd.example.toml" "${DESTDIR}$SHARE_DIR/labd.example.toml"

# The 32-byte ChaCha20-Poly1305 key that seals pack secrets, TOTP secrets, and guest
# passwords in PostgreSQL. Created once (mode 0600); NEVER replaced on upgrades.
KEY_FILE="$(toml_get "$CFG_SRC" key_file)"
KEY_FILE="${KEY_FILE:-$ETC_DIR/key}"
if [[ -s "${DESTDIR}$KEY_FILE" ]]; then
  ok "$KEY_FILE exists; kept as is (back it up together with PostgreSQL)"
else
  [[ -e "${DESTDIR}$KEY_FILE" ]] && die "$KEY_FILE exists but is empty." "Restore it from your backup, or delete it to generate a new key (existing sealed secrets would need to be re-entered)."
  info "creating $KEY_FILE (32 random bytes, hex)"
  if ((!DRY_RUN)); then
    key_dir="$(dirname "${DESTDIR}$KEY_FILE")"
    if [[ ! -d "$key_dir" ]]; then
      install -d -m 750 "$key_dir"
    fi
    key_tmp="$(umask 077 && mktemp "$key_dir/.key.XXXXXX")"
    TMP_FILES+=("$key_tmp")
    (umask 077 && od -An -tx1 -N32 /dev/urandom | tr -d ' \n' >"$key_tmp" && printf '\n' >>"$key_tmp")
    mv -n -- "$key_tmp" "${DESTDIR}$KEY_FILE"
    rm -f -- "$key_tmp"
  fi
  warn "back up $KEY_FILE now together with PostgreSQL: losing it makes sealed secrets unreadable"
fi
run chmod 600 "${DESTDIR}$KEY_FILE"
sys chown "$SVC_USER:$SVC_GROUP" "$KEY_FILE"

info "data_dir = $DATA_DIR"
if [[ ! -d "${DESTDIR}$DATA_DIR" ]]; then
  run install -d -m 750 "${DESTDIR}$DATA_DIR"
  sys chown "$SVC_USER:$SVC_GROUP" "$DATA_DIR"
else
  owner="$(stat -c %U "${DESTDIR}$DATA_DIR")"
  if [[ "$owner" == "$SVC_USER" ]]; then
    ok "$DATA_DIR exists, owned by $SVC_USER"
  else
    warn "$DATA_DIR is owned by '$owner'; handing '$owner' files to '$SVC_USER'"
    sys find "$DATA_DIR" -xdev -user "$owner" -exec chown "$SVC_USER:$SVC_GROUP" {} +
  fi
fi
add_rw_path "$DATA_DIR"

# Optional LocalFS storage locations outside data_dir (library_dir, archive_dir).
for loc in library archive; do
  loc_dir="$(toml_get "$CFG_SRC" "${loc}_dir")"
  loc_mnt="$(toml_get "$CFG_SRC" "${loc}_mount")"
  loc_dir="${loc_dir%/}"
  loc_mnt="${loc_mnt%/}"
  [[ -n "$loc_dir" ]] || continue
  [[ "$loc_dir" == "$DATA_DIR" || "$loc_dir" == "$DATA_DIR"/* ]] && continue
  if [[ -n "$loc_mnt" ]]; then
    if [[ -z "$DESTDIR" ]] && ! mountpoint -q "$loc_mnt"; then
      warn "${loc}_dir $loc_dir: $loc_mnt isn't mounted, so it's unavailable until it is (labd starts anyway)"
    elif [[ ! -d "${DESTDIR}$loc_dir" ]]; then
      run install -d -m 750 "${DESTDIR}$loc_dir"
      sys chown "$SVC_USER:$SVC_GROUP" "$loc_dir"
    else
      ok "${loc}_dir $loc_dir exists (on $loc_mnt)"
    fi
    add_rw_path "-$loc_mnt"
  else
    if [[ ! -d "${DESTDIR}$loc_dir" ]]; then
      run install -d -m 750 "${DESTDIR}$loc_dir"
      sys chown "$SVC_USER:$SVC_GROUP" "$loc_dir"
    else
      ok "${loc}_dir $loc_dir exists"
    fi
    add_rw_path "$loc_dir"
  fi
done

# --------------------------------------------------------------- 7 guacd ---
step
if [[ -z "$DESTDIR" ]]; then
  if have docker && docker compose version >/dev/null 2>&1; then
    sys docker compose -f "$SHARE_DIR/guacd/compose.yaml" up -d --remove-orphans
  else
    warn "Docker Compose is not available; skipping standalone guacd container."
    info "Install guacd (native package or Docker Compose via $SHARE_DIR/guacd/compose.yaml) for browser consoles."
  fi
else
  info "(destdir: skip guacd startup)"
fi

# ------------------------------------------------------------- 8 systemd ---
step
run install -d -m 755 "${DESTDIR}$UNIT_DIR"
run install -m 644 "$DEPLOY/labd.service" "${DESTDIR}$UNIT_DIR/labd.service"
{
  echo "# Written by deploy/install.sh; re-running it rewrites this file."
  echo "[Service]"
  echo "User=$SVC_USER"
  echo "Group=$SVC_GROUP"
  echo "# Empty first: replaces the unit's default list instead of adding to it."
  echo "ReadWritePaths="
  for rw in "${RW_PATHS[@]}"; do
    if [[ "$rw" == *[[:space:]]* ]]; then
      printf 'ReadWritePaths="%s"\n' "$rw"
    else
      printf 'ReadWritePaths=%s\n' "$rw"
    fi
  done
} | write_file "${DESTDIR}$DROPIN_DIR/10-install.conf" 644
sys systemctl daemon-reload
sys systemctl enable labd.service
sys systemctl restart labd.service

# -------------------------------------------------------------- 9 expose ---
step
CF_ENABLED=0
case "$EXPOSE" in
  caddy)
    info "Primary ingress: configure Caddy with $SHARE_DIR/labd.Caddyfile (automatic Let's Encrypt TLS on ports 80/443)."
    info "Set TESTLAB_DOMAIN in Caddy's environment (or edit the hostname) and reload Caddy."
    ;;
  cloudflared)
    if [[ -n "$TUNNEL_TOKEN" ]]; then
      write_tunnel_env "${DESTDIR}$CF_ENV_FILE" "$TUNNEL_TOKEN"
    elif [[ -f "${DESTDIR}$CF_ENV_FILE" ]]; then
      ok "$CF_ENV_FILE exists; kept as is"
    fi

    if [[ -n "$TUNNEL_TOKEN" || -f "${DESTDIR}$CF_ENV_FILE" ]]; then
      run install -m 644 "$DEPLOY/$CF_UNIT" "${DESTDIR}$UNIT_DIR/$CF_UNIT"
      cf_bin="$(command -v cloudflared || true)"
      if [[ -n "$cf_bin" && "$cf_bin" != /usr/bin/cloudflared ]]; then
        {
          echo "# Written by deploy/install.sh because cloudflared is at $cf_bin."
          echo "[Service]"
          echo "ExecStart="
          echo "ExecStart=$cf_bin tunnel --no-autoupdate run"
        } | write_file "${DESTDIR}$CF_DROPIN_DIR/10-exec.conf" 644
      elif [[ -f "${DESTDIR}$CF_DROPIN_DIR/10-exec.conf" ]]; then
        run rm -f "${DESTDIR}$CF_DROPIN_DIR/10-exec.conf"
      fi
      sys systemctl daemon-reload
      sys systemctl enable "$CF_UNIT"
      sys systemctl restart "$CF_UNIT"
      CF_ENABLED=1
    else
      warn "No --tunnel-token-file given and $CF_ENV_FILE does not exist; skipping $CF_UNIT."
      info "Re-run with: sudo deploy/install.sh --skip-build --expose cloudflared --tunnel-token-file /path/to/token"
    fi
    ;;
  none)
    info "Not exposing: labd is reachable only on this host at http://$LISTEN"
    ;;
esac

# ------------------------------------------------------------- 10 health ---
step
if ((DRY_RUN)) || [[ -n "$DESTDIR" ]]; then
  info "(skipped: nothing was started)"
else
  healthy=0
  body=""
  for ((i = 0; i < 30; i++)); do
    if body="$(curl -fsS --max-time 2 "http://127.0.0.1:$PORT/api/health" 2>/dev/null)"; then
      healthy=1
      break
    fi
    sleep 1
  done
  if ((healthy)); then
    ok "labd is healthy on http://127.0.0.1:$PORT: $body"
  else
    die "labd didn't answer health checks on http://127.0.0.1:$PORT within 30 s." "journalctl -u labd -n 50 --no-pager"
  fi
  if [[ "$EXPOSE" == cloudflared ]]; then
    if ((CF_ENABLED)); then
      if systemctl is-active --quiet "$CF_UNIT"; then
        ok "$CF_UNIT is active"
      else
        warn "$CF_UNIT is not active yet. Check: journalctl -u $CF_UNIT -n 50 --no-pager"
      fi
    else
      info "$CF_UNIT is not enabled yet (no tunnel token configured)."
    fi
  fi
fi

PORTAL_URL="$PUBLIC_URL"
if [[ -z "$PORTAL_URL" && -r "${DESTDIR}$CONFIG" ]]; then
  PORTAL_URL="$(toml_get "${DESTDIR}$CONFIG" public_origin)"
fi

printf '\n%sDone.%s\n' "$B" "$N"
if [[ -n "$PORTAL_URL" ]]; then
  info "Portal: $PORTAL_URL"
fi
info "Next steps:"
info "  1. Check 'journalctl -u labd -n 50' for the first-boot admin bootstrap link (or sign in via Cloudflare Access if configured)."
info "  2. Enroll compute worker nodes (KVM Linux or Tart macOS) with:"
info "       $SHARE_DIR/install-node.sh --version <ver> && sudo lab-node join ${PORTAL_URL:-http://127.0.0.1:$PORT} --token-stdin"
info "  3. Logs: journalctl -u labd -f    Status: systemctl status labd"
