---
title: Capacity and quotas
description: The RAM reserve, admission control and per-person quotas.
---

## RAM: the host's real limit

Every machine start (and every create, restore with start, and base image build) is checked against the host's free RAM:

> free RAM − **RAM reserve** − RAM of machines being created or started ≥ the machine's RAM

If it doesn't fit, it's refused with how much is missing. This applies to everyone, admins included. Running machines are never affected.

The **RAM reserve** is held back for everything else on the host (Docker, other services, the OS). It starts at `memory_reserve_mib` from `labd.toml` (16 GB by default). Change it on **Team and capacity → The host → Change** ("RAM held back for other services"), or `PATCH /api/host`. The change is audited and applies to the next start.

The capacity bar on **Machines** and `labctl capacity` show use and what's left.

## Quotas

Quotas are per person and count against the machine's **owner**:

- vCPU, RAM and number of running machines: running machines only;
- disk: every machine except archived ones.

New members get 16 vCPU, 32 GB RAM, 400 GB disk and 3 running machines unless an admin changes that on **Team and capacity → Team defaults → Change** (audited; people who already have a quota keep it). Change someone's quota on **Team and capacity → People and quotas → Edit**. Admins have no quota.

The default for new members can't be changed from the app yet.

## Machine sizes

See [sizes](/docs/machines/create/#sizes). Windows Medium is 8 GB RAM, so a host with 64 GB and the default 16 GB reserve fits about five or six Windows machines running at once. [Idle stop](/docs/admin/cleanup/) frees RAM held by forgotten machines.
