# testlab: generalize a Linux build machine
# Run by labd in the build machine (WP-12) right before it becomes a golden image: every
# clone must get its own identity. cloud-init runs again on each clone (new instance id from
# its seed disc): host name, the machine's account, fresh SSH host keys, the network.
set -e
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
systemctl stop unattended-upgrades.service apt-daily.timer apt-daily-upgrade.timer 2>/dev/null || true
cloud-init clean --logs --seed
rm -f /etc/netplan/50-cloud-init.yaml
# An empty machine-id: systemd makes a new one on each clone's first boot.
truncate -s 0 /etc/machine-id
rm -f /var/lib/dbus/machine-id
ln -sf /etc/machine-id /var/lib/dbus/machine-id
rm -f /var/lib/systemd/random-seed
# cloud-init writes new host keys on each clone (ssh_deletekeys/ssh_genkeytypes).
rm -f /etc/ssh/ssh_host_*
rm -f /var/lib/testlab-setup.done
rm -f /root/.bash_history
apt-get clean
journalctl --rotate >/dev/null 2>&1 || true
journalctl --vacuum-time=1s >/dev/null 2>&1 || true
rm -rf /var/log/journal/*/ /tmp/* /var/tmp/* 2>/dev/null || true
fstrim -a >/dev/null 2>&1 || true
sync
# Power off once this script has answered.
systemd-run --on-active=3 /bin/systemctl poweroff >/dev/null
echo generalized
