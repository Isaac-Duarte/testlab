---
title: Storage and Cloudflare R2
description: Central Cloudflare R2 presigned storage, LocalFS fallback with removable-drive guards, worker node caches, hibernation save space, and migrate-storage.
---

Testlab splits storage into **central canonical artifacts** (Cloudflare R2 primary or `LocalFS` fallback on `labd` behind `ArtifactStore`) and **ephemeral worker node storage** (content-addressed image cache and active VM overlays on each `lab-node`).

![Artifact Flow — R2 Presigned Pull, Dual-Client SSRF Guard & 64 MiB Multipart Uploads](/docs/images/image-and-make-image-flow.svg)

## Cloudflare R2 (recommended primary)

Enable R2 (`LABD_ARTIFACTS_BACKEND=r2` or `[artifacts] backend = "r2"`) so `labd` acts as a lightweight metadata and presigning control plane (`object_store` runs on `labd` only — `lab-node` and `labctl` have zero S3 dependencies). Store the R2 secret access key in a mode `0600` file via `LABD_ARTIFACTS_SECRET_ACCESS_KEY_FILE` (or `secret_access_key_file` in `labd.toml` on bare metal; inline `LABD_ARTIFACTS_SECRET_ACCESS_KEY` remains available as a fallback outside Docker).

In Docker Compose, keep the R2 secret out of environment variables (`docker inspect`) by pairing `deploy/compose.yaml` with the optional `deploy/compose.r2.yaml` overlay, which mounts `deploy/secrets/labd_artifacts_secret_access_key` (mode `0600`, readable by container UID/GID `10001` — e.g. `sudo chown 10001:10001` on standard Linux Docker hosts) at `/run/secrets/labd_artifacts_secret_access_key` and sets `LABD_ARTIFACTS_SECRET_ACCESS_KEY_FILE`:

```sh
printf '%s\n' '<r2-secret-access-key>' > deploy/secrets/labd_artifacts_secret_access_key
chmod 600 deploy/secrets/labd_artifacts_secret_access_key
docker compose -f deploy/compose.yaml -f deploy/compose.r2.yaml up -d
# Or set COMPOSE_FILE=deploy/compose.yaml:deploy/compose.r2.yaml
```

- **Controller local disk:** only **~1–5 GiB** (PostgreSQL 17, logs, short `.guac` console recordings).
- **Content-addressed keys:**
  - Golden base images: `goldens/sha256/<hex>.qcow2`
  - Installer ISOs: `library/sha256/<hex>.iso` (or `library/uploads/<upload_id>.iso` for ≥ 5 GiB browser uploads)
  - Cross-node machine archives: `archives/<id>.tar`
  - Software pack artifacts: `packs/sha256/<hex>` (ref-counted GC)
- **Direct transfers (zero WAN hairpin, zero R2 egress fees):**
  - Worker downloads hit `GET /api/node/artifacts/{sha256}` → `302` to a 15-minute presigned R2 `GET` URL (with full HTTP `Range` resume).
  - Multi-GiB uploads (`MakeImage`, catalog builds, archives, browser/CLI ISOs, pack artifacts) use fixed **64 MiB** uniform parts (`upload_sessions.part_size_bytes`, satisfying R2 error rule `10048`, up to 640 GiB) with 15-minute presigned `UploadPart` `PUT` URLs.
- **Dual-client SSRF boundary:** `lab-node` isolates `control_client` (Bearer `labnode_...`, `redirect::Policy::none()`) from `object_client` (zero auth headers, pinned to `Welcome.artifact_storage_origin` with `SafeDnsResolver`) and stream-verifies full-object SHA-256 on every download.

Configure two bucket rules on your R2 bucket:

1. **1-day incomplete multipart lifecycle rule:** set `AbortIncompleteMultipartUpload` to **1 day** (belt-and-suspenders alongside `labd`’s periodic `upload_sessions` TTL reaper calling `abort_multipart()`).
2. **CORS policy** (required for direct browser ISO and pack uploads; never use `"*"` for `AllowedOrigins`, and **`ExposeHeaders: ["ETag"]`** is mandatory):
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

