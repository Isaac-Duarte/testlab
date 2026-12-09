---
title: labctl and doctor
description: Check the host, and drive Testlab from the command line.
---

`labctl` is installed next to `labd`. It does two things: `labctl doctor` checks the host directly, and every other command calls labd's API. The full list is in the [labctl reference](/docs/reference/labctl/).

## labctl doctor

```sh
labctl doctor          # human-readable, with a "Fix:" line for anything that isn't right
sudo labctl doctor     # also checks Docker's firewall rules (needs root to read them)
labctl --json doctor   # for scripts
```

Exit code: 0 all passed, 1 warnings only, 2 at least one failure. `deploy/install.sh` runs it first and stops on failures.

It checks: CPU virtualization and `/dev/kvm`; libvirt, the `libvirt` group and the default VM network; swtpm and UEFI firmware (Secure Boot); `qemu-img` and `xorriso`; the firewall rules that let machines reach the internet with Docker installed; Tailscale and Docker; free disk space and each storage location; host memory; and whether labd answers.

It reads `data_dir`, `library_dir` and `archive_dir` from `/etc/labd/labd.toml` (`--config` for another file).

## Using the API from labctl

labd knows callers by their Tailscale identity, so labctl must reach it **through the tailnet address**:

```sh
export LABCTL_URL=https://testlab.example.ts.net:7610
labctl me
labctl machines
labctl start win11-test
labctl snapshot win11-test before-update --wait
```

On the host itself, `http://127.0.0.1:7610` (the default) has no Tailscale identity and gets "Couldn't identify you"; use the tailnet address there too.

Machines are named by name, id or id prefix. `--json` prints raw JSON. Commands that start a job return once it's queued; `--wait` waits for it (up to 30 minutes, 3 hours for base image builds).

`labctl delete win11-test` deletes a machine with its snapshots. Like the web UI, it asks you to type the machine's name; in a script, pass `--yes` instead (without a terminal and without `--yes` it refuses).

Admin-only commands (images, backups) need an admin's identity, like the web UI.

## MCP server (`labctl mcp`)

`labctl mcp` runs a stdio Model Context Protocol (MCP) server so AI coding agents can drive Testlab end to end: inspect capacity and catalog entries, create and manage VMs, take and revert snapshots, make base images, shape network conditions, install/check/collect logs/uninstall the ControlUp agent, run commands inside guests, transfer files, and capture PNG screenshots.

Pass `--prefix` (for example `--prefix e2e-`) to isolate the AI agent to its own machines: `create_machine` refuses names without the prefix, every machine-targeting tool refuses non-prefixed or imported machines, and `list_machines` filters to prefixed machines by default.

Example MCP client configuration (Claude Code, Cursor, etc.):

```json
{
  "mcpServers": {
    "controlup-lab": {
      "command": "labctl",
      "args": ["mcp", "--url", "https://testlab.example.ts.net:7610", "--prefix", "e2e-"]
    }
  }
}
```

Or omit `--url` and set `LABCTL_URL` in the server's `env`. Only JSON-RPC frames are written to stdout; diagnostics go to stderr.
