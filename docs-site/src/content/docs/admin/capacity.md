---
title: Capacity and quotas
description: Per-node RAM reserves, atomic cluster scheduling, admission control, and per-person quotas.
---

## Per-node RAM admission & scheduling

Every machine create, start, resume, restore-with-start, and base-image build checks free capacity on the target compute node:

> node free RAM − **RAM reserve** − RAM of machines being created/started ≥ machine RAM

Admission applies to everyone, admins included. On Apple Silicon macOS Tart nodes, admission also enforces `max_vms` (`1..=2` concurrent running macOS VMs).

When **Target node** is left on **Auto**, `labd`'s atomic scheduler filters online, non-draining nodes matching the OS and network capabilities, prefers nodes that already cache the requested golden image (`+1000` score), and balances load by free-RAM ratio.

Configure each node's **RAM reserve** (`memory_reserve_mib`) and optional `max_vms` from **Admin → Nodes** (human Admin session; no restart required). **Machines** and `labctl capacity` display live cluster and per-node usage.

## Quotas

Quotas apply per person against the machine's **owner**:

- **vCPU, RAM, and running machines:** count running, starting, and creating machines only (stopped and hibernated machines release them).
- **Disk:** counts all non-archived machines.

New members default to 16 vCPU, 32 GB RAM, 400 GB disk, and 3 running machines unless changed under **Admin → Team and invites → Team defaults**. Adjust individual quotas under **Admin → Team and invites → People and quotas**. Admins have no quota.

## Machine sizes

See [sizes](/docs/machines/create/#sizes). [Idle hibernation and stop](/docs/admin/cleanup/) automatically reclaims node RAM held by forgotten machines.
