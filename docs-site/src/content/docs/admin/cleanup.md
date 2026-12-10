---
title: Automatic cleanup
description: Admin settings for deleting expired machines and hibernating or stopping idle ones.
---

**Team and capacity → Automatic cleanup** has three settings. All of them only touch machines created in this Testlab (never imported ones), skip machines with a job running, and log every action in the audit log as `system`, with the reason. labd checks once a minute.

| Setting | Default | |
|---|---|---|
| **Delete machines when their date passes** | on | Owners are warned a day before and can change or clear the date. Off: expired machines are kept, and labd only logs which it would delete. |
| **Idle machines timeout (hours)** | 4 | Idle: no open console, no job, no action on it, and guest CPU below 5% average. 0 = never; at most 720. **Keep running** on a machine opts it out. |
| **Idle action** | Hibernate | **Hibernate** saves memory to disk (`managedSave`) so machines hold no RAM or vCPUs and resume where they left off (with guest clock sync on resume). Falls back to **Stop** on nodes that don't support hibernation or when save disk space is low. **Stop** shuts idle machines down cleanly (then powers off on timeout). |

What people see and how they opt out: [Deletes itself and idle hibernation](/docs/machines/lifecycle/).

The same settings over the API: `GET` / `PATCH /api/host/lifecycle` (`expiry_enabled`, `idle_stop_hours`, `idle_action`). They're kept in the database, not in `labd.toml`.

## Details that matter

- A machine is deleted only after labd has seen it expired for 10 minutes, and at least 10 minutes after its date was set. A clock jump restarts these waits.
- Idle time counts from labd's start at the earliest, so an upgrade never stops or hibernates machines right away. Upgrading preserves an explicit admin **Stop** setting while switching untouched defaults to **Hibernate**.
- Idle hibernate saves memory to `/var/lib/libvirt/qemu/save` via libvirt `managedSave` (or `$TART_HOME/vms/<vm>/state.vzvmsave` on macOS Tart nodes when `suspendable = true`) and powers off the VM. If the backend does not support hibernation or `/var/lib/libvirt/qemu/save` is low on disk space, labd automatically falls back to stopping the machine instead of leaving it running. See [Storage → Hibernation save directory](/docs/admin/storage/#hibernation-save-directory) if `/` is small.
- Resuming a hibernated machine checks running quotas and host RAM admission just like starting a stopped machine, then runs a best-effort guest clock sync via QEMU Guest Agent so TLS/auth and ControlUp agent telemetry stay accurate after long hibernation.
- Idle stop asks the machine to shut down, waits `stop_timeout_secs` (180 s by default), then powers it off.
- Sustained guest CPU activity (5% or higher average across the minute-long check interval) counts as use and resets the idle timer. For low-CPU unattended tests, owners turn on **Keep running**.
