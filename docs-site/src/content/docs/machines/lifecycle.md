---
title: Deletes itself and idle hibernation
description: Automatic expiry and idle hibernation/stop rules, and how to opt out.
---

RAM is the limiting resource on compute nodes. Two automatic lifecycle rules keep forgotten machines from holding capacity. Both touch only Testlab-created machines (never imported ones), skip machines with active jobs, pause safely while a node is offline, and record every action in the audit log as `system`.

## Deletes itself

A machine has no expiry date unless someone sets one. When the date passes, the machine and its snapshots are deleted.

- **Set or change it:** on the machine page (**Set a deletion date**), in the New machine wizard (**Advanced options → Delete automatically**), or with `labctl extend win11-test 7d` (1–365 days; `never` clears it). Owner or admin.
- **Warning:** starting 24 hours before expiry, the card and page display **Deletes itself tomorrow** (or today, with time).
- **Safety waits:** Testlab deletes a machine only after observing it expired for 10 monotonic minutes and at least 10 minutes after the date was set. Clock jumps restart the wait.
- **Archived machines** never auto-delete.

Admins can disable automatic deletion globally on **Admin → Team and invites → Automatic cleanup** (expired machines are then logged only). See [automatic cleanup](/docs/admin/cleanup/).

## Idle hibernate and stop

A running machine unused for the configured timeout (4 hours by default) is **hibernated** or **stopped** based on the cluster idle action:

- **Hibernate (default):** saves guest memory to disk (`managedSave` on KVM; `tart suspend` on macOS when `suspendable = true`) and powers off the VM so it holds zero RAM or vCPUs (disk quota still applies). **Resume** (`Start`) restores open windows and runs a best-effort guest clock sync via the guest agent so TLS, auth, and installed telemetry agents avoid clock skew. **Discard saved state** (`Force stop`) removes the saved memory image and returns the VM to **Stopped**. If a node does not support hibernation or its save directory lacks disk space, idle hibernation automatically falls back to **Stop**.
- **Stop:** requests a clean guest shutdown, then powers off on timeout. Disk and snapshots are preserved.

Hibernate any running machine manually from its page, `labctl hibernate <machine>`, or the `hibernate_machine` MCP tool.

A machine counts as **in use** while:

- a browser console is open;
- a job is running on it;
- someone interacts with it through the UI, `labctl`, or MCP;
- the guest sustains 5% or higher average CPU across the check interval.

For long low-CPU tests, turn on **Keep running** on the machine page or run `labctl keep-running win11-test on` (owner or admin).

Admins configure the timeout (0 = off) and idle action on **Admin → Team and invites → Automatic cleanup**.
