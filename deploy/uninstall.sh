#!/usr/bin/env bash
# Remove Testlab's service, binaries and plumbing. Keeps /etc/labd and the data directory
# (VM disks, the database) unless --purge. Never stops, deletes or undefines any VM.
#
#   sudo deploy/uninstall.sh            (also installed as /usr/local/share/testlab/uninstall.sh)
#   deploy/uninstall.sh --dry-run
#   sudo deploy/uninstall.sh --purge    also delete /etc/labd, data_dir and the labd user
set -euo pipefail

DRY_RUN=0
PURGE=0
HTTPS_PORT=
while (($#)); do
  case "$1" in
    --dry-run) DRY_RUN=1 ;;
    --purge) PURGE=1 ;;
    --https-port) HTTPS_PORT="${2:?--https-port needs a port}"; shift ;;
    -h | --help)
      sed -n '2,8p' "$0" | sed 's/^# \{0,1\}//'
      echo "Options: --dry-run, --purge, --https-port PORT (if install.sh used one)"
      exit 0
      ;;
    *) echo "Unknown option: $1 (see --help)" >&2; exit 64 ;;
  esac
  shift
done

if [[ -t 1 ]]; then B=$'\e[1m' G=$'\e[32m' Y=$'\e[33m' R=$'\e[31m' D=$'\e[2m' N=$'\e[0m'; else B= G= Y= R= D= N=; fi
info() { printf '  %s\n' "$*"; }
ok() { printf '  %s✔%s %s\n' "$G" "$N" "$*"; }
warn() { printf '  %s▲ %s%s\n' "$Y" "$*" "$N"; }
die() { printf '\n%s✘ %s%s\n' "$R" "$1" "$N" >&2; [[ -n "${2:-}" ]] && printf '  Fix: %s\n' "$2" >&2; exit 1; }
run() { printf '  %s+ %s%s\n' "$D" "$(printf '%q ' "$@")" "$N"; ((DRY_RUN)) || "$@"; }
# Like run, but a failure (e.g. already gone) is only reported.
try() { run "$@" || warn "(ignored: '$1' failed; probably already removed)"; }
have() { command -v "$1" >/dev/null 2>&1; }
toml_get() { [[ -r "$1" ]] && sed -n "s/^[[:space:]]*$2[[:space:]]*=[[:space:]]*\"\\([^\"]*\\)\".*/\\1/p" "$1" | tail -n 1; return 0; }

if [[ $EUID -ne 0 && $DRY_RUN -eq 0 ]]; then
  die "Uninstalling needs root." "sudo $0  (or --dry-run to see what it would do)"
fi

CONFIG=/etc/labd/labd.toml
DATA_DIR="$(toml_get "$CONFIG" data_dir)"
DATA_DIR="${DATA_DIR:-/srv/controlup/testlab-data}"
DATA_DIR="${DATA_DIR%/}"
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
  # Guard against a bad data_dir: it must be at least two levels deep and not a home dir.
  if [[ "$DATA_DIR" != /*/* || "$DATA_DIR" == /home/* && "$DATA_DIR" != /home/*/* || "$DATA_DIR" == /srv/controlup ]]; then
    die "Refusing to delete data_dir '$DATA_DIR'." "Delete it by hand."
  fi
fi

printf '%sTestlab uninstall%s%s\n' "$B" "$N" "$( ((DRY_RUN)) && echo ' (DRY RUN: nothing will be changed)')"

printf '\n%s[1/5] Stop and remove the labd service%s\n' "$B" "$N"
if have systemctl; then
  try systemctl disable --now labd.service
  run rm -f /etc/systemd/system/labd.service
  run rm -rf /etc/systemd/system/labd.service.d
fi

printf '\n%s[2/5] Stop exposing it on the tailnet%s\n' "$B" "$N"
if have tailscale && tailscale serve status --json 2>/dev/null |
  awk -v p=":$HTTPS_PORT\"" 'index($0, p) {f=1} f && /"Proxy"/ {print; exit}' | grep -q "127.0.0.1:$PORT\""; then
  try tailscale serve --https="$HTTPS_PORT" off
else
  info "tailscale serve has nothing on port $HTTPS_PORT for labd"
fi
info "If you added the Caddy snippet (labd.Caddyfile) to your Caddy config, remove it yourself."

printf '\n%s[3/5] guacd (browser consoles)%s\n' "$B" "$N"
if have docker && docker ps -a --format '{{.Names}}' 2>/dev/null | grep -qx testlab-guacd; then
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
  if [[ "$SVC_USER" == labd ]] && id labd >/dev/null 2>&1; then
    try userdel labd
  else
    info "user '$SVC_USER' kept (install.sh didn't create it); remove it from 'libvirt' with: gpasswd -d $SVC_USER libvirt"
  fi
else
  info "Kept: /etc/labd and $DATA_DIR (database and VM disks). --purge deletes them."
fi

printf '\n%sDone.%s VMs were not touched.\n' "$B" "$N"
