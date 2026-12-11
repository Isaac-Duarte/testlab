#!/usr/bin/env bash
# Remove the Testlab central controller (`labd` + `labctl`), systemd service, and shared files.
# Keeps `/etc/labd` and controller `data_dir` unless `--purge` is passed.
#
# Never stops, deletes, or touches VMs, and leaves any co-located `lab-node` worker daemon
# untouched (use `sudo lab-node leave` separately to deregister a compute worker).
#
#   sudo deploy/uninstall.sh            (also installed as /usr/local/share/testlab/uninstall.sh)
#   deploy/uninstall.sh --dry-run
#   sudo deploy/uninstall.sh --purge    also delete /etc/labd, controller data_dir, and user labd
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: sudo deploy/uninstall.sh [options]

Remove the Testlab central controller (`labd` + `labctl`), its systemd unit, and shared
deploy files. Keeps `/etc/labd` and controller `data_dir` unless `--purge` is given.
Never touches VMs or a co-located `lab-node` worker (run `lab-node leave` separately).

  --dry-run            Print every step and command; change nothing (no root needed).
  --purge              Also delete /etc/labd, controller data_dir, and the labd system user.
  -h, --help           This help.
EOF
}

DRY_RUN=0
PURGE=0
while (($#)); do
  case "$1" in
    --dry-run) DRY_RUN=1 ;;
    --purge) PURGE=1 ;;
    -h | --help) usage; exit 0 ;;
    *) echo "Unknown option: $1 (see --help)" >&2; exit 64 ;;
  esac
  shift
done

if [[ -t 1 ]]; then B=$'\e[1m' Y=$'\e[33m' R=$'\e[31m' D=$'\e[2m' N=$'\e[0m'; else B= Y= R= D= N=; fi
info() { printf '  %s\n' "$*"; }
warn() { printf '  %s▲ %s%s\n' "$Y" "$*" "$N"; }
die() { printf '\n%s✘ %s%s\n' "$R" "$1" "$N" >&2; [[ -n "${2:-}" ]] && printf '  Fix: %s\n' "$2" >&2; exit 1; }
run() { printf '  %s+ %s%s\n' "$D" "$(printf '%q ' "$@")" "$N"; ((DRY_RUN)) || "$@"; }
try() { run "$@" || warn "(ignored: '$1' failed; probably already removed)"; }
have() { command -v "$1" >/dev/null 2>&1; }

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
DATA_DIR="${DATA_DIR:-/var/lib/testlab}"
DATA_DIR="$(realpath -m -- "$DATA_DIR")"
DATA_DIR="${DATA_DIR%/}"
LIB_DIR="$(toml_get "$CONFIG" library_dir)"
ARCH_DIR="$(toml_get "$CONFIG" archive_dir)"
SVC_USER="$(sed -n 's/^User=//p' /etc/systemd/system/labd.service.d/10-install.conf 2>/dev/null | tail -n 1 || true)"
SVC_USER="${SVC_USER:-labd}"

# Guard against a bad data_dir before removing anything.
if ((PURGE)); then
  unsafe_dir=0
  case "$DATA_DIR" in
    "" | / | /bin | /boot | /dev | /etc | /home | /lib | /lib64 | /mnt | /opt | /proc | /root | /run | /sbin | /srv | /sys | /tmp | /usr | /var | /usr/local | /var/lib)
      unsafe_dir=1
      ;;
  esac
  if ((unsafe_dir)) || [[ "$DATA_DIR" != /*/* ]] || { [[ "$DATA_DIR" == /home/* ]] && [[ "$DATA_DIR" != /home/*/* ]]; }; then
    die "Refusing to delete data_dir '$DATA_DIR'." "Delete it by hand."
  fi
fi

dry_note=
((DRY_RUN)) && dry_note=' (DRY RUN: nothing will be changed)'
printf '%sTestlab controller uninstall%s%s\n' "$B" "$N" "$dry_note"

printf '\n%s[1/4] Stop and remove the labd controller service%s\n' "$B" "$N"
if have systemctl; then
  try systemctl disable --now labd.service
  run rm -f /etc/systemd/system/labd.service
  run rm -rf /etc/systemd/system/labd.service.d
fi

printf '\n%s[2/4] Stop and remove optional Cloudflare Tunnel service%s\n' "$B" "$N"
cf_removed=0
if have systemctl && [[ -f /etc/systemd/system/cloudflared-testlab.service || -d /etc/systemd/system/cloudflared-testlab.service.d ]]; then
  try systemctl disable --now cloudflared-testlab.service
  run rm -f /etc/systemd/system/cloudflared-testlab.service
  run rm -rf /etc/systemd/system/cloudflared-testlab.service.d
  cf_removed=1
fi
if [[ -f /etc/cloudflared/testlab.env || -L /etc/cloudflared/testlab.env ]]; then
  run rm -f /etc/cloudflared/testlab.env
  cf_removed=1
fi
if ((cf_removed)); then
  info "Removed Testlab's cloudflared-testlab.service and /etc/cloudflared/testlab.env (other cloudflared services were left untouched)."
else
  info "no cloudflared-testlab.service or /etc/cloudflared/testlab.env installed"
fi
info "If you added labd.Caddyfile to your Caddy config, remove that snippet yourself."
have systemctl && run systemctl daemon-reload

printf '\n%s[3/4] Standalone guacd (browser consoles)%s\n' "$B" "$N"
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
  info "no standalone testlab-guacd container"
fi

printf '\n%s[4/4] Controller binaries and shared files%s\n' "$B" "$N"
run rm -f /usr/local/bin/labd /usr/local/bin/labctl
run rm -rf /usr/local/share/testlab

if [[ -x /usr/local/bin/lab-node || -f /etc/systemd/system/lab-node.service ]]; then
  info "Co-located lab-node worker and testlab-docker-user helper were left intact."
  info "To deregister and remove the worker service without touching VMs, run: sudo lab-node leave"
else
  run rm -rf /usr/local/libexec/testlab
fi

if ((PURGE)); then
  printf '\n%s--purge: config, controller data, and user%s\n' "$B" "$N"
  run rm -rf -- "$DATA_DIR"
  run rm -rf /etc/labd
  for extra_label_path in "library_dir:$LIB_DIR" "archive_dir:$ARCH_DIR"; do
    extra_label="${extra_label_path%%:*}"
    extra_path="${extra_label_path#*:}"
    if [[ -n "$extra_path" && "$extra_path" != "$DATA_DIR" && "$extra_path" != "$DATA_DIR"/* ]]; then
      info "Kept external $extra_label ($extra_path); remove it yourself if no longer needed."
    fi
  done
  if [[ "$SVC_USER" == labd ]] && id labd >/dev/null 2>&1; then
    try userdel labd
  else
    info "user '$SVC_USER' kept (install.sh didn't create it)"
  fi
  info "PostgreSQL databases and any Cloudflare R2 bucket objects were NOT deleted; remove them separately if desired."
else
  info "Kept: /etc/labd and $DATA_DIR. Pass --purge to delete them."
fi

printf '\n%sDone.%s VMs and worker nodes were not touched.\n' "$B" "$N"
