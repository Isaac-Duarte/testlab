---
title: Archive and restore
description: Move a machine off a compute node into central storage and restore it onto any compatible node later.
---

Archiving packages a KVM machine's compressed disks, UEFI NVRAM, XML definition, and optional `swtpm` state into a self-contained `.tar` bundle stored in central artifact storage (Cloudflare R2 or `LocalFS` archive directory) and removes the VM from the compute node. Archived machines use zero RAM and do not count against disk quotas.

## Archive

On the machine page in the Web UI, choose **Archive…** (owner or admin; requires a human session — Bearer API tokens receive `403`).

1. The machine shuts down cleanly (use **Force stop** first if it will not shut down).
2. The owning `lab-node` compresses disks (`qemu-img convert -c`), bundles NVRAM, XML, and `swtpm/` into an uncompressed `.tar`, computes SHA-256, and uploads it via resumable 64 MiB parts to central storage.
3. Once promoted with `manifest.json` (keeping guest passwords sealed with `SecretBox`), the VM is removed from the worker node. If removing the exported VM (`RemoveExported`) fails after promotion, Testlab keeps the valid archive intact and reports an actionable warning.

Snapshots are folded into the archived disk; snapshot names stay in the manifest for reference. Archived machines appear under **Machines → Archived**.

Imported machines cannot be archived. On `LocalFS` deployments with a removable archive drive, archiving fails up front if the drive is disconnected (see [Storage](/docs/admin/storage/)).

## Restore (same node or cross-node)

Open the archived machine in the Web UI and press **Restore…** (owner or admin; requires a human session).

- **Cross-node restore:** pick any online, non-draining KVM node. The target node pulls the archive, verifies SHA-256, re-links against its local cached golden image if present, automatically rewrites UEFI OVMF firmware paths for the target host's distro, and restores `swtpm` state best-effort.
- **Start it afterwards** starts the machine once restored (requires free RAM on the target node and a running-machine slot in the owner's quota).
- Restoring checks the owner's disk quota and removes the archive copy once the machine is back.

Deleting an archived machine deletes its central archive object.
