# Storage: where Testlab keeps things

Testlab keeps files in three places. You set them in `/etc/labd/labd.toml`. The host
page (and `labctl capacity`) shows each one: free space, which disk it's on, and whether it
can be used right now.

| Location | Setting | Holds | Disk |
|---|---|---|---|
| **Data folder** | `data_dir` | Machine disks, golden images (what machines are cloned from), seed discs, build scratch, the database, agent installers and logs | Must be **fast**: NVMe or SSD. Machines run from here |
| **Library** | `library_dir` (default `<data_dir>/images/iso`) | ISOs and installers that Testlab downloads | Anything: a slower or removable drive is fine |
| **Archive** | `archive_dir` (default `<data_dir>/archive`) | Archived machines, golden-image backups | Anything: a slower or removable drive is fine |

ISOs you register from elsewhere (`labctl image add <catalog> /some/file.iso`) stay where
they are. Testlab never moves, changes or deletes them.

Golden images stay in the data folder on purpose. Every machine is a linked clone that
reads its golden image all the time, so a golden image on a slow disk makes every machine
slow.

## Removable drives: the mount check

A drive that is sometimes missing (USB, external, network) gets a **mountpoint** setting:

```toml
archive_dir   = "/srv/labstore/archive"
archive_mount = "/srv/labstore"
library_dir   = "/srv/labstore/library"
library_mount = "/srv/labstore"
```

Before every use (download, archive, restore, delete of an archive, starting a build from
an ISO there), labd checks the location. There's no restart after plugging the drive in.
The checks are:

1. The mountpoint folder exists.
2. **Something is mounted on it.** labd looks it up in `/proc/self/mountinfo`. If that file
   can't be read, it compares the folder's device number with its parent's, like
   `mountpoint(1)`.
3. The folder (or, if it doesn't exist yet, its nearest parent) is writable by labd.

If the drive isn't mounted, the location shows as **unavailable** with the reason, and
labd keeps running. Everything that needs the location fails before it starts, with a
message like:

> The storage drive at /srv/labstore isn't connected, so the archive can't be used.
> Plug it in, then run `sudo mount /srv/labstore`. Testlab won't write into the empty folder
> while the drive is missing.

That's what admins see. Members never see host paths or commands: they get "The drive for the
archive isn't connected. Ask an admin to connect it." (and, for a full disk, how much room is
needed but not where).

labd **never writes into the empty mountpoint**. Without this check, an archive written
while the drive is unplugged would quietly fill the system disk, then vanish behind the
drive when it's mounted again.

Without a `*_mount` setting, only the writable check applies. Use that for folders on
disks that are always there.

### Setting up a removable drive

```sh
# 1. The mountpoint, made immutable while empty: nothing (not even root) can create
#    files in it while the drive is unplugged. The mount on top works normally.
sudo mkdir -p /srv/labstore
sudo chattr +i /srv/labstore

# 2. /etc/fstab: `nofail` lets the host boot without the drive (labd then reports it as
#    unavailable). Use the filesystem's UUID (from `lsblk -f`).
UUID=<uuid>  /srv/labstore  ext4  defaults,nofail,x-systemd.device-timeout=10s  0 2

# 3. Mount it, then give Testlab its folders.
sudo mount /srv/labstore
sudo install -d -o labd -g labd /srv/labstore/library /srv/labstore/archive
```

`chattr +i` goes on the **empty mountpoint, while nothing is mounted**. Don't run it on the
mounted drive. The immutable flag would then be set on the drive's root folder instead.

### The systemd sandbox

labd runs with `ProtectSystem=strict`: it may write only to the folders that
`deploy/install.sh` lists in `ReadWritePaths=` (in
`/etc/systemd/system/labd.service.d/10-install.conf`). install.sh reads labd.toml and adds:

- `data_dir`, and the database's folder if `db_path` is elsewhere;
- `library_dir` and `archive_dir` when they're outside data_dir;
- for a location on a removable drive, its **mountpoint** with a `-` prefix
  (`-/srv/labstore`). labd then starts even without the drive, and a drive mounted later
  is writable inside the sandbox.

install.sh creates a location's folder only while its drive is mounted.

**After changing any of these settings, run `sudo deploy/install.sh --skip-build`.**
Otherwise labd gets "read-only file system" errors.

`labctl doctor` checks every location. It checks that the folder exists and is writable by
the labd user, that the drive is mounted if one is configured, and that there's free
space. It warns if the data folder is on a spinning or USB disk.

## Free space is checked before work starts

labd refuses to start work that wouldn't fit. It answers 409 with what's needed, what's
free, and where:

