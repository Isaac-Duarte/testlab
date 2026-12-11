# ADR-0005: Network conditions per machine, and creating several at once (WP-15)

**Context.** A core use case for Testlab is seeing how software and endpoint agents behave when their
network is missing or bad: offline, cut off from the internet alongside a collector, or on
a slow or lossy link. Until now every machine was on the NAT network (`default`) with no
way to change that. People testing software also want several identical machines at once.
*(Extended by [ADR-0007](0007-distributed-nodes-and-postgres.md): `CAP_NET_ADMIN` / `tc` moved to Linux KVM `lab-node` daemons and `isolated` groups are node-pinned.)*

## Network conditions

A machine has one condition, stored with it (`machines.network_condition`, JSON; migration
`0013_wp15.sql`) and shown on its card and page:

| Mode | How (libvirt) | Needs |
| --- | --- | --- |
| `normal` | NAT, as before | - |
| `offline` | `<link state='down'/>` on its interface (live and persistent definition) | nothing beyond libvirt |
| `isolated` | libvirt network filter `testlab-isolated-v1` on its interface, with one `PEERS` parameter per group member's MAC (its own included) | nothing beyond libvirt |
| `slow` | `tc` on the host-side tap (`vnetN`): root `netem` (delay, jitter, loss) with a `tbf` child (rate), plus an ingress `police` filter for the upload cap | `CAP_NET_ADMIN` for labd |

**Contract change (lab-core).** New types `NetworkMode`, `NetworkCondition`, `NetShaping`,
`NetPreset`, `NetLimits`, `NetworkOptions`; `Machine.network_condition` and
`Machine.network_error` (why it isn't in effect); `CreateMachineRequest.network_condition`;
`CreateMachinesRequest`/`Response`. The `Provider` trait gains `nic()` and
`apply_network(plan)` (`NetworkPlan`: link up/down, isolate peers, shaping) with defaults
that refuse anything but normal, so providers that can't do it say so.

**Why a network filter for isolated, not a separate libvirt network.** A separate network
would need a host bridge per group (persistent host networking, DHCP, cleanup), an
interface swap (a hot-unplug of the NIC, which Windows notices as a new adapter), and
Docker's `DOCKER-USER` FORWARD rules (`testlab-docker-user.service`) would need to cover it.
The filter is Ethernet-level only (ebtables via libvirt's nwfilter driver): it accepts ARP,
DHCP to and from the host (so the guest keeps its address and its lease renews), and frames
to or from the group's MACs; everything else is dropped, so the gateway, the internet, the
host, the office LAN and DNS are unreachable. iptables, `DOCKER-USER` and the libvirt
networks are untouched; the filter is updated live (`virDomainUpdateDeviceFlags`) and only
`testlab-` filters are ever replaced (an interface with someone else's filter is refused).
Group: machines with the same `group` name (case-insensitive) whoever owns them; without a
group, the owner's other isolated machines without a group. Members change when a machine
joins or leaves, and every machine of the group is updated.

**Why tc runs in labd, and the privilege.** netem/tbf need `CAP_NET_ADMIN` in the host's
network namespace; libvirt's `<bandwidth>` element only does rate limits (no delay or loss).
Options were (a) `CAP_NET_ADMIN` as an ambient capability for labd, (b) a setuid/sudo helper,
(c) a separate root service. (b) and (c) add an always-on privileged component and a protocol
for something labd already effectively controls: labd is in the `libvirt` group, which is
root-equivalent. (a) adds one capability to the hardened unit (`CapabilityBoundingSet=` and
`AmbientCapabilities=CAP_NET_ADMIN`; `NoNewPrivileges` stays). labd only runs tc on the
tap of a running domain it owns (ADR-0003 class Ours, the tap read from the live domain
XML, validated as `vnet*`/`tap*`), clears only its own qdiscs, and reports `EPERM` with the
fix. Without the capability the slow options are shown as unavailable; offline and isolated
still work. `tc_command` (config/`LABD_TC_COMMAND`) lets tests run tc another way.

**Lifecycle.** The condition is applied by the create job after setup (so cloud-init and the
agent install have a network), and again after start, restart, revert and restore (the tap
name changes on every boot; a revert or restore can bring back an old definition). Delete
forgets it. A background pass every reconcile interval re-applies when the tap changed
(e.g. started outside Testlab). Failures don't fail the job: the machine gets
`network_error`, the card warns, and the next change or boot tries again. Imported machines
and other instances' machines are never touched (`apply_network` refuses non-Ours domains).
Console (VNC/SPICE through labd) never uses the guest network; RDP/SSH endpoints are not
offered while offline or isolated. Who: anyone who can use the machine; audited as
`machine.network` with before and after.

**Latency is one way.** netem on the tap delays traffic *to* the guest, so the guest's RTT
sees the full delay once. Shaping both directions would need an IFB device per machine; not
worth it for agent tests.

## Several at once

`POST /api/machines/batch` with a create request and `count` 2-10 creates `name-1` to
`name-N`. Names, quota (running, vCPU, RAM, disk) and host RAM are checked for all of them
before anything is created; if they don't all fit the answer is 409 with how many would
("Only 2 of 3 fit …", hint "Create 2 instead"). Each machine gets its own create job; a
per-batch semaphore of `max(1, job_workers / 2)` is taken before the global worker permit, so
one batch never takes every worker and other jobs keep moving. Each machine is audited
`machine.create` with `batch: {index, count, base_name}`.

**Consequences.** Deploy change for admins (the capability), a nwfilter defined on the host
(`testlab-isolated-v1`, redefined when its rules change), one more migration.
