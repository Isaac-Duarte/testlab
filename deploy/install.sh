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
if [[ -n "$DESTDIR" ]]; then
  DESTDIR="$(realpath -m "$DESTDIR")"
  [[ "$DESTDIR" != / ]] || { echo "--destdir / is a real install; leave it out" >&2; exit 64; }
fi

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DEPLOY="$REPO/deploy"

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
# Write stdin to a file (shown, and skipped on --dry-run).
write_file() { # path mode
  local content
  content="$(cat)"
  printf '  %s+ write %s (mode %s)%s\n' "$D" "$1" "$2" "$N"
  if ((DRY_RUN)); then
    printf '%s\n' "$content" | sed "s/^/      ${D}|${N} /"
  else
    install -d -m 755 "$(dirname "$1")"
    printf '%s\n' "$content" >"$1.tmp.$$"
    chmod "$2" "$1.tmp.$$"
    mv -f "$1.tmp.$$" "$1"
  fi
}
have() { command -v "$1" >/dev/null 2>&1; }
on_error() {
  printf '\n%s✘ Step %d (%s) failed: exit %d.%s\n' "$R" "$STEP" "${STEPS[STEP - 1]:-}" "$1" "$N" >&2
  printf '  Fix the error above and re-run: every step is safe to repeat.\n' >&2
}
trap 'on_error $?' ERR

# Value of a top-level `key = "string"` in a TOML file (last uncommented one wins).
toml_get() { # file key
  [[ -r "$1" ]] || return 0
  sed -n "s/^[[:space:]]*$2[[:space:]]*=[[:space:]]*\"\\([^\"]*\\)\".*/\\1/p" "$1" | tail -n 1
}
toml_has() { grep -Eq "^[[:space:]]*$2[[:space:]]*=" "$1" 2>/dev/null; }

# The user who invoked sudo builds the code (never root: that would leave root-owned files in
# target/ and web/node_modules, and use root's toolchain).
BUILDER="${SUDO_USER:-$(id -un)}"
as_builder() {
  printf '  %s+ (as %s, in %s) %s%s\n' "$D" "$BUILDER" "$REPO" "$*" "$N"
  ((DRY_RUN)) && return 0
  if [[ $EUID -eq 0 && "$BUILDER" != root ]]; then
    # Login shell, so the builder's own PATH (e.g. ~/.cargo/bin from rustup) applies.
    sudo -u "$BUILDER" -H bash -lc 'cd "$1" && shift && exec "$@"' _ "$REPO" "$@"
  else
    (cd "$REPO" && "$@")
  fi
}

printf '%sTestlab install%s  (repo %s%s%s)\n' "$B" "$N" "$REPO" \
  "$( ((DRY_RUN)) && echo ', DRY RUN: nothing will be changed')" \
  "$([[ -n "$DESTDIR" ]] && echo ", destdir $DESTDIR")"
for i in "${!STEPS[@]}"; do printf '  %2d. %s\n' "$((i + 1))" "${STEPS[i]}"; done

# ------------------------------------------------------------- 1 preflight ---
step
[[ -f "$REPO/Cargo.toml" && -f "$DEPLOY/labd.service" ]] ||
  die "Run this from a Testlab checkout (couldn't find Cargo.toml and deploy/labd.service under $REPO)."
if [[ $EUID -ne 0 && $DRY_RUN -eq 0 && -z "$DESTDIR" ]]; then
  die "Installing needs root." "sudo $0 ${ORIG_ARGS[*]}  (or add --dry-run to see what it would do)"