> the Windows 11 base image needs about 49.2 GB free on /srv/controlup/testlab-data
> (Testlab's data folder), but only 30.1 GB is free there

| Work | Where | Needs |
|---|---|---|
| Golden image build | data | Twice the expected golden size (the build VM's disk, then the copy). The expected size is the last build's real size if there was one, else about 22 GiB (Windows) / 6 GiB (Linux). These are the allocated sizes, not the 64 GB virtual disk |
| ISO / cloud image download | library (ISOs) or data (cloud goldens) | The download's size (`Content-Length`, checked again when the download starts) |
| Make a base image from a machine | data | The machine's disk, flattened (its full allocated size), plus its memory size if it is running (the safety snapshot). The image is an independent file under `images/golden/custom-<id>.qcow2`; `labctl make-image <machine> <name>` does the same as the page |
| New machine (linked clone) | data | 4 GiB |
| Archive a machine | archive | Its disks flattened (`qemu-img measure`). The compressed copy is usually smaller |
| Restore a machine | data | Its own changes (if its golden image still exists), else the whole flattened disk |
| Golden backup / restore | archive / data | The image's size |
| Hibernate a machine | libvirt save dir (`/var/lib/libvirt/qemu/save`) | The machine's configured RAM size (idle hibernation falls back to stop if space is low) |

Every check adds a 2 GiB margin.

## Hibernation save directory (`/var/lib/libvirt/qemu/save`)

When a KVM/libvirt VM is hibernated (manually or by the default idle hibernation), libvirt
writes its RAM image via `managedSave` to `/var/lib/libvirt/qemu/save`. That directory is
managed by libvirt, separate from `data_dir`, and on many hosts sits on the `/` root
filesystem rather than the larger NVMe/SSD holding `data_dir`.

- **Sizing:** each hibernated machine uses up to its configured RAM on disk (for example,
  five 8 GB Windows machines take up to ~40 GB while hibernated). Space is reclaimed as soon
  as the machine resumes or its saved state is discarded (`stop --force`).
- **Low-space behaviour:** `labd` checks free space in `/var/lib/libvirt/qemu/save` before
  hibernating. Manual hibernation fails with a capacity error if space is short; idle
  hibernation automatically falls back to stopping the machine so forgotten machines still
  free host RAM. `labctl doctor` also reports low free space there.
- **macOS Tart nodes:** `lab-tart-node` stores suspended RAM images under
  `$TART_HOME/vms/<vm>/state.vzvmsave` (on the Mac node's disk) when `suspendable = true`,
  and falls back to stop on idle if hibernation is disabled.

If `/` is small, bind-mount a directory on your `data_dir` filesystem onto
`/var/lib/libvirt/qemu/save` (preferred over a symlink for AppArmor/SELinux compatibility):

```sh
# Ensure no VMs are currently hibernating or saving state first.
sudo mkdir -p /srv/controlup/testlab-data/libvirt-save /var/lib/libvirt/qemu/save
# Copy any existing saved-state files (if any) and match libvirt's ownership/mode.
sudo rsync -a /var/lib/libvirt/qemu/save/ /srv/controlup/testlab-data/libvirt-save/
sudo chown --reference=/var/lib/libvirt/qemu/save /srv/controlup/testlab-data/libvirt-save
sudo chmod --reference=/var/lib/libvirt/qemu/save /srv/controlup/testlab-data/libvirt-save

# Persist the bind mount in /etc/fstab and mount it:
echo '/srv/controlup/testlab-data/libvirt-save /var/lib/libvirt/qemu/save none bind 0 0' | sudo tee -a /etc/fstab
sudo systemctl daemon-reload && sudo mount /var/lib/libvirt/qemu/save
```

A symlink (`ln -s /srv/controlup/testlab-data/libvirt-save /var/lib/libvirt/qemu/save`) works
on hosts without strict path-based MAC confinement, though a bind mount avoids AppArmor or
SELinux path mismatches. `labd` itself does not write to `/var/lib/libvirt/qemu/save` (QEMU
and libvirtd do), so no `ReadWritePaths=` change in `labd.service` is needed.

## Archiving machines

On the machine's page choose **Archive**. With labctl, run `labctl archive <machine>`. The
machine's owner and admins can do this.

1. The machine is shut down (gracefully; if it won't stop, use Force stop first).
2. Its disks are copied into `<archive_dir>/machines/<name>-<id>-<time>/`, **flattened**
   (no golden image needed to restore) and **compressed**. A `manifest.json` goes with them:
   name, owner, OS, size, the snapshots it had, its local account (the password stays
   encrypted with labd's key, as in the database), and its VM definition.
3. The VM and its disk are removed from the host. The machine stays listed (Machines page →
   **Archived** filter) and uses no RAM. It doesn't count against anyone's disk quota.

Snapshots are folded into the archived disk. The copy is the machine as it was when
archived, and the manifest keeps the snapshot names for reference.

**Restore** (page, or `labctl restore <machine> [--start]`) copies it back into the data
folder. If its golden image still exists, the disk is linked to it again, so the restored
machine takes as little space as before. Then the machine is defined again (same name,
same TPM state, same local account) and optionally started. The archive copy is removed
once the machine is back. Deleting an archived machine deletes its archive.

Golden-image backups are admin-only and CLI-only:

```sh
labctl image backup <image>      # copy a golden image into <archive_dir>/images/
labctl image backups             # list them
labctl image restore <folder>    # put one back (same image id) if it was deleted
```

## Moving a location: `migrate-storage`

To move a location to another folder or disk, for example the data folder to a bigger
NVMe, or the library and archive to a new USB drive:

```sh
sudo systemctl stop labd
sudo labctl migrate-storage --data-dir /srv/media/testlab-data --dry-run   # see the plan
sudo labctl migrate-storage --data-dir /srv/media/testlab-data
sudo deploy/install.sh --skip-build      # lets labd write to the new place; starts labd
labctl doctor
# check your machines, then remove the old copy (the command is printed at the end)
```

Move one location per run: `--data-dir`, `--library-dir` or `--archive-dir`. Add
`--mount /srv/labstore` when the new folder is on a removable drive. `labctl
migrate-storage` runs `labd migrate-storage` and reads `/etc/labd/labd.toml`, unless you
pass `--config`.

**Why offline, as root (and not a job inside labd).** Moving the data folder moves labd's
own database and every machine's disk. The systemd sandbox only lets labd write where it
was allowed when it started. And copying files owned by `labd` and by `qemu` to a new disk
needs root. So labd must be stopped, and install.sh must run again afterwards.

It refuses to start unless:

- labd isn't running;
- for `--data-dir`, every one of this Testlab's machines is shut off. For `--library-dir`,
  the machines using an ISO there must be shut off. Check in the portal before stopping
  labd, or with `virsh list`;
- no VM that isn't this Testlab's (your own VMs, another labd's) uses a file that would
  move;
- the new folder is empty or missing, is outside the old one, is on a mounted drive when
  `--mount` is given, and has room for everything plus 2 GiB. Sizes are allocated sizes,
  so sparse disks count as what they really take;
- for the data folder, qemu can reach it (every parent folder is `o+x`).

Then it:

1. Copies the tree. Like `rsync -aS`, it keeps holes in sparse disks, owners, modes and
   times. Then it compares every file's size and SHA-256 with the original.
2. Runs `qemu-img rebase -u` on every overlay in the copy whose golden image was under the
   old folder. Only the reference changes; no data is touched.
3. Rewrites the paths stored in the database (images, seed discs, archives) and in archive
   manifests. A database outside the moved folder is backed up first
   (`labd.sqlite.pre-migrate-<time>`).
4. Defines each affected VM again with the new paths. Only this Testlab's own VMs are
   redefined. Everything else in their XML stays byte for byte, including the
   `<testlab:machine>` metadata with its instance id, VNC passwords and snapshot metadata.
5. Updates labd.toml in place, keeping your comments, and saves a backup
   (`labd.toml.pre-migrate-<time>`).

If any step fails, it puts everything back: VM definitions, the database and labd.toml. It
removes the partial copy, and the old folder is never changed. The old copy stays until you
remove it yourself.

Not covered: TPM state lives in `/var/lib/libvirt/swtpm` and hibernated VM memory images live
in `/var/lib/libvirt/qemu/save`; neither moves with `migrate-storage`. Files of other
labd instances on this host are never touched; it refuses if one of their VMs uses a file
that would move.

## Example: moving library and archive to an external drive

```sh
# Drive in, find it (e.g. /dev/sdX) and its UUID.
lsblk -f
sudo mkfs.ext4 -L labstore /dev/sdX1            # only if it isn't formatted yet
sudo mkdir -p /srv/labstore && sudo chattr +i /srv/labstore
echo 'UUID=<uuid> /srv/labstore ext4 defaults,nofail,x-systemd.device-timeout=10s 0 2' | sudo tee -a /etc/fstab
sudo systemctl daemon-reload && sudo mount /srv/labstore

sudo systemctl stop labd                             # machines using an ISO must be off
sudo labctl migrate-storage --library-dir /srv/labstore/library --mount /srv/labstore --dry-run
sudo labctl migrate-storage --library-dir /srv/labstore/library --mount /srv/labstore
sudo labctl migrate-storage --archive-dir /srv/labstore/archive --mount /srv/labstore
sudo deploy/install.sh --skip-build                  # ReadWritePaths gets -/srv/labstore; starts labd
labctl doctor                                        # storage checks should be green
# then remove the old copies it printed (e.g. sudo rm -rf /srv/controlup/testlab-data/images/iso)
```

To check the missing-drive behaviour afterwards, run `sudo umount /srv/labstore`. The host
page shows the library and archive as unavailable, a download says "isn't connected", and
labd keeps running. Then `sudo mount /srv/labstore`.
