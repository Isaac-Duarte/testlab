#!/usr/bin/env bash
# Install or upgrade Testlab (labd + labctl) on this host. Safe to re-run: every step checks
# what's already there, and an upgrade is just running it again from a newer checkout.
#
#   sudo deploy/install.sh             install / upgrade, expose over `tailscale serve`
#   deploy/install.sh --dry-run        print what it would do; changes nothing, no root needed
#   deploy/install.sh --help           all options
#
# See deploy/README.md for the quick start, upgrade, uninstall and troubleshooting.
set -Eeuo pipefail

usage() {
  cat <<'EOF'
Usage: sudo deploy/install.sh [options]

  --dry-run            Print every step and command; change nothing (no root needed).
  --user NAME          Run labd as NAME (default: labd, a system user created if missing).
                       An existing login user works too (it's added to the libvirt group).
  --expose MODE        tailscale (default): `tailscale serve` https://<host>.<tailnet>.ts.net:PORT
                       caddy: don't expose; print the Caddy snippet to add yourself
                       none:  don't expose (labd stays on 127.0.0.1 only)
  --https-port PORT    tailnet HTTPS port for --expose tailscale (default: labd's listen port)
  --skip-build         Install the binaries already in target/release (no npm/cargo run).
  --skip-doctor        Don't run `labctl doctor` first.
  --force              Continue even if `labctl doctor` reports failures, or dev settings
                       are on in labd.toml.
  --destdir DIR        Test install into DIR (a fake root): copies files only; no user,
                       systemd, Docker, firewall or Tailscale changes; no root needed.
  -h, --help           This help.
EOF
}

# ---------------------------------------------------------------- options ---
ORIG_ARGS=("$@")
DRY_RUN=0
SVC_USER=labd
EXPOSE=tailscale
HTTPS_PORT=
SKIP_BUILD=0
SKIP_DOCTOR=0
FORCE=0
DESTDIR=

while (($#)); do
  case "$1" in
    --dry-run) DRY_RUN=1 ;;
    --user) SVC_USER="${2:?--user needs a name}"; shift ;;
    --expose) EXPOSE="${2:?--expose needs tailscale|caddy|none}"; shift ;;
    --https-port) HTTPS_PORT="${2:?--https-port needs a port}"; shift ;;
    --skip-build) SKIP_BUILD=1 ;;
    --skip-doctor) SKIP_DOCTOR=1 ;;
    --force) FORCE=1 ;;
    --destdir) DESTDIR="${2:?--destdir needs a directory}"; shift ;;
    -h | --help) usage; exit 0 ;;
    *) echo "Unknown option: $1 (see --help)" >&2; exit 64 ;;
  esac
  shift
done
case "$EXPOSE" in tailscale | caddy | none) ;; *) echo "--expose must be tailscale, caddy or none" >&2; exit 64 ;; esac
if [[ -n "$HTTPS_PORT" ]]; then
  if [[ ! "$HTTPS_PORT" =~ ^[0-9]+$ ]] || ((HTTPS_PORT < 1 || HTTPS_PORT > 65535)); then
    echo "--https-port must be a TCP port number (1-65535), got: $HTTPS_PORT" >&2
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