## `LocalFS` fallback (air-gapped or single-host LAN)

Leave `backend = "local_fs"` when running air-gapped or on a single LAN host without R2. `labd` stores canonical artifacts in three locations configured in `/etc/labd/labd.toml`:

| Location | Setting | Holds | Disk |
| --- | --- | --- | --- |
| **Data folder** | `data_dir` | Golden images, pack artifacts, diagnostic log zips, `.guac` recordings, `.staging/` | Fast local SSD/NVMe |
| **Library** | `library_dir` (default `<data_dir>/images/iso`) | Downloaded installer ISOs | Local or removable drive |
| **Archive** | `archive_dir` (default `<data_dir>/archive`) | Archived machines (`.tar`) and base-image backups | Local or removable drive |

- **Sizing (`LocalFS` only):** plan **~100–160 GiB** for a minimal 2-Windows + 2-Linux lab, or **~250–500+ GiB** for a full 4-Windows catalog plus custom images, compressed archives, and up to 25 GiB of in-flight `.staging/` space.
- **Transfers and reservations:** downloads stream via `tower-http` `ServeFile` (`200`/`206` HTTP `Range`). Uploads stream ≤ 64 MiB chunks into per-target `.staging/<upload_id>.part` directories on the same filesystem/mount (avoiding cross-mount `EXDEV`), subtracting upfront reserved bytes from `statvfs` free space so concurrent transfers cannot race to `ENOSPC`.
- **Same-host fast path (`local_artifact_dir`):** when a Linux KVM `lab-node` runs on the same host as a `LocalFS`-backed `labd`, configuring read-only `local_artifact_dir` lets it verify SHA-256 and clone goldens via `rustix::fs::ioctl_ficlone` (zero-duplication reflink on btrfs/XFS across UIDs and bind mounts) or `copy_sparse` (ext4) without HTTP transfer. Symlinks are forbidden so QEMU backing chains never point outside the node’s cache.

## Removable drives (`LocalFS`)

Configure a `*_mount` path for external or network drives that may be unplugged:

```toml
library_dir   = "/mnt/labstore/library"
library_mount = "/mnt/labstore"
archive_dir   = "/mnt/labstore/archive"
archive_mount = "/mnt/labstore"
```

Before every use, `labd` checks `/proc/self/mountinfo` (falling back to device-ID comparison) and writability. If the drive is unplugged, the location shows as **unavailable**, `labd` keeps running, and operations targeting it fail up front without writing into an empty mountpoint. No restart is required after re-mounting.

```sh
# Make the EMPTY mountpoint immutable before mounting so nothing can write into it unmounted:
sudo mkdir -p /mnt/labstore
sudo chattr +i /mnt/labstore
# /etc/fstab (use UUID from `lsblk -f`):
# UUID=<uuid>  /mnt/labstore  ext4  defaults,nofail,x-systemd.device-timeout=10s  0 2
sudo mount /mnt/labstore
sudo install -d -o labd -g labd /mnt/labstore/library /mnt/labstore/archive
```

On bare-metal systemd installs (`ProtectSystem=strict`), re-run `sudo deploy/install.sh --skip-build` after changing `data_dir`, `library_dir`, `archive_dir`, or `*_mount` so `ReadWritePaths=` updates.

## Worker node caches & free-space checks

Each compute node stores only its own active VMs, build scratch, and a content-addressed read-only image cache:

- **Linux KVM (`<node_data_dir>`, fast NVMe/SSD):**
  - `cache/sha256/<hex>.qcow2` (mode `0444`): pulled on demand on first VM creation, deduplicated via per-`sha256` single-flight locks, and stream-verified for full-object SHA-256 before atomic rename. Pre-warm nodes via **Admin → Nodes → Warm image cache…** (`POST /api/nodes/{id}/cache/warm`).
  - `machines/<domain>/`: `disk0.qcow2` (linked clone overlay), `VARS.qcow2` (UEFI NVRAM), and ephemeral `seed.iso` (`0640`, generated node-locally from `SeedSpec` and deleted with the VM).
  - **Safe LRU eviction:** holds the per-`sha256` lock and checks local VM backing chains (`qemu-img info`) so an image in use by any running, stopped, or hibernated VM is never evicted.
