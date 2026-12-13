---
title: Automatic cleanup
description: Admin settings for deleting expired machines and hibernating or stopping idle ones across the fleet.
---

**Admin → System → Lifecycle & retention** configures three cluster-wide automatic cleanup settings stored in PostgreSQL (and exposed via `GET` / `PATCH /api/host/lifecycle`). Cleanup touches only Testlab-created machines (never imported ones), skips machines with active jobs, pauses safely for offline nodes, and logs every action as `system` in the audit log.

| Setting | Default | Behavior |
| --- | --- | --- |
| **Delete machines when their date passes** | on | Owners see a warning 24 hours before expiry. Off: expired machines stay and `labd` logs what it would delete. |
| **Idle machines timeout (hours)** | 4 | Idle means no open console, no active job, no API action, and guest CPU below 5% average. `0` disables; max `720`. **Keep running** opts a machine out. |
| **Idle action** | Hibernate | **Hibernate** saves memory (`managedSave` / `tart suspend`) so the machine frees node RAM/vCPUs and resumes with guest clock sync. Falls back to **Stop** if hibernation is unsupported or save disk space is low. **Stop** shuts down cleanly then powers off on timeout. |

User-facing behavior and opt-outs: [Deletes itself and idle hibernation](/docs/machines/lifecycle/).

## Operational details

- Machines are deleted only after being observed expired for 10 monotonic minutes and at least 10 minutes after the date was set; clock jumps restart both waits.
- Idle timers start no earlier than `labd` startup, so controller upgrades never immediately hibernate or stop running machines.
- On Linux KVM nodes, hibernated RAM writes to `/var/lib/libvirt/qemu/save` (see [Hibernation save directory](/docs/admin/storage/#hibernation-save-directory)). On macOS Tart nodes, it writes to `$TART_HOME/vms/<vm>/state.vzvmsave` when `suspendable = true`.
- Resuming a hibernated machine runs a best-effort guest clock sync via the guest agent so TLS, auth, and installed telemetry agents avoid clock skew.
