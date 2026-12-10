# ADR-0002: Product decisions from the prototype review (2026-12-08)

Approved by the product owner ("do what you recommend").

1. **Quotas:** CPU/RAM count running machines only; disk counts all machines. Admins are exempt from quotas (admission control still applies).
2. **Visibility:** everyone can *see* every machine. Only the owner, users the owner shares with, and admins can *open the console* or *change* a machine.
3. **Expiry:** off by default. Reminder 1 day before expiry, then the machine is stopped and kept 7 days (restorable), then deleted with its snapshots.
4. **Bridged "Office LAN" network:** available, admin-only (puts test VMs on the real LAN).
5. **Agent support:** Windows (.msi) and Linux (.deb) first. Fedora/RHEL (.rpm) and macOS (.pkg) are shown as "installer needed" until the owner supplies installers and steps. *(Note: ChromeOS support was later dropped completely.)*
6. **Registration code:** reveal is admin-only and every reveal is audit-logged. Real "where to find it" steps come from the owner.
7. **Docker FORWARD fix:** applied once by the installer via the libvirt network hook (persists across reboots); the app only checks it and shows the fix.
8. **Storage move:** a guided `labctl migrate-storage` command, not a UI button.
9. **Base images:** they can't be deleted while any machine (linked clone) uses them.
10. **Audit log:** shown in local time, with UTC on hover; kept for 1 year by default (WP-23: admins change it under Team defaults; the lifecycle pass deletes older entries).
11. **Help contact:** "Ask an admin", with admin names listed automatically; an optional team channel goes in settings.
12. **Admin-written help text:** the "Where do I find the registration code?" text is a setting an admin edits (Markdown) on the Agent profiles screen, not hard-coded. The same mechanism is used for other org-specific help (team channel, house rules).
13. **Agent install methods per OS:** each OS in an agent profile uses either an *automatic* method (installer file + silent-install command: .msi, .deb, later .rpm/.pkg) or a *guided* method (admin-written step list that the user ticks off on the machine page; Testlab records it as installed when every step is ticked). *(Note: ChromeOS was originally planned as guided, later dropped completely.)*

## 14. Pre-existing VMs are left alone (2026-12-08)

**Decision:** labd does not import VMs that were on the host before Testlab. `import_existing_vms` (default `false`) turns the read-only import back on. The owner's existing VMs (`win11-controlup`, `chromeos-flex`) stay outside Testlab. Team machines come from golden images (WP-09) instead.

**Why:** the owner uses those VMs day to day, and there's nothing to gain from porting them. Leaving them out also means the portal can never show or touch them by mistake.

## Amendment to #2: what sharing allows (2026-12-08, WP-05b)

**Decision:** sharing is team-wide (the machine's `shared` switch), and it means *use*, not just *look*:

| | Owner | Admin | Any member, machine shared | Any member, not shared |
|---|---|---|---|---|
| See it, its snapshots and its activity | yes | yes | yes | yes |
| Open the console, start, stop, restart, take a snapshot | yes | yes | yes | no |
| Delete it, go back to a snapshot, delete a snapshot | yes | yes | no | no |
| Rename it, edit its notes, change its sharing | yes | yes | no | no |
| Cancel a job on it | yes | yes | only jobs they started | only jobs they started |

A shared machine still belongs to its owner: it counts against the owner's quota, whoever starts it (#1). Admins are exempt from quotas both for machines they own and when they start someone else's machine; RAM admission control still applies to everyone.

**Why:** the point of sharing is "use my test machine", e.g. to reproduce a bug on it. Destructive or ownership-level changes stay with the owner so a teammate can't lose the owner's work. Per-person sharing (share with Alice only) isn't built; if it's needed later, the same rules apply per person.

## Amendment to #3: expiry and idle stop (2026-12-08, WP-22)

**Decision:** a machine with a date (set when creating it, on its page, or with `labctl extend`) is deleted with its snapshots when the date passes, through the normal delete job. No stop-and-keep-7-days step: archive the machine instead if it should be kept. Machines still have no date unless someone sets one. Owners see "Deletes itself tomorrow" from a day before (the audit log gets `machine.expiry_warning`); the owner or an admin can change or clear the date. Admins can switch automatic deletion off on the Team page (default on); labd then only logs what it would delete. Running machines idle for `idle_stop_hours` (default 4; 0 = off) are stopped: no open console, no job and no API action on them, never counted from before labd started. "Keep running" on a machine opts it out. Only machines this labd created (ADR-0003 "ours") are ever deleted or stopped this way.

**Why:** RAM is the host's real limit (about 5-6 Windows machines), and forgotten machines hold it. A direct delete is what people expect from "Deletes itself"; archiving covers "keep it, but off the host".

## Amendment to #3: idle hibernation as default (2026-12-10)

**Decision:** `lifecycle.idle_action` defaults to `hibernate` instead of `stop` (still after `idle_stop_hours`, default 4; 0 = off). A database migration upgrades installations still on the untouched default to `hibernate` while preserving explicit admin `stop` choices. When idle hibernation cannot run because the backend does not support it (such as a macOS/Tart node with hibernation disabled) or the host save directory lacks free disk space (`ENOSPC` / capacity preflight), `labd` automatically falls back to stopping the machine instead of leaving it running. Resuming a hibernated machine runs a best-effort guest clock sync via QEMU Guest Agent so TLS, auth, and ControlUp agent telemetry do not suffer clock skew after long hibernation.

**Why:** Idle hibernation frees the same host RAM and vCPU quotas as idle stop while preserving open windows and active sessions across breaks. Automatic fallback to `stop` ensures forgotten machines still release RAM on unsupported nodes or tight root filesystems, and clock sync on resume prevents stale guest clocks from breaking HTTPS or agent reporting.

## UI copy (2026-12-08)

All user-facing copy follows [docs/voice.md](../voice.md): concise product voice for engineers; no "teammate"; infrastructure (originally Tailscale, later Cloudflare Access per [ADR-0006](0006-cloudflare-access-and-remote-mcp.md), and `labd`) named only where the user must act on it.