# ---------------------------------------------------------------- output ---
if [[ -t 1 ]]; then B=$'\e[1m' G=$'\e[32m' Y=$'\e[33m' R=$'\e[31m' D=$'\e[2m' N=$'\e[0m'; else B= G= Y= R= D= N=; fi
STEPS=(
  "Preflight: tools, root, repository"
  "Build the web UI, docs and release binaries"
  "Check the host (labctl doctor)"
  "Install labd and labctl"
  "Service user"
  "Config (/etc/labd/labd.toml) and data directory"
  "Firewall: let VM traffic through Docker (DOCKER-USER)"
  "guacd (browser consoles)"
  "systemd unit: enable and (re)start labd"
  "Expose the portal on the tailnet"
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
# Show a command, and run it unless --dry-run.
run() {
  printf '  %s+ %s%s\n' "$D" "$(printf '%q ' "$@")" "$N"
  ((DRY_RUN)) || "$@"
}
# A command that changes system state (users, systemd, Docker, firewall, Tailscale):
# also skipped in a --destdir test install.
sys() {
  if [[ -n "$DESTDIR" ]]; then
    printf '  %s(destdir: skip) %s%s\n' "$D" "$(printf '%q ' "$@")" "$N"
    return 0
  fi
  run "$@"
}
# Write stdin to a file atomically (shown, and skipped on --dry-run).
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
    install -d -m 755 "$dir"
    tmp="$(mktemp "$dir/.tmp.XXXXXX")"
    TMP_FILES+=("$tmp")
    printf '%s\n' "$content" >"$tmp"
    chmod "$mode" "$tmp"
    mv -f -- "$tmp" "$path"
  fi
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

# Compare dotted major.minor version strings: returns 0 if $1 >= $2.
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

# The user who invoked sudo builds the code (never root: that would leave root-owned files in
# target/ and web/node_modules, and use root's toolchain).
BUILDER="${SUDO_USER:-$(id -un)}"
run_as_builder_raw() {
  if [[ $EUID -eq 0 && "$BUILDER" != root ]]; then
    # Login shell, so the builder's own PATH (e.g. ~/.cargo/bin from rustup, nvm) applies.
    # Prepend common user toolchain dirs in case the builder's primary shell is zsh/fish,
    # and avoid `exec "$@"` so shell builtins like `command -v` work too.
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

# Add a path to RW_PATHS once (preserving order).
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
printf '%sTestlab install%s  (repo %s%s%s)\n' "$B" "$N" "$REPO" "$dry_note" "$dest_note"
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
[[ -z "$DESTDIR" ]] && need+=(systemctl docker iptables virsh)
[[ -z "$DESTDIR" && "$EXPOSE" == tailscale ]] && need+=(tailscale)
for t in "${need[@]}"; do have "$t" || missing+=("$t"); done
if ((${#missing[@]})); then
  die "Missing tools: ${missing[*]}" "Install them (Arch: sudo pacman -S --needed rust nodejs npm docker docker-compose libvirt tailscale iptables-nft curl), then re-run. labctl doctor explains each host requirement."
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
if [[ -z "$DESTDIR" ]] && ! docker compose version >/dev/null 2>&1; then
  die "The Docker Compose plugin is missing (needed for guacd)." "Arch: sudo pacman -S docker-compose"
fi
ok "tools present; building as '$BUILDER'"

# --------------------------------------------------------------- 2 build ---
step
if ((SKIP_BUILD)); then
  info "--skip-build: using the binaries already in $TARGET_DIR/release"
else
  # labd embeds web/build and docs-site/dist at compile time (rust-embed, crates/labd/src/spa.rs
  # and docs.rs), so they are built first. Without them labd still runs but shows "not built".
  as_builder npm --prefix web ci --no-audit --no-fund
  as_builder npm --prefix web run build
  # The docs (served under /docs/), embedded the same way (crates/labd/src/docs.rs).
  as_builder npm --prefix docs-site ci --no-audit --no-fund
  as_builder env ASTRO_TELEMETRY_DISABLED=1 npm --prefix docs-site run build
  as_builder cargo build --release --locked -p labd -p labctl
fi
if ((!DRY_RUN)); then
  for b in labd labctl; do
    [[ -x "$TARGET_DIR/release/$b" ]] || die "$TARGET_DIR/release/$b wasn't built." "cargo build --release -p labd -p labctl (after building web/ and docs-site/: npm ci && npm run build in each)"
  done
  [[ -f "$REPO/web/build/index.html" ]] || warn "web/build/index.html is missing: the portal will show 'UI not built yet'."
  [[ -f "$REPO/docs-site/dist/index.html" ]] || warn "docs-site/dist/index.html is missing: /docs/ will say the docs weren't built."
  ok "built $("$TARGET_DIR/release/labd" --version)"
fi

# Config values decide paths below. An existing config in the target root wins over the example.
CFG_SRC="${DESTDIR}$CONFIG"
[[ -r "$CFG_SRC" ]] || CFG_SRC="$REPO/crates/labd/labd.example.toml"
DATA_DIR="$(toml_get "$CFG_SRC" data_dir)"
DATA_DIR="${DATA_DIR:-/srv/controlup/testlab-data}"
DATA_DIR="${DATA_DIR%/}"
DB_PATH="$(toml_get "$CFG_SRC" db_path)"
LISTEN="$(toml_get "$CFG_SRC" listen)"
LISTEN="${LISTEN:-127.0.0.1:7610}"
PORT="${LISTEN##*:}"
HTTPS_PORT="${HTTPS_PORT:-$PORT}"
TS_SOCKET="$(toml_get "$CFG_SRC" tailscale_socket)"
TS_SOCKET="${TS_SOCKET:-/var/run/tailscale/tailscaled.sock}"
# An existing config with DEV ONLY settings must not go live by accident.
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
# On --dry-run nothing is built: fall back to a dev build or an installed labctl.
[[ -x "$LABCTL" ]] || LABCTL="$TARGET_DIR/debug/labctl"
[[ -x "$LABCTL" ]] || LABCTL="$(command -v labctl || true)"
if ((SKIP_DOCTOR)); then
  info "--skip-doctor"
elif [[ -z "$LABCTL" || ! -x "$LABCTL" ]]; then
  info "(no labctl binary yet, so the doctor runs after the build on a real install)"
else
  # Read-only, so it runs even on --dry-run. Run as root it can also read the firewall rules.
  doctor_args=(doctor --config "$CFG_SRC" --data-dir "$DATA_DIR" --tailscale-socket "$TS_SOCKET" --url "http://$LISTEN")
  printf '  %s+ %s %s%s\n' "$D" "$LABCTL" "${doctor_args[*]}" "$N"
  "$LABCTL" "${doctor_args[@]}" | sed 's/^/  /' || true
  # Failures this installer fixes itself (firewall rules, labd not yet running, data_dir
  # creation/ownership before step 6).
  doctor_json="$("$LABCTL" --json "${doctor_args[@]}" 2>/dev/null || true)"
  fails="$(awk -F'"' '/"id":/ {id=$4} /"status": *"fail"/ {print id}' <<<"$doctor_json" |
    grep -vxE 'docker-forward|labd|storage-data' | tr '\n' ' ' || true)"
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
    ok "host is ready"
  fi
fi

# ------------------------------------------------------------- 4 install ---
step
run install -d -m 755 "${DESTDIR}$BIN_DIR" "${DESTDIR}$SHARE_DIR/guacd" "${DESTDIR}$LIBEXEC_DIR"
run install -m 755 "$TARGET_DIR/release/labd" "$TARGET_DIR/release/labctl" "${DESTDIR}$BIN_DIR/"
run install -m 644 "$DEPLOY/README.md" "${DESTDIR}$SHARE_DIR/README.md"
run install -m 644 "$DEPLOY/guacd/compose.yaml" "$DEPLOY/guacd/README.md" "${DESTDIR}$SHARE_DIR/guacd/"
run install -m 644 "$DEPLOY/labd.Caddyfile" "${DESTDIR}$SHARE_DIR/labd.Caddyfile"
run install -m 755 "$DEPLOY/libexec/testlab-docker-user" "${DESTDIR}$LIBEXEC_DIR/testlab-docker-user"
run install -m 755 "$DEPLOY/uninstall.sh" "${DESTDIR}$SHARE_DIR/uninstall.sh"

# ---------------------------------------------------------------- 5 user ---
# labd needs: qemu:///system (polkit grants it to the `libvirt` group: 50-libvirt.rules), the
# tailscaled socket (mode 0666, any local user can ask whois), and its data_dir. It doesn't
# open /dev/kvm (QEMU does, as libvirt's qemu user), so it doesn't need `kvm`, and it doesn't
# drive Docker (guacd is started here, as root), so it isn't in `docker` (root-equivalent).
# Membership in `libvirt` is root-equivalent too: that is inherent to managing system VMs.
step
SVC_GROUP="$SVC_USER"
if id "$SVC_USER" >/dev/null 2>&1; then
  SVC_GROUP="$(id -gn "$SVC_USER")"
  ok "user '$SVC_USER' exists (group '$SVC_GROUP')"
elif [[ "$SVC_USER" == labd ]]; then
  sys useradd --system --user-group --home-dir /nonexistent --no-create-home \
    --shell "$(command -v nologin || echo /usr/sbin/nologin)" --comment "Testlab daemon" labd
else
  die "User '$SVC_USER' doesn't exist." "Create it, or leave out --user to get the 'labd' system user."
fi
if [[ " $(id -nG "$SVC_USER" 2>/dev/null || true) " == *" libvirt "* ]]; then
  ok "'$SVC_USER' is in the libvirt group"
else
  # polkit checks the user's groups in /etc/group (not the process's), so the unit's
  # SupplementaryGroups= wouldn't be enough: the user must really be a member.
  sys usermod -aG libvirt "$SVC_USER"
fi

# ------------------------------------------------------ 6 config + data ---
step
run install -d -m 750 "${DESTDIR}$ETC_DIR"
sys chown "root:$SVC_GROUP" "$ETC_DIR"
if [[ -e "${DESTDIR}$CONFIG" ]]; then
  ok "$CONFIG exists; kept as is (compare with $SHARE_DIR/labd.example.toml after upgrades)"
else
  run install -m 640 "$REPO/crates/labd/labd.example.toml" "${DESTDIR}$CONFIG"
  sys chown "root:$SVC_GROUP" "$CONFIG"
fi
run install -m 644 "$REPO/crates/labd/labd.example.toml" "${DESTDIR}$SHARE_DIR/labd.example.toml"
# The key that encrypts registration codes and guest passwords (labd can't create it
# itself: ProtectSystem=strict keeps /etc read-only for it). Created once; an existing key
# is NEVER replaced (a new key would make every stored code unreadable), only its owner
# and mode are corrected.
KEY_FILE="$(toml_get "$CFG_SRC" key_file)"
KEY_FILE="${KEY_FILE:-$ETC_DIR/key}"
if [[ -s "${DESTDIR}$KEY_FILE" ]]; then
  ok "$KEY_FILE exists; kept as is (back it up with the database: see README, 'Backing up the key')"
else
  [[ -e "${DESTDIR}$KEY_FILE" ]] && die "$KEY_FILE exists but is empty." "Restore it from your backup, or delete it to have a new key made (then every registration code must be entered again)."
  info "creating $KEY_FILE (32 random bytes, hex)"
  if ((!DRY_RUN)); then
    key_dir="$(dirname "${DESTDIR}$KEY_FILE")"
    install -d -m 750 "$key_dir"
    key_tmp="$(umask 077 && mktemp "$key_dir/.key.XXXXXX")"
    TMP_FILES+=("$key_tmp")
    (umask 077 && od -An -tx1 -N32 /dev/urandom | tr -d ' \n' >"$key_tmp" && printf '\n' >>"$key_tmp")
    # mv -n: never clobber a key that appeared meanwhile.
    mv -n -- "$key_tmp" "${DESTDIR}$KEY_FILE"
    rm -f -- "$key_tmp"
  fi
  warn "back up $KEY_FILE now (with the database): losing it means re-entering every registration code"
fi
run chmod 600 "${DESTDIR}$KEY_FILE"
sys chown "$SVC_USER:$SVC_GROUP" "$KEY_FILE"
info "data_dir = $DATA_DIR"
if [[ ! -d "${DESTDIR}$DATA_DIR" ]]; then
  run install -d -m 755 "${DESTDIR}$DATA_DIR"
  sys chown "$SVC_USER:$SVC_GROUP" "$DATA_DIR"
else
  owner="$(stat -c %U "${DESTDIR}$DATA_DIR")"
  if [[ "$owner" == "$SVC_USER" ]]; then
    ok "$DATA_DIR exists, owned by $SVC_USER"
  else
    # Typically a dev checkout ran labd as yourself. Re-own only what that user owns, so
    # disks libvirt has handed to the qemu user (running VMs) are left alone.
    warn "$DATA_DIR is owned by '$owner'; handing what '$owner' owns in it to '$SVC_USER'"
    sys find "$DATA_DIR" -xdev -user "$owner" -exec chown "$SVC_USER:$SVC_GROUP" {} +
  fi
fi
add_rw_path "$DATA_DIR"
if [[ -n "$DB_PATH" && "$DB_PATH" != "$DATA_DIR"/* ]]; then
  db_dir="$(dirname "$DB_PATH")"
  if [[ ! -d "${DESTDIR}$db_dir" ]]; then
    run install -d -m 755 "${DESTDIR}$db_dir"
    sys chown "$SVC_USER:$SVC_GROUP" "$db_dir"
  fi
  add_rw_path "$db_dir"
  warn "db_path is outside data_dir; $db_dir is made writable for labd too"
fi
# Storage locations outside data_dir (see docs/storage.md): library_dir (ISOs) and
# archive_dir (archives, golden backups). One on a removable drive (library_mount /
# archive_mount) is made writable through its mountpoint, with systemd's "-" prefix: labd
# starts even while the drive is unplugged (it then reports the location as unavailable),
# and a drive mounted later shows up writable inside labd's sandbox. Its folder is only
# created while the drive is mounted: never inside an empty mountpoint.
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
      run install -d -m 755 "${DESTDIR}$loc_dir"
      sys chown "$SVC_USER:$SVC_GROUP" "$loc_dir"
    else
      ok "${loc}_dir $loc_dir exists (on $loc_mnt)"
    fi
    add_rw_path "-$loc_mnt"
  else
    if [[ ! -d "${DESTDIR}$loc_dir" ]]; then
      run install -d -m 755 "${DESTDIR}$loc_dir"
      sys chown "$SVC_USER:$SVC_GROUP" "$loc_dir"
    else
      ok "${loc}_dir $loc_dir exists"
    fi
    add_rw_path "$loc_dir"
  fi
done

# ------------------------------------------------------------ 7 firewall ---
step
info "Docker sets FORWARD to DROP; without DOCKER-USER rules VMs get an IP but no internet."
info "testlab-docker-user.service re-applies the rules after every Docker (re)start."
run install -d -m 755 "${DESTDIR}$UNIT_DIR"
run install -m 644 "$DEPLOY/testlab-docker-user.service" "${DESTDIR}$UNIT_DIR/testlab-docker-user.service"
sys systemctl daemon-reload
sys systemctl enable testlab-docker-user.service
# restart, not start: a oneshot with RemainAfterExit only runs again on restart.
sys systemctl restart testlab-docker-user.service

# --------------------------------------------------------------- 8 guacd ---
step
sys docker compose -f "$SHARE_DIR/guacd/compose.yaml" up -d --remove-orphans

# ------------------------------------------------------------- 9 systemd ---
step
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
# Upgrades restart labd: jobs still running are marked failed (with a "try again" hint).
sys systemctl restart labd.service

# -------------------------------------------------------------- 10 expose ---
step
TS_URL=
TS_HOST=
case "$EXPOSE" in
  tailscale)
    # tailscaled terminates HTTPS with the tailnet's certificate and proxies to loopback,
    # setting X-Forwarded-For to the caller's tailnet IP (labd trusts it from 127.0.0.1 and
    # asks whois, as it would for a direct connection). WebSockets and SSE pass through.
    if [[ -z "$DESTDIR" ]] && have tailscale; then
      serve_json="$(tailscale serve status --json 2>/dev/null || true)"
      current="$(awk -v p=":$HTTPS_PORT\"" 'index($0, p) {f=1} f && /"Proxy"/ {print; exit}' <<<"$serve_json")"
      if [[ -n "$current" && "$current" != *"127.0.0.1:$PORT\""* ]]; then
        die "tailnet port $HTTPS_PORT is already served by tailscale serve: $current" "Pick another: --https-port N (see: tailscale serve status)"
      fi
      ts_json="$(tailscale status --json 2>/dev/null || true)"
      TS_HOST="$(sed -n '/"DNSName":[[:space:]]*"[^"]*\."/{s/.*"DNSName":[[:space:]]*"\([^"]*\)\.".*/\1/p;q;}' <<<"$ts_json")"
      TS_URL="https://${TS_HOST:-<this-host>.<tailnet>.ts.net}"
      [[ "$HTTPS_PORT" == 443 ]] || TS_URL="$TS_URL:$HTTPS_PORT"
    fi
    sys tailscale serve --bg --https="$HTTPS_PORT" "http://127.0.0.1:$PORT"
    ;;
  caddy)
    info "Not exposing. Add $SHARE_DIR/labd.Caddyfile to your Caddy config (see README: 'Option B: Caddy')."
    ;;
  none)
    info "Not exposing: labd is reachable only on this host at http://$LISTEN"
    ;;
esac

# -------------------------------------------------------------- 11 health ---
step
if ((DRY_RUN)) || [[ -n "$DESTDIR" ]]; then
  info "(skipped: nothing was started)"
else
  healthy=0
  for ((i = 0; i < 30; i++)); do
    if body="$(curl -fsS --max-time 2 "http://$LISTEN/api/health" 2>/dev/null)"; then healthy=1; break; fi
    sleep 1
  done
  if ((healthy)); then
    ok "labd answers on http://$LISTEN: $body"
  else
    die "labd didn't answer on http://$LISTEN within 30 s." "journalctl -u labd -n 50 --no-pager"
  fi
  if [[ -n "$TS_HOST" && -n "$TS_URL" ]]; then
    # From this host the caller is the host's own tailnet IP, so this is a real end-to-end
    # request through tailscaled. The first one may wait for the TLS certificate.
    if curl -fsS --max-time 30 "$TS_URL/api/health" >/dev/null 2>&1; then
      ok "reachable over the tailnet at $TS_URL"
    else
      warn "$TS_URL didn't answer yet. Check: tailscale serve status; HTTPS certificates must be enabled for the tailnet (admin console > DNS)."
    fi
  fi
fi

printf '\n%sDone.%s\n' "$B" "$N"
if [[ -n "$TS_URL" ]]; then
  info "Portal: $TS_URL  (from any device on the tailnet)"
fi
info "The first person to sign in becomes the admin: open the portal yourself first."
info "Logs: journalctl -u labd -f    Status: systemctl status labd    Upgrade: git pull && sudo deploy/install.sh"
