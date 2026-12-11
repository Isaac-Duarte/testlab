---
title: Software packs on a machine
description: Install multiple Software Packs on a machine, inspect two-tier health checks, run Day-2 actions, and collect scrubbed diagnostic zips.
---

**Software Packs** install, check, troubleshoot, and uninstall any endpoint agent, monitoring tool, VPN client, or test utility across Windows, Linux, and macOS machines without granting unrestricted `lab:guest` root execution. A machine can have **multiple packs** installed simultaneously (1:N).

![Software Packs & Runbooks Lifecycle](/docs/images/software-packs-lifecycle.svg)

## Install a pack

- **When creating a machine:** select one or more packs (and a [Pack Profile](/docs/packs/profiles/) when the pack has parameters) on the **Software** step of the New machine wizard. Packs install automatically after the **clean** snapshot and before offline/isolated network conditions take effect.
- **On an existing machine:** open the machine's **Software** tab, press **Install pack…**, choose a pack (and profile if required), toggle any install-time options (such as **Start on first boot** for base-image preparation), and press **Install**.
- **CLI & MCP:**
  ```sh
  labctl software install win11-test endpoint-agent --profile prod-us --wait
  labctl software install win11-test endpoint-agent --profile prod-us --opt start_on_first_boot=true --wait
  ```
  Requires `lab:packs` scope (not `lab:guest`).

Before running an automatic install on a KVM node, Testlab takes a **`before-<pack_slug>`** safety snapshot (unless one already exists) so failed installs can be reverted cleanly. On running macOS Tart VMs, live safety snapshots are skipped gracefully.

## Two-tier health checks

Every pack exposes live health on the machine's **Software** tab (and via `labctl software check <machine> <pack>` / MCP `check_pack_health`):

- **Tier 1 (exit codes):** `0` installed & healthy, `1` installed & unhealthy, `2` degraded, `3` not installed.
- **Tier 2 (structured JSON):** packs writing to `$LAB_RESULT_FILE` surface exact version, human summary, `deferred_cleared` status, and up to 32 expandable `checks[]` items (services, registry keys, daemons, package versions).
- **Deferred start:** packs installed with a `defer_start` option show **Installed · starts on next boot** instead of unhealthy until the machine restarts or a health check reports `deferred_cleared = true`.

## Day-2 actions & guided checklists

- **Custom actions:** packs can declare Day-2 actions (for example **Restart service** or **Toggle debug logging**) shown directly on the pack row and invocable via `labctl software action <machine> <pack> <action>` or MCP `run_pack_action`.
- **Guided checklists:** OSes configured with `mode = "guided"` show an admin-authored Markdown checklist on the **Software** tab. Checked steps persist per machine; completing all steps (or pressing **Mark all done**) marks the pack installed.

## Collect scrubbed diagnostic logs

Press **Collect logs** on a pack row (or `labctl software logs <machine> <pack> -o logs.zip` / MCP `collect_pack_logs`). Testlab's 3-layer collector gathers:

1. Declarative `logs.paths` (always including `$LAB_LOG_DIR`; Windows opens locked files with `FileShare::ReadWrite | Delete`, Linux uses `find -xdev`, macOS uses BSD `stat`).
2. OS-native logs (`Get-WinEvent` on Windows, `journalctl -u` on Linux, `/usr/bin/log show` on macOS).
3. Optional custom `logs.script` output written to `$LAB_BUNDLE_DIR/custom/`.

Every collected file and `MANIFEST.txt` is scrubbed in **both UTF-8 and UTF-16LE** (redacting all `secret` and `scrub = true` parameters and guest passwords to `<redacted>`) and packaged into a bounded zip (`200` files, `20 MiB` tail per file, `300 MiB` total).

## Uninstall

Press **Uninstall** on the pack row (or `labctl software uninstall <machine> <pack> --wait`). Post-uninstall runs `health_check` to verify the pack reports `not_installed`.
