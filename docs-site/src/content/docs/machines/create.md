---
title: Create a machine
description: The New machine wizard, sizes, node placement, quotas, and cluster RAM admission.
---

On **Machines**, press **New machine**. The wizard has four steps: **System**, **Size**, **Software**, **Review and name**.

## System

Every machine is a copy-on-write clone of a **base image** (golden image). The wizard lists only operating systems whose base image is ready and supported by at least one online, non-draining compute node. If no operating systems are ready yet, an admin prepares one on **Images** first.

When [base images made from machines](/docs/images/from-machine/) exist for the chosen system, **Start from** chooses between a fresh catalog base image and a custom image. Custom images show any software packs baked into them.

| System | Ready in (typical) | Opens as |
| --- | --- | --- |
| Ubuntu Server 24.04 | about 1 minute | terminal |
| Ubuntu Desktop 24.04 | about 3 minutes | desktop |
| Windows 11 Pro | about 8 minutes, one restart | desktop |
| Windows 10 Pro 22H2 | about 8 minutes, one restart | desktop |
| Windows Server 2025 / 2022 | about 6 minutes, one restart | desktop |
| macOS 26 (Apple Silicon Tart node) | about 1–2 minutes | desktop |

The wizard's **Ready in** figure is the median of the last ten builds on this cluster (cold image downloads on a new worker node add a one-time pull before cloning).

## Sizes

| Size | Windows | Linux | macOS (Tart) |
| --- | --- | --- | --- |
| Small | 2 vCPU, 4 GB RAM, 64 GB disk | 2 vCPU, 2 GB RAM, 24 GB disk | 4 vCPU, 8 GB RAM, 50 GB disk |
| **Medium** (default) | 4 vCPU, 8 GB RAM, 80 GB disk | 4 vCPU, 4 GB RAM, 40 GB disk | 6 vCPU, 12 GB RAM, 64 GB disk |
| Large | 8 vCPU, 16 GB RAM, 128 GB disk | 8 vCPU, 16 GB RAM, 80 GB disk | 8 vCPU, 16 GB RAM, 80 GB disk |
| Custom | 1–64 vCPU, 512 MB–256 GB RAM, 8 GB–4 TB disk (under **Advanced options**) | same | bounded by node RAM |

Each system enforces a minimum size (Ubuntu Server: 1 vCPU, 1 GB RAM, 8 GB disk; Ubuntu Desktop: 2 vCPU, 4 GB RAM, 25 GB disk; Windows: 2 vCPU, 4 GB RAM, 64 GB disk).

The disk size is a maximum: linked clones store only changes against their base image.

**Advanced options** also sets:

- **Target node & node labels:** leave on **Auto** (scheduler prefers nodes that already cache the base image and balances free RAM and live load) or pin a specific online node. Add **Node labels** (e.g. `gpu`, `region=us-east`; `--node-label` in `labctl create`) to restrict placement to nodes carrying every listed label. The summary sidebar shows live RAM and disk headroom for the selected or best-fit eligible node.
- **Visibility & group:** **Private** by default, or share with a **Group** or **Everyone**. See [visibility and sharing](/docs/machines/sharing/).
- **Tags:** up to 16 lowercase tags (`[a-z0-9._-]`) for fleet filtering (`--tag` in `labctl create`).
- **Network condition:** [offline, isolated, or slow](/docs/machines/network/) (KVM nodes; existing isolated groups pin placement to that group's node).
- **Delete automatically:** optional expiry date (1–365 days; see [Deletes itself](/docs/machines/lifecycle/)).

## Software

Select zero or more [Software Packs](/docs/packs/install/) (and a [Pack Profile](/docs/packs/profiles/) if the pack requires parameters) to install automatically after setup. Packs already baked into a chosen custom base image are flagged to avoid redundant installs.

**Take the clean snapshot** is on by default (KVM nodes). It captures the machine right after OS setup, before post-boot software packs and manual changes, so **Reset to clean** returns to that baseline. If a custom base image already includes baked packs, **clean** includes them too. See [snapshots](/docs/machines/snapshots/).

## Review and name

Names are up to 48 letters, numbers, dots, dashes, or underscores, starting with a letter or number (for example `win11-test`). Set **How many** (up to 10) to create [several identical machines at once](/docs/machines/network/) (`name-1` to `name-N`), spread across eligible nodes unless pinned.

Press **Create machine**. Creation runs asynchronously on the controller and target worker node; closing the page does not cancel it.

## Quotas

Each member has a quota. New members default to 16 vCPU, 32 GB RAM, 400 GB disk, and 3 running machines unless an admin changed **Default quotas**; admins adjust quotas on **Admin → Team**.

- **vCPU, RAM, and running machines** count running machines only (including starting and creating). Stop or hibernate a machine to free them.
- **Disk** counts all non-archived machines, running or stopped.
- A [shared](/docs/machines/sharing/) machine counts against its **owner's** quota (and its **group's** quota if the assigned group has caps), whoever starts it.
- Admins have no quota.

## Node RAM admission

Every create, start, or resume checks free RAM (and optional `max_vms` slots on macOS nodes) on the target compute node after subtracting its **RAM reserve** and pending starts. Admission applies to everyone, admins included. See [capacity and quotas](/docs/admin/capacity/).
