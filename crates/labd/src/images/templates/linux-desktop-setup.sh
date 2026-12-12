#!/bin/bash
# Testlab: turns the Ubuntu Server cloud image into an Ubuntu Desktop base image.
# Run once by cloud-init in the build machine; its exit code goes to
# /var/lib/testlab-setup.done and its output to /var/log/testlab-setup.log.
set -euxo pipefail
export DEBIAN_FRONTEND=noninteractive
apt() {
  apt-get -o DPkg::Lock::Timeout=900 -o Dpkg::Options::=--force-confdef \
    -o Dpkg::Options::=--force-confold "$@"
}

# Don't let the daily apt jobs race the install.
systemctl stop apt-daily.timer apt-daily-upgrade.timer unattended-upgrades.service || true

# Ubuntu's own "minimal installation" desktop: GNOME, GDM, Firefox (snap), NetworkManager,
# plus X11/AT-SPI utilities needed by guest_clipboard (xclip) and guest_ui_tree
# (wmctrl, python3-pyatspi).
# The download takes a while; if Ubuntu publishes an update meanwhile, the version the index
# named is gone (404). So: refresh the index and retry, then install from what's downloaded.
for attempt in 1 2 3 4; do
  if apt update && apt install -y --download-only ubuntu-desktop-minimal xclip wmctrl python3-pyatspi; then break; fi
  if [ "$attempt" = 4 ]; then echo "testlab: couldn't download the desktop packages" >&2; exit 100; fi
  echo "testlab: download failed (attempt $attempt), refreshing the package index and retrying"
  sleep $((attempt * 30))
done
apt install -y ubuntu-desktop-minimal xclip wmctrl python3-pyatspi \
  || { apt update; apt install -y --fix-missing ubuntu-desktop-minimal xclip wmctrl python3-pyatspi; }
# The cloud image's linux-virtual kernel has the virtio display driver; make sure it loads
# at boot so GDM finds a screen on the console.
echo virtio_gpu > /etc/modules-load.d/testlab-display.conf

# NetworkManager owns the NIC on the desktop, so networkd sees it as unmanaged and
# systemd-networkd-wait-online times out after 2 minutes on every boot, holding back
# cloud-init and the guest agent. NetworkManager-wait-online covers network-online.target.
systemctl mask systemd-networkd-wait-online.service

# Sign in automatically as the machine's account ({{USER}}, made by cloud-init on each clone
# before the display manager starts). Xorg: the console works the same either way, and
# Xorg is what remote-support tools on these machines expect.
mkdir -p /etc/gdm3
cat > /etc/gdm3/custom.conf <<'EOF'
# Testlab: automatic sign-in (Show login on the machine page has the password).
[daemon]
AutomaticLoginEnable=true
AutomaticLogin={{USER}}
WaylandEnable=false

[security]

[xdmcp]

[chooser]

[debug]
EOF
systemctl set-default graphical.target

# No screen lock, blanking or suspend while someone tests in the browser console;
# enable toolkit accessibility so AT-SPI exposes desktop UI trees out of the box.
mkdir -p /etc/dconf/profile /etc/dconf/db/local.d
printf 'user-db:user\nsystem-db:local\n' > /etc/dconf/profile/user
cat > /etc/dconf/db/local.d/00-testlab <<'EOF'
[org/gnome/desktop/interface]
toolkit-accessibility=true

[org/gnome/desktop/session]
idle-delay=uint32 0

[org/gnome/desktop/screensaver]
lock-enabled=false
idle-activation-enabled=false

[org/gnome/settings-daemon/plugins/power]
sleep-inactive-ac-type='nothing'
sleep-inactive-battery-type='nothing'
idle-dim=false
EOF
dconf update
cat > /etc/profile.d/testlab-a11y.sh <<'EOF'
export ACCESSIBILITY_ENABLED=1
export QT_ACCESSIBILITY=1
EOF
chmod 0644 /etc/profile.d/testlab-a11y.sh
systemctl mask sleep.target suspend.target hibernate.target hybrid-sleep.target

# No "new Ubuntu release" or "updates available" pop-ups over the desktop: test machines
# keep the release they were made from (seen live: a 26.04 upgrade prompt on first sign-in).
if [ -f /etc/update-manager/release-upgrades ]; then
  sed -i 's/^Prompt=.*/Prompt=never/' /etc/update-manager/release-upgrades
fi
cat > /etc/dconf/db/local.d/01-testlab-updates <<'EOF'
[com/ubuntu/update-notifier]
no-show-notifications=true
regular-auto-launch-interval=uint32 3650

[com/ubuntu/update-manager]
check-dist-upgrades=false
EOF
dconf update

# No first-sign-in wizard ("Welcome to Ubuntu") for new accounts.
mkdir -p /etc/skel/.config
echo yes > /etc/skel/.config/gnome-initial-setup-done

apt clean
echo "testlab desktop setup finished"