fi
missing=()
need=(install sed awk curl)
((SKIP_BUILD)) || need+=(cargo npm)
[[ -z "$DESTDIR" ]] && need+=(systemctl docker iptables virsh)
[[ -z "$DESTDIR" && "$EXPOSE" == tailscale ]] && need+=(tailscale)
for t in "${need[@]}"; do have "$t" || missing+=("$t"); done
if ((${#missing[@]})); then
  die "Missing tools: ${missing[*]}" "Install them (Arch: sudo pacman -S --needed rust nodejs npm docker docker-compose libvirt tailscale iptables-nft curl), then re-run. labctl doctor explains each host requirement."
fi
if [[ -z "$DESTDIR" ]] && ! docker compose version >/dev/null 2>&1; then
  die "The Docker Compose plugin is missing (needed for guacd)." "Arch: sudo pacman -S docker-compose"
fi
ok "tools present; building as '$BUILDER'"

# --------------------------------------------------------------- 2 build ---
step
if ((SKIP_BUILD)); then
  info "--skip-build: using the binaries already in target/release"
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
    [[ -x "$REPO/target/release/$b" ]] || die "target/release/$b wasn't built." "cargo build --release -p labd -p labctl (after building web/ and docs-site/: npm ci && npm run build in each)"
  done
  [[ -f "$REPO/web/build/index.html" ]] || warn "web/build/index.html is missing: the portal will show 'UI not built yet'."
  [[ -f "$REPO/docs-site/dist/index.html" ]] || warn "docs-site/dist/index.html is missing: /docs/ will say the docs weren't built."
  ok "built $("$REPO/target/release/labd" --version)"
fi

# Config values decide paths below. An existing config wins over the example.
CFG_SRC="$CONFIG"
[[ -r "${DESTDIR}$CONFIG" ]] && CFG_SRC="${DESTDIR}$CONFIG"
[[ -r "$CFG_SRC" ]] || CFG_SRC="$REPO/crates/labd/labd.example.toml"
DATA_DIR="$(toml_get "$CFG_SRC" data_dir)"
DATA_DIR="${DATA_DIR:-/srv/controlup/testlab-data}"
DB_PATH="$(toml_get "$CFG_SRC" db_path)"
LISTEN="$(toml_get "$CFG_SRC" listen)"
LISTEN="${LISTEN:-127.0.0.1:7610}"
PORT="${LISTEN##*:}"
HTTPS_PORT="${HTTPS_PORT:-$PORT}"
TS_SOCKET="$(toml_get "$CFG_SRC" tailscale_socket)"
TS_SOCKET="${TS_SOCKET:-/var/run/tailscale/tailscaled.sock}"
# An existing config with DEV ONLY settings must not go live by accident.
if [[ "$CFG_SRC" == "${DESTDIR}$CONFIG" ]]; then
  for k in dev_user dev_fake_provider; do
    if toml_has "$CFG_SRC" "$k"; then
      [[ $k == dev_user ]] && why="every visitor would be signed in as the same user" || why="machines would be simulated, not real"
      ((FORCE)) || die "$CONFIG sets $k, a DEV ONLY setting: $why." "Comment it out in $CONFIG, or re-run with --force."
      warn "$CONFIG sets $k (DEV ONLY: $why); continuing because of --force"
    fi
  done
fi

# -------------------------------------------------------------- 3 doctor ---
step
LABCTL="$REPO/target/release/labctl"
# On --dry-run nothing is built: fall back to a dev build or an installed labctl.
[[ -x "$LABCTL" ]] || LABCTL="$REPO/target/debug/labctl"
[[ -x "$LABCTL" ]] || LABCTL="$(command -v labctl || true)"
if ((SKIP_DOCTOR)); then
  info "--skip-doctor"
elif [[ -z "$LABCTL" || ! -x "$LABCTL" ]]; then
  info "(no labctl binary yet, so the doctor runs after the build on a real install)"
else
  # Read-only, so it runs even on --dry-run. Run as root it can also read the firewall rules.
  doctor_args=(doctor --data-dir "$DATA_DIR" --tailscale-socket "$TS_SOCKET" --url "http://$LISTEN")
  printf '  %s+ %s %s%s\n' "$D" "$LABCTL" "${doctor_args[*]}" "$N"
  "$LABCTL" "${doctor_args[@]}" | sed 's/^/  /' || true
  # Failures this installer fixes itself (or that are expected before it runs).
  fails="$("$LABCTL" --json "${doctor_args[@]}" 2>/dev/null |
    awk -F'"' '/"id":/ {id=$4} /"status": *"fail"/ {print id}' |
    grep -vxE 'docker-forward|labd' | tr '\n' ' ' || true)"
  if [[ -n "$fails" ]]; then
    if ((FORCE || DRY_RUN)); then
      warn "doctor failures: $fails($( ((DRY_RUN)) && echo 'a real run stops here' || echo '--force: continuing'))"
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
run install -m 755 "$REPO/target/release/labd" "$REPO/target/release/labctl" "${DESTDIR}$BIN_DIR/"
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
if id -nG "$SVC_USER" 2>/dev/null | tr ' ' '\n' | grep -qx libvirt; then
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
    install -d -m 750 "$(dirname "${DESTDIR}$KEY_FILE")"
    (umask 077 && od -An -tx1 -N32 /dev/urandom | tr -d ' \n' >"${DESTDIR}$KEY_FILE.tmp.$$" && echo >>"${DESTDIR}$KEY_FILE.tmp.$$")
    # mv -n: never clobber a key that appeared meanwhile.
    mv -n "${DESTDIR}$KEY_FILE.tmp.$$" "${DESTDIR}$KEY_FILE"
    rm -f "${DESTDIR}$KEY_FILE.tmp.$$"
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
RW_PATHS=("$DATA_DIR")
if [[ -n "$DB_PATH" && "$DB_PATH" != "$DATA_DIR"/* ]]; then
  RW_PATHS+=("$(dirname "$DB_PATH")")
  warn "db_path is outside data_dir; $(dirname "$DB_PATH") is made writable for labd too"
fi
# Storage locations outside data_dir (WP-18, docs/storage.md): library_dir (ISOs) and
# archive_dir (archives, golden backups). One on a removable drive (library_mount /
# archive_mount) is made writable through its mountpoint, with systemd's "-" prefix: labd
# starts even while the drive is unplugged (it then reports the location as unavailable),
# and a drive mounted later shows up writable inside labd's sandbox. Its folder is only
# created while the drive is mounted: never inside an empty mountpoint.
for loc in library archive; do
  loc_dir="$(toml_get "$CFG_SRC" "${loc}_dir")"
  loc_mnt="$(toml_get "$CFG_SRC" "${loc}_mount")"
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
    RW_PATHS+=("-$loc_mnt")
  else
    if [[ ! -d "${DESTDIR}$loc_dir" ]]; then
      run install -d -m 755 "${DESTDIR}$loc_dir"
      sys chown "$SVC_USER:$SVC_GROUP" "$loc_dir"
    else
      ok "${loc}_dir $loc_dir exists"
    fi
    RW_PATHS+=("$loc_dir")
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
  echo "ReadWritePaths=${RW_PATHS[*]}"
} | write_file "${DESTDIR}$DROPIN_DIR/10-install.conf" 644
sys systemctl daemon-reload
sys systemctl enable labd.service
# Upgrades restart labd: jobs still running are marked failed (with a "try again" hint).
sys systemctl restart labd.service

# -------------------------------------------------------------- 10 expose ---
step
TS_URL=
case "$EXPOSE" in
  tailscale)
    # tailscaled terminates HTTPS with the tailnet's certificate and proxies to loopback,
    # setting X-Forwarded-For to the caller's tailnet IP (labd trusts it from 127.0.0.1 and
    # asks whois, as it would for a direct connection). WebSockets and SSE pass through.
    if [[ -z "$DESTDIR" ]] && have tailscale; then
      current="$(tailscale serve status --json 2>/dev/null |
        awk -v p=":$HTTPS_PORT\"" 'index($0, p) {f=1} f && /"Proxy"/ {print; exit}' || true)"
      if [[ -n "$current" && "$current" != *"127.0.0.1:$PORT\""* ]]; then
        die "tailnet port $HTTPS_PORT is already served by tailscale serve: $current" "Pick another: --https-port N (see: tailscale serve status)"
      fi
      host="$(tailscale status --json 2>/dev/null | sed -n 's/.*"DNSName": *"\([^"]*\)\.".*/\1/p' | head -n 1)"
      TS_URL="https://${host:-<this-host>.<tailnet>.ts.net}"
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
  for _ in $(seq 1 30); do
    if body="$(curl -fsS --max-time 2 "http://$LISTEN/api/health" 2>/dev/null)"; then healthy=1; break; fi
    sleep 1
  done
  if ((healthy)); then
    ok "labd answers on http://$LISTEN: $body"
  else
    die "labd didn't answer on http://$LISTEN within 30 s." "journalctl -u labd -n 50 --no-pager"
  fi
  if [[ -n "$TS_URL" ]]; then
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
