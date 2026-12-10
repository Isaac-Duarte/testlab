---
title: Deletes itself and idle hibernation
description: The two things Testlab does to machines on its own, and how to opt out.
---

RAM is the host's real limit: a handful of Windows machines fill it. Two automatic rules keep forgotten machines from holding it. Both only ever touch machines created in Testlab, never imported ones, and never a machine with a job running. Every action is in the audit log, by `system`, with the reason.

## Deletes itself

A machine can have a date. When the date passes, the machine is deleted with its snapshots. Machines have no date unless someone sets one.

- **Set or change it** on the machine page (**Set a deletion date**, then a number of days or **Never**), or with `labctl extend win11-test 7d` (1 to 365 days; `never` clears it). Owner or admin. In the New machine wizard, **Advanced options → Delete automatically** sets one when creating (after 1, 7 or 30 days, or any number from 1 to 365).
- **Warning.** From a day before, the machine's card and page say **Deletes itself tomorrow** (or today, with the time). There's no e-mail.
- **Safety waits.** Testlab only deletes a machine after it has seen it expired for 10 minutes, and at least 10 minutes after the date was set. If the host's clock jumps, every wait starts over. A date changed in the meantime is respected.
- **Archived machines** never delete themselves. A machine restored after its date is deleted about 10 minutes later unless you change the date.
- To keep a machine but free the host, [archive](/docs/machines/archive/) it instead.

Admins can switch automatic deletion off on **Team and capacity → Automatic cleanup**. Expired machines are then kept, and labd only logs which ones it would delete. See [automatic cleanup](/docs/admin/cleanup/).

## Idle hibernate and stop

A running machine that nobody uses for a while (4 hours by default) is either **hibernated** or **stopped**, depending on the host's idle action setting:

- **Hibernate (default):** saves the machine's memory state to disk (`managedSave`) and powers off the VM so it holds no host RAM or vCPUs (disk quota still applies). **Resume** (`Start`) restores the open windows and processes where they left off and syncs the guest clock (best-effort via QEMU Guest Agent) so TLS, auth, and ControlUp agent telemetry stay accurate. **Discard saved state** (`Force stop`) removes the saved memory image and returns it to **Stopped**. If a node doesn't support hibernation (for example a macOS Tart node with hibernation disabled) or the host save directory lacks disk space, idle hibernation automatically falls back to **Stop**.
- **Stop:** asks the guest OS for a clean shutdown, then powers off if it doesn't shut down. Disk and snapshots are kept; start it again any time.

You can also hibernate any running machine manually from its page, card menu, `labctl hibernate <machine>`, or the `hibernate_machine` MCP tool. Until it runs again, an automatically hibernated or stopped machine says **Hibernated after 4 h idle** or **Stopped after 4 h idle** on its card and page.

A machine counts as **in use** while:

- its console is open;
- a job runs on it (creating, snapshot, agent install, …);
- someone acts on it in Testlab or with labctl (start, snapshot, rename, …);
- the guest itself is doing sustained work (5% or higher average CPU across the minute-long check interval).

Sustained guest CPU activity resets the idle countdown automatically, so unattended builds and tests keep running while they're active. Idle time never counts from before labd last started. From an hour before, the card says when it hibernates or stops if still idle.

For long unattended tests that may sit below 5% CPU (such as waiting on timers or external events), turn on **Keep running** on the machine page, or `labctl keep-running win11-test on`. Owner or admin.

Admins set the hours (0 = never) and idle action (**Hibernate** or **Stop**) on **Team and capacity → Automatic cleanup**.
