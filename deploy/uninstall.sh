#!/usr/bin/env bash
# Remove Testlab's service, binaries and plumbing. Keeps /etc/labd and the data directory
# (VM disks, the database) unless --purge. Never stops, deletes or undefines any VM.
#
#   sudo deploy/uninstall.sh            (also installed as /usr/local/share/testlab/uninstall.sh)
#   deploy/uninstall.sh --dry-run
#   sudo deploy/uninstall.sh --purge    also delete /etc/labd, data_dir and the labd user
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: sudo deploy/uninstall.sh [options]

Remove Testlab's service, binaries and plumbing. Keeps /etc/labd and the data
directory (VM disks, the database) unless --purge is given. Never stops,
deletes or undefines any VM.

  --dry-run            Print every step and command; change nothing (no root needed).
  --purge              Also delete /etc/labd, data_dir and the labd system user.
  --https-port PORT    Tailnet HTTPS port to turn off (if install.sh used --https-port).
  -h, --help           This help.
EOF
}

DRY_RUN=0
PURGE=0
HTTPS_PORT=
while (($#)); do
  case "$1" in
    --dry-run) DRY_RUN=1 ;;
    --purge) PURGE=1 ;;
    --https-port) HTTPS_PORT="${2:?--https-port needs a port}"; shift ;;
    -h | --help) usage; exit 0 ;;
    *) echo "Unknown option: $1 (see --help)" >&2; exit 64 ;;
  esac
  shift
done

if [[ -n "$HTTPS_PORT" ]]; then
  if [[ ! "$HTTPS_PORT" =~ ^[0-9]+$ ]] || ((HTTPS_PORT < 1 || HTTPS_PORT > 65535)); then
    echo "--https-port must be a TCP port number (1-65535), got: $HTTPS_PORT" >&2
    exit 64
  fi
fi

if [[ -t 1 ]]; then B=$'\e[1m' Y=$'\e[33m' R=$'\e[31m' D=$'\e[2m' N=$'\e[0m'; else B= Y= R= D= N=; fi
info() { printf '  %s\n' "$*"; }
warn() { printf '  %s▲ %s%s\n' "$Y" "$*" "$N"; }
die() { printf '\n%s✘ %s%s\n' "$R" "$1" "$N" >&2; [[ -n "${2:-}" ]] && printf '  Fix: %s\n' "$2" >&2; exit 1; }
run() { printf '  %s+ %s%s\n' "$D" "$(printf '%q ' "$@")" "$N"; ((DRY_RUN)) || "$@"; }
# Like run, but a failure (e.g. already gone) is only reported.
try() { run "$@" || warn "(ignored: '$1' failed; probably already removed)"; }
have() { command -v "$1" >/dev/null 2>&1; }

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

if [[ $EUID -ne 0 && $DRY_RUN -eq 0 ]]; then
  die "Uninstalling needs root." "sudo $0  (or --dry-run to see what it would do)"
fi

CONFIG=/etc/labd/labd.toml
DATA_DIR="$(toml_get "$CONFIG" data_dir)"
DATA_DIR="${DATA_DIR:-/srv/controlup/testlab-data}"
DATA_DIR="$(realpath -m -- "$DATA_DIR")"
DATA_DIR="${DATA_DIR%/}"
LIB_DIR="$(toml_get "$CONFIG" library_dir)"
ARCH_DIR="$(toml_get "$CONFIG" archive_dir)"
DB_PATH="$(toml_get "$CONFIG" db_path)"
LISTEN="$(toml_get "$CONFIG" listen)"
PORT="${LISTEN##*:}"
PORT="${PORT:-7610}"
HTTPS_PORT="${HTTPS_PORT:-$PORT}"
SVC_USER="$(sed -n 's/^User=//p' /etc/systemd/system/labd.service.d/10-install.conf 2>/dev/null | tail -n 1 || true)"
SVC_USER="${SVC_USER:-labd}"

