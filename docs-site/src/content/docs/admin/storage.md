---
title: Storage
description: Where Testlab keeps files, removable drives, free-space checks and moving a location with migrate-storage.
---

Testlab keeps files in three locations, set in `/etc/labd/labd.toml`. **Team and capacity** and `labctl capacity` show each one: free space, which disk, and whether it can be used now.

| Location | Setting | Holds | Disk |
|---|---|---|---|
| **Data folder** | `data_dir` | Machine disks, base images, the database, agent installers and logs | **Fast** (NVMe or SSD): machines run from here |
| **Library** | `library_dir` (default `<data_dir>/images/iso`) | ISOs and installers Testlab downloads | Anything; a slower or removable drive is fine |
| **Archive** | `archive_dir` (default `<data_dir>/archive`) | Archived machines, base image backups | Anything; a slower or removable drive is fine |

Base images stay in the data folder on purpose: every machine reads its base image all the time. ISOs you [add from elsewhere](/docs/images/register-iso/) stay where they are.

After changing any of these settings, run `sudo deploy/install.sh --skip-build` (it lets labd write to the new place), then `labctl doctor`.

## Removable drives

Give a location on a drive that's sometimes missing (USB, external, network) a **mountpoint**:

```toml
library_dir   = "/mnt/labstore/library"
library_mount = "/mnt/labstore"
archive_dir   = "/mnt/labstore/archive"
archive_mount = "/mnt/labstore"
```

Before every use, labd checks that something is mounted there and that it can write. While the drive is missing, the location shows as **unavailable**, labd keeps running, and anything that needs it is refused up front:

> The storage drive at /mnt/labstore isn't connected, so the archive can't be used. Plug it in, then run `sudo mount /mnt/labstore`. Testlab won't write into the empty folder while the drive is missing.

That's what admins see. Members don't see host paths or commands: they get "The drive for the archive isn't connected. Ask an admin to connect it."

labd never writes into the empty mountpoint (that would fill the system disk, then vanish behind the drive). No restart is needed after plugging it in.

Setting up such a drive:

```sh
sudo mkdir -p /mnt/labstore
sudo chattr +i /mnt/labstore        # on the EMPTY mountpoint: nothing can be written there unmounted
# /etc/fstab, with the UUID from `lsblk -f`; nofail lets the host boot without the drive:
# UUID=<uuid>  /mnt/labstore  ext4  defaults,nofail,x-systemd.device-timeout=10s  0 2
sudo mount /mnt/labstore
sudo install -d -o labd -g labd /mnt/labstore/library /mnt/labstore/archive
```

## Free-space checks

labd refuses work that wouldn't fit, saying what's needed, what's free and where. Every check adds 2 GB.

| Work | Location | Needs |
|---|---|---|
| Base image build | data | Twice the image's size (about 22 GB Windows, 6 GB Linux, or the last build's real size) |
| Download | library (ISOs) or data (cloud images) | The download's size |
| New machine | data | 4 GB |
| Archive a machine | archive | Its disk, flattened |
| Restore a machine | data | Its own changes (if its base image exists), else the whole disk |
| Hibernate a machine | `/var/lib/libvirt/qemu/save` | The machine's configured RAM size (idle hibernation falls back to stop if space is low) |

## Hibernation save directory

Libvirt writes hibernated VM memory images (`managedSave`) to `/var/lib/libvirt/qemu/save`, separate from `data_dir` and often on the `/` root filesystem. Each hibernated machine uses up to its configured RAM on disk until it is resumed or its saved state is discarded (`Force stop`).

If `/` is small, bind-mount a directory on your `data_dir` filesystem onto `/var/lib/libvirt/qemu/save` (preferred over a symlink for AppArmor/SELinux compatibility):

```sh
sudo mkdir -p /srv/controlup/testlab-data/libvirt-save /var/lib/libvirt/qemu/save
sudo rsync -a /var/lib/libvirt/qemu/save/ /srv/controlup/testlab-data/libvirt-save/
sudo chown --reference=/var/lib/libvirt/qemu/save /srv/controlup/testlab-data/libvirt-save
sudo chmod --reference=/var/lib/libvirt/qemu/save /srv/controlup/testlab-data/libvirt-save
echo '/srv/controlup/testlab-data/libvirt-save /var/lib/libvirt/qemu/save none bind 0 0' | sudo tee -a /etc/fstab
sudo systemctl daemon-reload && sudo mount /var/lib/libvirt/qemu/save
```

`labd` checks free space before hibernating (`labctl doctor` also warns if space is low); if save space runs out during idle cleanup, labd falls back to stopping the machine instead of leaving it running. Because libvirtd/QEMU writes the save files rather than `labd`, no `ReadWritePaths=` change is needed.

## Base image backups

Admins, command line only:

```sh
labctl image backup <image>     # copy a base image into <archive_dir>/images/
labctl image backups            # list them
labctl image restore <folder>   # put one back, under its old id, if it was deleted
```

## Moving a location: migrate-storage

To move a location to another folder or disk, use `migrate-storage`; don't copy files by hand (VM definitions, disks and the database point at the old paths).

```sh
sudo systemctl stop labd
sudo labctl migrate-storage --data-dir /mnt/fast/testlab-data --dry-run   # the plan
sudo labctl migrate-storage --data-dir /mnt/fast/testlab-data
sudo deploy/install.sh --skip-build      # lets labd write there, and starts it
labctl doctor
# check your machines, then delete the old copy (the command is printed at the end)
```

One location per run: `--data-dir`, `--library-dir` or `--archive-dir`; add `--mount <mountpoint>` when the new folder is on a removable drive. It reads `/etc/labd/labd.toml` unless you pass `--config`.

It refuses unless labd is stopped, the machines using the files are shut off (all of them for `--data-dir`), no other VM on the host uses a file that would move, and the new folder is empty, outside the old one and has room. Then it copies and verifies every file (keeping sparse disks sparse), re-points disks, the database and the VMs, and updates `labd.toml` (keeping a backup). If anything fails it puts everything back. The old copy stays until you delete it.
