---
title: Base images
description: The OS catalog, building golden base images on worker nodes, and content-addressed distribution.
---

Every machine is cloned from a **base image** (golden image) for its operating system. An **Admin** or **Operator** prepares each OS once on **Images**; `labd` stores canonical content-addressed goldens in central artifact storage (Cloudflare R2 / S3 object storage or `LocalFS`), and compute nodes pull and cache them on demand. When object storage is enabled (`storage_backend = "object_store"`), **Images** displays object-storage status and hides controller-local filesystem path imports.

Images can optionally declare **`required_node_labels`** (such as `gpu` or `nested-kvm`) so VMs created from that image automatically schedule only onto matching compute nodes.

![Artifact Flow — R2 Presigned Pull, Dual-Client SSRF Guard & 64 MiB Multipart Uploads](/docs/images/image-and-make-image-flow.svg)

## The catalog

| System | How Testlab gets it | Base image |
| --- | --- | --- |
| **Ubuntu Server 24.04** | **Download** (Ubuntu cloud image, SHA-256 verified) | Ready in a few minutes; no build |
| **Ubuntu Desktop 24.04** | Built on Ubuntu Server 24.04: **Download** that first | **Build base image…**, ~30 minutes unattended on an eligible KVM node |
| **Windows 11** Pro | Upload or register the ISO ([Add your own ISO](/docs/images/register-iso/)) + **Download** `virtio-win` | **Build base image…**, ~15 minutes unattended |
| **Windows 10** Pro 22H2 | Upload or register the ISO + `virtio-win` | **Build base image…**, ~20 minutes |
| **Windows Server 2025 / 2022** Datacenter | Upload or register Microsoft's **evaluation** ISO + `virtio-win` | **Build base image…**, ~20 minutes |
| **macOS 26** (Apple Silicon) | OCI base image (`ghcr.io/cirruslabs/macos-tahoe-base:latest`) on a [macOS Tart node](/docs/admin/mac-nodes/) | Pulled directly by Tart on the Mac node |

`labctl catalog` prints the same table with what is missing for each OS.

## First build (Windows)

Once the ISO and `virtio-win` are ready, press **Build base image…**. `labd` schedules the build onto an eligible KVM worker node with at least 8 GB free RAM and 2× expected golden free disk:

1. The node pulls the ISO and `virtio-win`, builds a node-local `seed.iso` (`0640`), and starts a temporary build VM (`tl-golden-*`, 4 vCPU, 8 GB RAM).
2. Windows installs unattended along with VirtIO drivers, the QEMU Guest Agent, Remote Desktop, and OpenSSH Server.
3. Windows generalizes with `sysprep /generalize /oobe /shutdown /mode:vm`.
4. The node flattens the disk (`qemu-img convert`), computes SHA-256, uploads it via 64 MiB multipart/chunked parts to central storage, warms its own cache, and deletes the temporary build VM.

Every Windows base image and machine includes:

- **Secure Boot enforced** (Microsoft KEK/db certificates) and TPM 2.0 (`swtpm`).
- **No automatic Store app updates**, so [base images made from machines](/docs/images/from-machine/) keep inbox Store apps intact.
- Remote Desktop, QEMU Guest Agent, optional OpenSSH Server, UTC system clock (`RealTimeIsUniversal = 1`), and local administrator `labadmin` with a unique per-machine password.

## Secure Boot

New Windows machines and base-image builds boot with Secure Boot enforced using Microsoft's 2011 and 2023 UEFI certificates. Each Linux KVM `lab-node` auto-detects distro OVMF firmware (`FirmwareSet::detect()`) or generates an enrolled VARS template locally. Existing machines keep their own UEFI variables.

## First build (Ubuntu Desktop)

Once Ubuntu Server 24.04 is downloaded, press **Build base image…** on Ubuntu Desktop 24.04. An eligible KVM node boots a temporary VM from Ubuntu Server, installs `ubuntu-desktop-minimal` with auto-login, clears cloud-init/machine-id/SSH host keys, flattens and hashes the disk, and uploads the ~5.5 GB golden image to central storage.

## Pre-warming worker nodes

By default, each KVM worker pulls a golden image once on first VM creation (single-flight deduplicated, full SHA-256 verified) and caches it in `<node_data_dir>/cache/sha256/`. To eliminate cold-pull wait time on a new worker node, pre-stage images from **Admin → Nodes → Warm image cache…** or `POST /api/nodes/{id}/cache/warm`.

## Deleting an image

Delete images on **Images** in the Web UI (human Admin or Operator session; Bearer API tokens receive `403`). Testlab refuses while any linked-clone machine references the image and names those machines.
