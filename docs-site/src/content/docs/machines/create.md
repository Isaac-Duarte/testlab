---
title: Create a machine
description: The New machine wizard, sizes, quotas and the host's RAM.
---

On **Machines**, press **New machine**. The wizard has four steps: **System**, **Size**, **Agent**, **Review and name**.

## System

Every machine is a linked copy of a **base image** (golden image). The wizard only lists operating systems whose base image is ready; systems that aren't prepared yet (or aren't automated) stay hidden until an admin sets them up on **Images**. If no operating systems are ready yet, the wizard shows a note pointing admins to **Images** (and members to ask an admin).

When [base images made from machines](/docs/images/from-machine/) exist for the chosen system, **Start from** lets you start from a fresh catalog install or one of those images.

| System | Ready in (typical) | Opens as |
| --- | --- | --- |
| Ubuntu Server 24.04 | about 1 minute | terminal |
| Ubuntu Desktop 24.04 | about 3 minutes | desktop |
| Windows 11 Pro | about 8 minutes, one restart | desktop |
| Windows 10 Pro 22H2 | about 8 minutes, one restart | desktop |
| Windows Server 2025 / 2022 | about 6 minutes, one restart | desktop |

The wizard's **Ready in** is how long recent machines of that system took on this host (the median of the last ten). Until a system has some, it shows the typical figure above and adds "longer on a busy host": when the host's disk is busy, a clone can take several times as long.

## Sizes

| Size | Windows | Linux and others |
| --- | --- | --- |
| Small | 2 vCPU, 4 GB RAM, 64 GB disk | 2 vCPU, 2 GB RAM, 24 GB disk |
| **Medium** (default) | 4 vCPU, 8 GB RAM, 80 GB disk | 4 vCPU, 4 GB RAM, 40 GB disk |
| Large | 8 vCPU, 16 GB RAM, 128 GB disk | 8 vCPU, 16 GB RAM, 80 GB disk |
| Custom | 1–64 vCPU, 512 MB–256 GB RAM, 8 GB–4 TB disk (under **Advanced options**) | same |

Each system also has a minimum (Ubuntu Server: 1 vCPU, 1 GB RAM, 8 GB disk; Ubuntu Desktop: 2 vCPU, 4 GB RAM, 25 GB disk; Windows: 2 vCPU, 4 GB RAM, 64 GB disk). **Advanced options** shows it, and a smaller custom size is refused.

The disk size is a maximum. A new machine only stores its changes against the base image, so it starts small.

Each size card shows what it would take from the host's RAM and from your quota. If the size you picked doesn't fit, you can't go on to the next step.

**Advanced options** also sets the machine's [network condition](/docs/machines/network/) and an optional **Delete automatically** date (1–365 days; see [Deletes itself](/docs/machines/lifecycle/)).

## Agent

Pick an [agent profile](/docs/agent/profiles/) to install the ControlUp agent, or **No agent**. Automatic installs (Windows, and Linux when enabled on the profile) run after the clean snapshot. You can also install it later from the machine's **Agent** tab. See [ControlUp agent](/docs/agent/install/).

**Take the clean snapshot** is on by default. It saves the machine right after setup, before the agent and your changes, so **Reset to clean** can return to it. If the [base image already has the agent](/docs/images/from-machine/#the-controlup-agent-in-an-image), clean has it too. See [snapshots](/docs/machines/snapshots/).

## Review and name

Names are up to 48 letters, numbers, dots, dashes or underscores, starting with a letter or number, like `win11-test`. Your own machines need different names. Set **How many** (up to 10) to create [several identical machines at once](/docs/machines/network/) (`name-1` to `name-N`).

Press **Create machine**. You can leave the page: creating continues on the server, and the machine appears on **Machines**.

## Quotas

Each member has a quota. New members get 16 vCPU, 32 GB RAM, 400 GB disk and 3 running machines unless an admin changed the **Team defaults**; admins can change anyone's quota on **Team and capacity**.

- **vCPU, RAM and running machines** count running machines only (also starting and being created). Stop a machine to free them.
- **Disk** counts all your machines, running or stopped, except archived ones.
- A [shared](/docs/machines/sharing/) machine counts against its **owner's** quota, whoever starts it.
- Admins have no quota.

Over quota, the error says which limit, for example "you already have 3 running machines, the limit is 3". Stop or delete a machine, pick a smaller size, or ask an admin.

## The host's RAM

RAM is the host's real limit, and it's shared by everyone. Part of it is held back for other services (the **RAM reserve**, 16 GB by default). A machine is only created or started if its RAM fits in what's left, whoever you are, admin or not. The bar on **Machines** shows current use.

If it doesn't fit, the error says how much is missing: "the host can't fit … of RAM right now". Stop a machine you don't need, pick a smaller size, or try later. Admins: see [capacity](/docs/admin/capacity/).
