---
title: Network conditions
description: Test how software and services behave offline, isolated in a group, or on a slow or lossy link.
---

Every KVM machine has a network condition (**Normal** by default). Switching conditions tests how applications and agents behave when connectivity drops, degrades, or is segmented, without altering guest configuration.

| Condition | What the machine sees |
| --- | --- |
| **Normal** | Internet through the compute node (NAT). Inbound only through Testlab. |
| **Offline** | An unplugged cable: the network interface reports no link. |
| **Isolated** | Only other machines in the same group on the same node. No internet, host, office LAN, or DNS. |
| **Slow** | Added latency, jitter, packet loss, and a bandwidth cap. |

Browser consoles (VNC) travel through the hypervisor rather than the guest network, so they stay reachable in every condition. RDP and SSH consoles are hidden while a machine is offline or isolated.

> **macOS Tart nodes:** `offline`, `isolated`, and `slow` conditions are Linux KVM-only; macOS machines always use normal networking.

## Change it

- **Machine page:** under **Network**, choose **Change network…**, pick a condition, and press **Apply** (takes effect immediately, no restart). **Back to normal** resets it.
- **New machine wizard:** under **Advanced options → Network**.
- **CLI (`labctl`):**
  ```sh
  labctl net win11-test offline
  labctl net win11-test slow_wan
  labctl net win11-test slow --delay 200 --loss 2 --rate 1000
  labctl net win11-test isolated --group lab1
  labctl net win11-test normal
  ```

Anyone who can use the machine can change its network condition. Every change is audit-logged, persisted with the machine, and re-applied automatically across starts, restarts, snapshot reverts, and archive restores.

## Slow networks {#slow}

Built-in presets:

| Preset | Latency | Loss | Bandwidth |
| --- | --- | --- | --- |
| Slow WAN | 300 ms ±20 ms | — | 2 Mbit/s |
| Lossy | 40 ms ±10 ms | 5% | — |
| Satellite | 600 ms ±50 ms | 0.5% | 10 Mbit/s |
| 3G mobile | 150 ms ±60 ms | 1% | 1 Mbit/s |

**Custom** accepts latency up to 5000 ms, jitter up to 1000 ms (not exceeding latency), loss up to 50%, and bandwidth from 64 kbit/s to 1 Gbit/s. Latency, jitter, and loss apply to ingress traffic to the guest (full delay seen once per RTT); bandwidth caps apply in both directions.

## Isolated groups {#isolated}

Isolated machines with the same **group** name reach each other regardless of owner. Without a group name, a machine reaches its owner's other ungrouped isolated machines.

Because `testlab-isolated-v1` uses host-local Layer-2 `ebtables` on the KVM node's bridge, **isolated groups are node-pinned**:

- Creating a machine in an existing isolated group automatically pins placement to that group's node.
- Moving an existing machine on Node B into an isolated group already active on Node A is refused with `409 Conflict` naming the group's node.

Isolated machines still receive a DHCP lease from the node and keep that address when returning to Normal.

## Several machines at once {#batch}

Set **How many** (2 to 10) in the New machine wizard to create identical machines named `name-1` through `name-N`. Quotas and cluster node capacity are verified for all machines up front: if only some fit, none are created and the error reports how many would fit. Batches spread across eligible compute nodes automatically unless pinned to a specific node or isolated group.

```sh
labctl create load-test --os ubuntu-24.04-server --count 3 --net offline --wait
```

## For admins {#admins}

- **Offline & isolated:** work on every Linux KVM `lab-node` via libvirt link-state and the `testlab-isolated-v1` nwfilter (host firewall and Docker rules stay untouched).
- **Slow networks:** execute `tc` (`netem` + `tbf` + ingress `police`) on the KVM worker node's tap device (`vnet*`), requiring `CAP_NET_ADMIN` on **`lab-node.service`** (not on `labd`). `lab-node service install` grants `CAP_NET_ADMIN` automatically, and `lab-node` advertises `net_slow_tc` in its live capabilities.
