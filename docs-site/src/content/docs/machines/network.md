---
title: Network conditions
description: Test how the ControlUp agent behaves offline, isolated, or on a slow or lossy link.
---

Every machine has a network condition. **Normal** is the default. The others make it easy to see what the ControlUp agent does when the network is missing or bad, without touching the machine itself.

| Condition | What the machine sees |
| --- | --- |
| **Normal** | Internet through the host (NAT). Inbound only through Testlab. |
| **Offline** | An unplugged cable: the network card reports no link. |
| **Isolated** | Only the other machines in its group. No internet, no host, no office network, no DNS. |
| **Slow** | Added latency, jitter, packet loss and a bandwidth cap. |

The desktop and terminal in Testlab keep working in every condition: they don't go over the machine's network. **Open desktop** over RDP and SSH aren't offered while a machine is offline or isolated.

## Change it

- **On the machine page**, under **Network**: **Change network…**, pick one, **Apply**. It takes effect at once, without a restart. **Back to normal** undoes it.
- **When creating**, under **Advanced options → Network** in the New machine wizard.
- **With labctl**: `labctl net win11-test offline`, `labctl net win11-test slow_wan`, `labctl net win11-test slow --delay 200 --loss 2 --rate 1000`, `labctl net win11-test isolated --group lab1`, `labctl net win11-test normal`. `labctl net win11-test` shows the current one, `labctl net-conditions` the presets.

Anyone who can use the machine can change it (the owner, admins, and everyone when it's shared). Every change is in the audit log as **Changed the network**, with the before and after. Machines imported from the host keep their own network.

The condition is kept with the machine: it's applied again after a start, a restart, a reset to a snapshot and a restore from the archive. A stopped machine gets it when it starts. When the condition can't be applied, the machine's card shows the badge with a warning and the page says why.

## Slow networks {#slow}

Presets:

| Preset | Latency | Loss | Bandwidth |
| --- | --- | --- | --- |
| Slow WAN | 300 ms ±20 ms | | 2 Mbit/s |
| Lossy | 40 ms ±10 ms | 5% | |
| Satellite | 600 ms ±50 ms | 0.5% | 10 Mbit/s |
| 3G mobile | 150 ms ±60 ms | 1% | 1 Mbit/s |

**Custom** takes latency up to 5000 ms, jitter up to 1000 ms (and no more than the latency), loss up to 50%, and a bandwidth cap from 64 kbit/s to 1 Gbit/s.

Latency, jitter and loss are applied to traffic going to the machine, so a ping from the machine sees all of the added latency once per round trip. The bandwidth cap applies both ways.

## Isolated groups {#isolated}

Isolated machines with the same **group** name reach each other, whoever owns them. Without a group, a machine reaches its owner's other isolated machines that have no group either. Use a group to put, say, a ControlUp monitor and a few agents on their own network.

Isolated machines still get an address from the host (DHCP), but nothing beyond the group answers. They keep that address when they go back to normal.

## Several machines at once {#batch}

The wizard's **How many** (on Review and name) creates 2 to 10 identical machines named `name-1` to `name-N`, for example to test several agents in the same condition. Quota and host RAM are checked for all of them first: if they don't all fit, nothing is created and the message says how many would. At most half of the host's job slots are used by one batch, so other people's jobs keep running. With labctl: `labctl create agent-test --os ubuntu-24.04-server --count 3 --net offline --wait`.

## For admins {#admins}

Offline and isolated work on every libvirt host: libvirt changes the link state, and an isolated machine gets libvirt's network filter `testlab-isolated-v1` (Ethernet-level rules; the host's firewall and Docker's rules aren't touched).

Slow networks run `tc` on the machine's network device on the host (`vnetN`), which needs `CAP_NET_ADMIN`. The `labd.service` in `deploy/` grants labd that capability and nothing else; re-run `sudo deploy/install.sh` to apply it to an existing install. Without it, the slow options show as not available, and everything else works.