- **Apple Silicon macOS (`$TART_HOME`, APFS):**
  - OCI base images (`tart pull`) cloned near-instantly via APFS `clonefile`, plus `$TART_HOME/vms/<vm>/state.vzvmsave` when `suspendable = true`.

Both `labd` (`LocalFS` + upfront reservations) and `lab-node` (local disk + save directory) refuse work that would not fit, adding a **2 GiB** safety margin:

| Operation | Where | Required free space |
| --- | --- | --- |
| Golden image build | Target KVM node | ~2× expected golden size (~22 GiB Windows / ~6 GiB Linux, or last build size) |
| Custom `MakeImage` | Owning KVM node | Flattened disk size + RAM size if running (for `before-base-image` snapshot) |
| New machine (linked clone) | Target node | 4 GiB (+ uncached golden size on cache miss; 20 GiB min on macOS Tart) |
| Cross-node archive | Owning KVM node + central store | Up to ~2× compressed archive size during `.tar` pack on node; compressed size centrally |
| Cross-node restore | Target KVM node | Unpacked disk size (re-linked to cached golden if `sha256` matches) |
| Hibernate (`managedSave`) | Node `/var/lib/libvirt/qemu/save` (or Tart APFS) | Machine’s configured RAM size (idle hibernation falls back to stop if low) |

For cross-node archiving and restore workflows, see [Archive and restore](/docs/machines/archive/).

## Hibernation save directory

On Linux KVM worker nodes, libvirt writes hibernated VM memory (`managedSave`) to `/var/lib/libvirt/qemu/save`, often on the `/` root filesystem rather than the larger NVMe holding `<node_data_dir>`. Each hibernated VM uses up to its configured RAM until resumed or discarded (**Force stop**).

If `/` is small on a KVM worker node, bind-mount a directory on the node’s NVMe onto `/var/lib/libvirt/qemu/save` (preferred over a symlink for AppArmor/SELinux compatibility):

```sh
# Run on the Linux KVM worker node while no VMs are hibernating:
sudo mkdir -p /var/lib/testlab-node/libvirt-save /var/lib/libvirt/qemu/save
sudo rsync -a /var/lib/libvirt/qemu/save/ /var/lib/testlab-node/libvirt-save/
sudo chown --reference=/var/lib/libvirt/qemu/save /var/lib/testlab-node/libvirt-save
sudo chmod --reference=/var/lib/libvirt/qemu/save /var/lib/testlab-node/libvirt-save
echo '/var/lib/testlab-node/libvirt-save /var/lib/libvirt/qemu/save none bind 0 0' | sudo tee -a /etc/fstab
sudo systemctl daemon-reload && sudo mount /var/lib/libvirt/qemu/save
```

`lab-node doctor` checks free space in `/var/lib/libvirt/qemu/save`; idle hibernation falls back to **Stop** if save space runs low.

## Base image backups

Admins can back up and restore golden images from the **Images** page in the Web UI on `LocalFS` archives (backup and restore mutations require a human Admin session; Bearer API tokens receive `403`, while `labctl image backups` provides read-only listing).

## Moving a location: migrate-storage

On bare-metal `LocalFS` controllers, move `data_dir`, `library_dir`, or `archive_dir` offline with `migrate-storage`:

```sh
sudo systemctl stop labd
sudo labctl migrate-storage --library-dir /mnt/labstore/library --mount /mnt/labstore --dry-run
sudo labctl migrate-storage --library-dir /mnt/labstore/library --mount /mnt/labstore
sudo deploy/install.sh --skip-build
labctl doctor
```

Move one location per run (`--data-dir`, `--library-dir`, or `--archive-dir`, plus `--mount <mountpoint>` for removable drives). `migrate-storage` preserves sparse holes, verifies size and SHA-256 on every file, updates PostgreSQL paths and `labd.toml` (keeping a timestamped backup), and rolls back automatically on failure.
