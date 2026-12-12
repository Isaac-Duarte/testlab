# Storage: Cloudflare R2, LocalFS, and Worker Node Caches

Testlab separates **canonical central artifact storage** (managed by `labd` behind `ArtifactStore`) from **ephemeral compute node storage** (managed locally by each `lab-node` worker).

![Artifact Flow — R2 Presigned Pull, Dual-Client SSRF Guard & 64 MiB Multipart Uploads](diagrams/image-and-make-image-flow.svg)

## Central artifact storage (`labd`)

`labd` supports two central artifact backends configured under `[artifacts]` in `labd.toml` (or `LABD_ARTIFACTS_*` environment variables in `deploy/.env`):

### 1. Cloudflare R2 / S3-compatible object storage (recommended primary)

With `backend = "r2"`, `labd` acts strictly as a metadata and presigning control plane (`object_store` runs on `labd` only — `lab-node` and `labctl` have zero S3 dependencies):

- **Controller local disk:** Only **~1–5 GiB** (PostgreSQL 17, logs, short `.guac` console recordings).
- **Content-addressed keys:**
  - Golden base images: `goldens/sha256/<hex>.qcow2`
  - Installer ISOs: `library/sha256/<hex>.iso` (or `library/uploads/<upload_id>.iso` for ≥ 5 GiB browser uploads)
  - Cross-node machine archives: `archives/<id>.tar`
  - Software pack artifacts: `packs/sha256/<hex>` (ref-counted GC)
- **Direct transfers (zero WAN hairpin, zero egress fees):**
  - Worker downloads hit `GET /api/node/artifacts/{sha256}` → `302` to a 15-minute presigned R2 `GET` URL (with full HTTP `Range` resume).
  - Multi-GiB uploads (`MakeImage`, catalog builds, archives, browser/CLI ISOs, pack artifacts) use fixed **`64 MiB` uniform parts** (`upload_sessions.part_size_bytes`, satisfying R2 error rule `10048`, up to 640 GiB) with 15-minute presigned `UploadPart` `PUT` URLs.
