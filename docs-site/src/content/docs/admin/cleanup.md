---
title: Automatic cleanup
description: Admin settings for deleting expired machines and stopping idle ones.
---

**Team and capacity → Automatic cleanup** has two settings. Both only touch machines created in this Testlab (never imported ones), skip machines with a job running, and log every action in the audit log as `system`, with the reason. labd checks once a minute.

| Setting | Default | |
|---|---|---|
| **Delete machines when their date passes** | on | Owners are warned a day before and can change or clear the date. Off: expired machines are kept, and labd only logs which it would delete. |
| **Stop idle machines after (hours)** | 4 | Idle: no open console, no job, no action on it, and guest CPU below 5% average. 0 = never; at most 720. **Keep running** on a machine opts it out. |

What people see and how they opt out: [Deletes itself and idle stop](/docs/machines/lifecycle/).

The same settings over the API: `GET` / `PATCH /api/host/lifecycle` (`expiry_enabled`, `idle_stop_hours`). They're kept in the database, not in `labd.toml`.

## Details that matter

- A machine is deleted only after labd has seen it expired for 10 minutes, and at least 10 minutes after its date was set. A clock jump restarts these waits.
- Idle time counts from labd's start at the earliest, so an upgrade never stops machines right away.
- Idle stop asks the machine to shut down, waits `stop_timeout_secs` (180 s by default), then powers it off.
- Sustained guest CPU activity (5% or higher average across the minute-long check interval) counts as use and resets the idle timer. For low-CPU unattended tests, owners turn on **Keep running**.
