# Storage

> **Canonical operator guide:** [`docs-site/src/content/docs/admin/storage.md`](../docs-site/src/content/docs/admin/storage.md) (served at `/docs/admin/storage/`).

![Artifact Flow — R2 Presigned Pull, Dual-Client SSRF Guard & 64 MiB Multipart Uploads](diagrams/image-and-make-image-flow.svg)

## Developer quick summary

Testlab separates **central canonical artifact storage** (`labd` behind `ArtifactStore`) from **ephemeral compute node storage** (`lab-node`):

- **Cloudflare R2 (`backend = "r2"`, primary):** `object_store` runs on `labd` only. Multi-GiB transfers use 15-minute presigned `GET` (`Range` resume) and fixed `64 MiB` `UploadPart` `PUT` URLs (`goldens/sha256/*`, `library/sha256/*`, `archives/*.tar`, `packs/sha256/*`).
- **`LocalFS` (`backend = "local_fs"`, fallback):** three configured locations — `data_dir` (goldens, pack artifacts, log zips, `.guac` recordings, `.staging/`), `library_dir` (ISOs), and `archive_dir` (archived `.tar` machines and golden backups) — with optional `*_mount` `/proc/self/mountinfo` removable-drive guards and same-host `local_artifact_dir` reflink/sparse cloning.
- **Worker nodes (`lab-node`):** Linux KVM caches read-only goldens under `<node_data_dir>/cache/sha256/<hex>.qcow2` (`0444`, per-`sha256` single-flight locks, `qemu-img info`-checked LRU eviction) and stores VM overlays in `machines/<domain>/` plus hibernation saves in `/var/lib/libvirt/qemu/save`. Apple Silicon macOS nodes use `$TART_HOME` APFS `clonefile` images and `state.vzvmsave`.

For R2 bucket CORS and lifecycle policies, `LocalFS` sizing, removable-drive setup, free-space preflight requirements, hibernation bind-mounts, and `labctl migrate-storage`, see [`docs-site/src/content/docs/admin/storage.md`](../docs-site/src/content/docs/admin/storage.md). For cross-node archive and restore details, see [`docs-site/src/content/docs/machines/archive.md`](../docs-site/src/content/docs/machines/archive.md).
