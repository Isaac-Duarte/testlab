---
title: Capacity and quotas
description: Per-node RAM reserves, atomic cluster scheduling, admission control, and per-person quotas.
---

## Per-node RAM admission & scheduling

Every machine create, start, resume, restore-with-start, and base-image build checks free capacity on the target compute node:

> node free RAM − **RAM reserve** − RAM of machines being created/started ≥ machine RAM

Admission applies to everyone, admins included. On Apple Silicon macOS Tart nodes, admission also enforces `max_vms` (`1..=2` concurrent running macOS VMs).

When **Target node** is left on **Auto**, `labd`'s atomic scheduler filters online, non-draining nodes matching the OS, network capabilities, and every **required node label** (combining machine `node_labels`, image `required_node_labels`, and requested packs' `required_node_labels`), prefers nodes that already cache the requested golden image (`+1000` score), and balances load by free-RAM ratio and live CPU/I/O headroom.

Configure each node's **RAM reserve** and optional `max_vms` directly on **Admin → Nodes** (human Admin or Operator session; no restart required — reserves are per-node rather than controller-global). **Machines** and `labctl capacity` display live cluster and per-node usage.

## Quotas

Quotas apply per person against the machine's **owner**:

- **vCPU, RAM, and running machines:** count running, starting, and creating machines only (stopped and hibernated machines release them).
- **Disk:** counts all non-archived machines.

New members default to 16 vCPU, 32 GB RAM, 400 GB disk, and 3 running machines unless changed under **Admin → Team → Default quotas**. Adjust individual quotas under **Admin → Team → People & invites**, and optionally cap aggregate usage per project group under **Admin → Team → Groups**. Admins have no quota.

## Machine sizes

See [sizes](/docs/machines/create/#sizes). [Idle hibernation and stop](/docs/admin/cleanup/) automatically reclaims node RAM held by forgotten machines.
