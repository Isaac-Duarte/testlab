---
title: Storage and Cloudflare R2
description: Central Cloudflare R2 presigned storage, LocalFS fallback with removable-drive guards, worker node caches, hibernation save space, and migrate-storage.
---

Testlab splits storage into **central canonical artifacts** (Cloudflare R2 primary or `LocalFS` fallback on `labd`) and **local worker node storage** (content-addressed image cache and active VM overlays on each `lab-node`).

![Artifact Flow — R2 Presigned Pull, Dual-Client SSRF Guard & 64 MiB Multipart Uploads](/docs/images/image-and-make-image-flow.svg)

## Cloudflare R2 (recommended primary)

Enable R2 (`LABD_ARTIFACTS_BACKEND=r2` or `[artifacts] backend = "r2"`) so `labd` acts as a lightweight metadata/presigning control plane. Store the R2 secret access key in a mode `0600` file via `LABD_ARTIFACTS_SECRET_ACCESS_KEY_FILE` (or `secret_access_key_file` in `labd.toml` on bare metal; inline `LABD_ARTIFACTS_SECRET_ACCESS_KEY` remains available as a fallback outside Docker).

In Docker Compose, keep the R2 secret out of environment variables (`docker inspect`) by pairing `deploy/compose.yaml` with the optional `deploy/compose.r2.yaml` overlay, which mounts `deploy/secrets/labd_artifacts_secret_access_key` (mode `0600`, readable by container UID/GID `10001`) at `/run/secrets/labd_artifacts_secret_access_key` and sets `LABD_ARTIFACTS_SECRET_ACCESS_KEY_FILE`:

```sh
printf '%s\n' '<r2-secret-access-key>' > deploy/secrets/labd_artifacts_secret_access_key
chmod 600 deploy/secrets/labd_artifacts_secret_access_key
docker compose -f deploy/compose.yaml -f deploy/compose.r2.yaml up -d
# Or set COMPOSE_FILE=deploy/compose.yaml:deploy/compose.r2.yaml
```

- **Controller local disk:** only **~1–5 GiB** (PostgreSQL 17, logs, short `.guac` recordings).
- **Direct transfers:** multi-GiB golden images (`goldens/sha256/*`), ISOs (`library/sha256/*`), cross-node archives (`archives/*.tar`), and pack artifacts (`packs/sha256/*`) flow directly between workers/browsers/`labctl` and R2 via 15-minute presigned URLs using fixed **64 MiB** uniform multipart parts (zero WAN hairpin, zero R2 egress fees).
- **Zero S3 crates on workers/CLI:** `object_store` runs on `labd` only; `lab-node` uses its dual-client SSRF boundary (`control_client` with `redirect::Policy::none()` + `object_client` pinned to `Welcome.artifact_storage_origin` with `SafeDnsResolver`) and stream-verifies full-object SHA-256 on every download.

Configure two bucket rules on your R2 bucket:

1. **1-day incomplete multipart lifecycle rule:** set `AbortIncompleteMultipartUpload` to **1 day** (alongside `labd`'s TTL reaper calling `abort_multipart()`).
2. **CORS policy** (required for direct browser ISO and pack uploads; **`ExposeHeaders: ["ETag"]`** is mandatory):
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
| **Data folder** | `data_dir` | Golden images, pack artifacts, log zips, `.guac` recordings, `.staging/` | Fast local SSD/NVMe |
| **Library** | `library_dir` (default `<data_dir>/images/iso`) | Downloaded installer ISOs | Local or removable drive |
| **Archive** | `archive_dir` (default `<data_dir>/archive`) | Archived machines (`.tar`) and base-image backups | Local or removable drive |

Plan **~100–160 GiB** for a minimal 2-Windows + 2-Linux lab, or **~250–500+ GiB** for a full 4-Windows catalog plus custom images and archives. When a Linux KVM `lab-node` is co-located on the same host, setting read-only `local_artifact_dir` lets it verify SHA-256 and clone goldens via `ioctl_ficlone` (btrfs/XFS) or `copy_sparse` without HTTP transfer (symlinks are forbidden).

## Removable drives (`LocalFS`)

Configure a `*_mount` path for external/network drives:

```toml
library_dir   = "/mnt/labstore/library"
library_mount = "/mnt/labstore"
archive_dir   = "/mnt/labstore/archive"
archive_mount = "/mnt/labstore"
```

Before every operation, `labd` verifies `/proc/self/mountinfo` and writability, refusing to write into an empty unmounted folder. Make the empty mountpoint immutable (`sudo chattr +i /mnt/labstore`) before mounting, and re-run `sudo deploy/install.sh --skip-build` on bare-metal systemd installs after changing storage paths.

## Worker node caches & free-space checks

- Each Linux KVM `lab-node` caches immutable golden images under `<node_data_dir>/cache/sha256/<hex>.qcow2` (`0444`), deduplicated with per-`sha256` single-flight locks. Safe LRU eviction checks active VM backing files (`qemu-img info`) so no in-use image is ever evicted.
- Both `labd` (`LocalFS`, tracking upfront in-flight byte reservations) and `lab-node` enforce free-space preflight checks with a **2 GiB** margin before builds, downloads, clones, archives, restores, or hibernation.

## Hibernation save directory

On Linux KVM worker nodes, libvirt writes hibernated VM memory (`managedSave`) to `/var/lib/libvirt/qemu/save`, often on the `/` root filesystem. Each hibernated VM uses up to its configured RAM until resumed or discarded (`Force stop`).

If `/` is small on a KVM worker node, bind-mount a folder on the node's NVMe onto `/var/lib/libvirt/qemu/save`:

```sh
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

Move one location per run (`--data-dir`, `--library-dir`, or `--archive-dir`, plus `--mount <mountpoint>` for removable drives). `migrate-storage` preserves sparse holes, verifies size and SHA-256 on every file, updates PostgreSQL paths and `labd.toml` (with a backup), and rolls back automatically on failure.