# --purge checks come first, so a refusal leaves everything installed.
if ((PURGE)); then
  # Deleting data_dir deletes Testlab machines' disks. Refuse while any is still defined in
  # libvirt (tl-* domains), rather than leave VMs pointing at missing disks. Nothing here
  # ever touches a VM itself.
  if ! have virsh; then
    die "Can't check for Testlab VMs (virsh missing), so nothing was removed." "Delete it by hand once you're sure no VM uses it."
  fi
  if ! domains="$(virsh -c qemu:///system list --all --name 2>/dev/null)"; then
    die "Can't ask libvirt which VMs exist, so nothing was removed." "Start libvirtd and re-run with --purge."
  fi
  tl="$(grep '^tl-' <<<"$domains" || true)"
  if [[ -n "$tl" ]]; then
    die "Testlab machines still exist: $(tr '\n' ' ' <<<"$tl")- their disks are in $DATA_DIR, so nothing was removed." \
      "Delete them in the portal first (or virsh undefine them yourself), then re-run with --purge."
  fi
  # Guard against a bad data_dir: canonicalized path must be at least two levels deep and
  # never a system root, top-level home directory, or shared parent directory.
  unsafe_dir=0
  case "$DATA_DIR" in
    "" | / | /bin | /boot | /dev | /etc | /home | /lib | /lib64 | /mnt | /opt | /proc | /root | /run | /sbin | /srv | /sys | /tmp | /usr | /var | /srv/controlup | /usr/local | /var/lib)
      unsafe_dir=1
      ;;
  esac
  if ((unsafe_dir)) || [[ "$DATA_DIR" != /*/* ]] || { [[ "$DATA_DIR" == /home/* ]] && [[ "$DATA_DIR" != /home/*/* ]]; }; then
    die "Refusing to delete data_dir '$DATA_DIR'." "Delete it by hand."
  fi
fi

dry_note=
((DRY_RUN)) && dry_note=' (DRY RUN: nothing will be changed)'
printf '%sTestlab uninstall%s%s\n' "$B" "$N" "$dry_note"

printf '\n%s[1/5] Stop and remove the labd service%s\n' "$B" "$N"
if have systemctl; then
  try systemctl disable --now labd.service
  run rm -f /etc/systemd/system/labd.service
  run rm -rf /etc/systemd/system/labd.service.d
fi

printf '\n%s[2/5] Stop exposing it on the tailnet%s\n' "$B" "$N"
serve_proxy=
if have tailscale; then
  serve_json="$(tailscale serve status --json 2>/dev/null || true)"
  serve_proxy="$(awk -v p=":$HTTPS_PORT\"" 'index($0, p) {f=1} f && /"Proxy"/ {print; exit}' <<<"$serve_json")"
fi
if [[ -n "$serve_proxy" && "$serve_proxy" == *"127.0.0.1:$PORT\""* ]]; then
  try tailscale serve --https="$HTTPS_PORT" off
else
  info "tailscale serve has nothing on port $HTTPS_PORT for labd"
fi
info "If you added the Caddy snippet (labd.Caddyfile) to your Caddy config, remove it yourself."

printf '\n%s[3/5] guacd (browser consoles)%s\n' "$B" "$N"
containers=
if have docker; then
  containers="$(docker ps -a --format '{{.Names}}' 2>/dev/null || true)"
fi
if grep -qx testlab-guacd <<<"$containers"; then
  if [[ -f /usr/local/share/testlab/guacd/compose.yaml ]]; then
    try docker compose -f /usr/local/share/testlab/guacd/compose.yaml down
  else
    try docker rm -f testlab-guacd
  fi
else
  info "no testlab-guacd container"
fi

printf '\n%s[4/5] Firewall unit%s\n' "$B" "$N"
if have systemctl && [[ -f /etc/systemd/system/testlab-docker-user.service ]]; then
  # The live DOCKER-USER rules stay: removing them would cut the internet off every VM on
  # this host, including ones Testlab never managed. To remove them anyway:
  #   sudo /usr/local/libexec/testlab/testlab-docker-user --remove   (before running this)
  try systemctl disable testlab-docker-user.service
  run rm -f /etc/systemd/system/testlab-docker-user.service
fi
info "The DOCKER-USER rules for virbr+ are left in place so existing VMs keep their network."
have systemctl && run systemctl daemon-reload

printf '\n%s[5/5] Binaries and shared files%s\n' "$B" "$N"
run rm -f /usr/local/bin/labd /usr/local/bin/labctl
run rm -rf /usr/local/libexec/testlab
run rm -rf /usr/local/share/testlab

if ((PURGE)); then
  printf '\n%s--purge: config, data and user%s\n' "$B" "$N"
  run rm -rf -- "$DATA_DIR"
  run rm -rf /etc/labd
  for extra_label_path in "library_dir:$LIB_DIR" "archive_dir:$ARCH_DIR" "db_path:$DB_PATH"; do
    extra_label="${extra_label_path%%:*}"
    extra_path="${extra_label_path#*:}"
    if [[ -n "$extra_path" && "$extra_path" != "$DATA_DIR" && "$extra_path" != "$DATA_DIR"/* ]]; then
      info "Kept external $extra_label ($extra_path); remove it yourself if no longer needed."
    fi
  done
  if [[ "$SVC_USER" == labd ]] && id labd >/dev/null 2>&1; then
    try userdel labd
  else
    info "user '$SVC_USER' kept (install.sh didn't create it); remove it from 'libvirt' with: gpasswd -d $SVC_USER libvirt"
  fi
else
  info "Kept: /etc/labd and $DATA_DIR (database and VM disks). --purge deletes them."
fi

printf '\n%sDone.%s VMs were not touched.\n' "$B" "$N"