- **Required R2 bucket policies:**
  1. **Lifecycle rule:** Set `AbortIncompleteMultipartUpload` to **1 day** (belt-and-suspenders alongside `labd`'s periodic `upload_sessions` TTL reaper calling `abort_multipart()`).
  2. **CORS policy** (required for direct browser ISO and pack artifact uploads; never use `"*"` for `AllowedOrigins`, and **`ExposeHeaders: ["ETag"]`** is mandatory):
     ```json
     [
       {
         "AllowedOrigins": ["https://testlab.example.com"],
         "AllowedMethods": ["PUT", "GET", "HEAD"],
         "AllowedHeaders": ["content-type", "content-md5"],
         "ExposeHeaders": ["ETag"],
         "MaxAgeSeconds": 3600
       }
     ]
     ```

### 2. `LocalFS` fallback (air-gapped or single-host LAN)

With `backend = "local_fs"` (the default when R2 is not configured), `labd` stores canonical artifacts in three local directories set in `/etc/labd/labd.toml`:

| Location | Setting | Holds | Disk expectation |
|---|---|---|---|
| **Data folder** | `data_dir` | Golden images, pack artifacts, diagnostic log zips, `.guac` console recordings, `.staging/` | Fast local disk (NVMe/SSD) |
| **Library** | `library_dir` (default `<data_dir>/images/iso`) | Downloaded installer ISOs | Local or removable drive |
| **Archive** | `archive_dir` (default `<data_dir>/archive`) | Archived machines (`.tar`) and golden-image backups | Local or removable drive |

- **Sizing (`LocalFS` only):** Plan **~100–160 GiB** for a minimal 2-Windows + 2-Linux lab, or **~250–500+ GiB** for a full 4-Windows catalog plus custom images, compressed archives, and up to 25 GiB of in-flight `.staging/` space.
- **Transfers & reservations:** Downloads stream via `tower-http` `ServeFile` (`200`/`206` HTTP `Range`). Uploads stream ≤ `64 MiB` chunks into per-target `.staging/<upload_id>.part` directories on the same filesystem/mount (avoiding cross-mount `EXDEV`), subtracting upfront reserved bytes from `statvfs` free space so concurrent transfers cannot race to `ENOSPC`.
- **Same-host fast path (`local_artifact_dir`):** When a Linux KVM `lab-node` runs on the same host as a `LocalFS`-backed `labd`, configuring read-only `local_artifact_dir` on `lab-node` lets it verify SHA-256 and clone goldens into its local cache using `rustix::fs::ioctl_ficlone` (zero-duplication reflink on btrfs/XFS across UIDs and bind mounts) or `copy_sparse` (on ext4 across UIDs/mounts). Symlinks are strictly forbidden so QEMU backing chains never point outside the node's cache.

## Removable drives: the mount check (`LocalFS`)

A `LocalFS` location on a drive that may be unplugged (USB, external, network) takes a **mountpoint** setting:

```toml
archive_dir   = "/srv/labstore/archive"
archive_mount = "/srv/labstore"
library_dir   = "/srv/labstore/library"
library_mount = "/srv/labstore"
```

Before every use, `labd` checks `/proc/self/mountinfo` (falling back to device-ID comparison) and writability. If the drive is unplugged, the location shows as **unavailable**, `labd` keeps running, and operations targeting it fail up front without ever writing into an empty mountpoint. No restart is required after re-mounting.

```sh
# Make the EMPTY mountpoint immutable before mounting so nothing can write into it unmounted:
sudo mkdir -p /srv/labstore
sudo chattr +i /srv/labstore
# /etc/fstab (use UUID from `lsblk -f`):
# UUID=<uuid>  /srv/labstore  ext4  defaults,nofail,x-systemd.device-timeout=10s  0 2
sudo mount /srv/labstore
sudo install -d -o labd -g labd /srv/labstore/library /srv/labstore/archive
```

On bare-metal systemd installs (`ProtectSystem=strict`), re-run `sudo deploy/install.sh --skip-build` after changing `data_dir`, `library_dir`, `archive_dir`, or `*_mount` so `ReadWritePaths=` updates.

## Worker node storage (`lab-node`)

Each compute node stores only its own active VMs, build scratch, and a content-addressed read-only image cache:

- **Linux KVM (`<node_data_dir>`, fast NVMe/SSD):**
  - `cache/sha256/<hex>.qcow2` (mode `0444`): pulled on demand on first VM creation (deduplicated via a per-`sha256` single-flight lock, stream-verified for full-object SHA-256 before atomic rename). Admins can pre-warm nodes via **Nodes → Warm cache** (`POST /api/nodes/{id}/cache/warm`).
  - `machines/<domain>/`: `disk0.qcow2` (linked clone overlay), `VARS.qcow2` (UEFI NVRAM), and ephemeral `seed.iso` (`0640`, generated node-locally from `SeedSpec` and deleted with the VM).
  - **Safe LRU eviction:** Holds the per-`sha256` lock and checks local VM backing chains (`qemu-img info`) so an image in use by any running, stopped, or hibernated VM is never evicted.
- **Apple Silicon macOS (`$TART_HOME`, APFS):**
  - OCI base images (`tart pull`) cloned near-instantly via APFS `clonefile`, plus `$TART_HOME/vms/<vm>/state.vzvmsave` when `suspendable = true`.

## Free-space preflight checks

Both `labd` (central `LocalFS` + reservations) and `lab-node` (local disk + save directory) refuse work that would not fit, adding a **2 GiB** safety margin:

| Operation | Where | Required free space |
|---|---|---|
| Golden image build | Target KVM node | ~2× expected golden size (~22 GiB Windows / ~6 GiB Linux, or last build size) |
| Custom `MakeImage` | Owning KVM node | Flattened disk size + RAM size if running (for `before-base-image` snapshot) |
| New machine (linked clone) | Target node | 4 GiB (+ uncached golden size on cache miss; 20 GiB min on macOS Tart) |
| Cross-node archive | Owning KVM node + central store | Up to ~2× compressed archive size during `.tar` pack on node; compressed size centrally |
| Cross-node restore | Target KVM node | Unpacked disk size (re-linked to cached golden if `sha256` matches) |
| Hibernate (`managedSave`) | Node `/var/lib/libvirt/qemu/save` (or Tart APFS) | Machine's configured RAM size (idle hibernation falls back to stop if low) |

## Hibernation save directory (`/var/lib/libvirt/qemu/save`)

On Linux KVM worker nodes, libvirt writes `managedSave` memory images to `/var/lib/libvirt/qemu/save`, which often sits on the `/` root filesystem rather than the larger NVMe holding `<node_data_dir>`. Each hibernated VM uses up to its configured RAM until resumed or discarded (`stop --force`).

If `/` is small on a KVM worker node, bind-mount a directory from the node's NVMe onto `/var/lib/libvirt/qemu/save` (preferred over a symlink for AppArmor/SELinux compatibility):

```sh
# Run on the Linux KVM worker node while no VMs are hibernating:
sudo mkdir -p /var/lib/testlab-node/libvirt-save /var/lib/libvirt/qemu/save
sudo rsync -a /var/lib/libvirt/qemu/save/ /var/lib/testlab-node/libvirt-save/
sudo chown --reference=/var/lib/libvirt/qemu/save /var/lib/testlab-node/libvirt-save
sudo chmod --reference=/var/lib/libvirt/qemu/save /var/lib/testlab-node/libvirt-save
echo '/var/lib/testlab-node/libvirt-save /var/lib/libvirt/qemu/save none bind 0 0' | sudo tee -a /etc/fstab
sudo systemctl daemon-reload && sudo mount /var/lib/libvirt/qemu/save
```

`lab-node doctor` checks free space in `/var/lib/libvirt/qemu/save` and warns if space is tight.

## Cross-node archive & restore

Archiving and restoring machines are human Web UI actions (Bearer API tokens receive `403` on `/api/machines/{id}/archive` and `/restore`):

- **Archive (Archive… on the machine page):** Stops the VM cleanly, compresses disks (`qemu-img convert -c`), packs disks + domain XML + NVRAM + optional `swtpm/` into an uncompressed `.tar` (`tar >= 0.4.45`), computes SHA-256, and uploads `archives/<id>.tar` via 64 MiB multipart/chunked upload. Once promoted with `manifest.json`, the source VM is removed from the worker node. If `RemoveExported` fails after promotion, Testlab keeps the valid archive intact and reports an actionable warning.
- **Restore (Restore… on an archived machine):** Can target **any** online, schedulable KVM node. The target node pulls `archives/<id>.tar`, verifies SHA-256, re-links against its local cached golden if present, rewrites OVMF UEFI loader/VARS paths via `FirmwareSet::detect()` (handling distro path differences across `/usr/share/OVMF` and `/usr/share/edk2/ovmf`), restores `swtpm` state best-effort, and defines the VM.

## Moving a `LocalFS` location (`migrate-storage`)

On bare-metal `LocalFS` controllers, move `data_dir`, `library_dir`, or `archive_dir` offline with `labctl migrate-storage`:

```sh
sudo systemctl stop labd
sudo labctl migrate-storage --library-dir /srv/labstore/library --mount /srv/labstore --dry-run
sudo labctl migrate-storage --library-dir /srv/labstore/library --mount /srv/labstore
sudo deploy/install.sh --skip-build
labctl doctor
```

One location per run (`--data-dir`, `--library-dir`, or `--archive-dir`). `migrate-storage` copies with sparse-hole preservation, verifies size and SHA-256 for every file, updates PostgreSQL paths and `labd.toml` (keeping a timestamped backup), and rolls back automatically on failure.
