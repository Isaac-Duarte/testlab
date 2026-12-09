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

### Resize a machine (`labctl resize`)

Change a machine's vCPUs, memory, and/or disk size using a size preset (`--size small|medium|large`) or individual flags (`--cpus`, `--memory-gib`, `--disk-gib`). Disks are grow-only; picking a preset with a smaller disk keeps the machine's current disk size. Running machines require `--restart` (which stops, resizes, and starts the machine again):

```sh
# Jump to a preset (wait until finished)
labctl resize win11-test --size large --wait

# Override specific resources on a running machine
labctl resize ubuntu-1 --cpus 4 --memory-gib 8 --restart --wait

# Grow only the disk
labctl resize ubuntu-1 --disk-gib 80 --wait
```

## Guest commands (`exec`, `screenshot`, `cp`)

On any running Testlab-created machine with the guest agent ready, you can run commands, capture the screen, and copy files directly from the CLI (all command executions and file transfers are audited).

### Run commands (`labctl exec`)

Without `--shell`, the first token after `--` is the executable and the rest are passed verbatim as arguments. With `-s` / `--shell`, the command is run through `/bin/sh -lc` on Linux or `powershell.exe -NoProfile -NonInteractive -Command` on Windows. `labctl exec` writes guest stdout/stderr verbatim and exits with the guest command's exit code, so shell scripts can branch on it directly:

```sh
# Linux (direct exec and shell pipeline)
labctl exec ubuntu-1 -- uname -a
labctl exec ubuntu-1 -s -- "systemctl is-active ssh && uptime"

# Windows (PowerShell via --shell)
labctl exec win11-1 -s -- "Get-Service 'ControlUp Agent Manager' | Select-Object Status"

# Custom timeout (1..=600 seconds) and JSON output
labctl exec ubuntu-1 --timeout 120 -s -- "apt-get update"
labctl --json exec ubuntu-1 -- /bin/hostname
```

### Capture a screenshot (`labctl screenshot`)

Saves a PNG of the guest's display to `<machine>-screenshot.png` in the current directory, to `-o <path>`, or streams raw PNG bytes to stdout with `-o -`:

```sh
labctl screenshot win11-1                        # saves ./win11-1-screenshot.png
labctl screenshot win11-1 -o /tmp/desktop.png    # saves to explicit path
labctl screenshot ubuntu-1 -o - | file -         # raw PNG bytes on stdout
```

### Copy files (`labctl cp`)

Copies a single file (up to 16 MiB) between your machine and a guest using `scp`-style `<machine>:<path>` syntax. Use `-` as the local path to push from stdin or pull to stdout:

```sh
# Push local file into Linux or Windows guest
labctl cp ./setup.sh ubuntu-1:/tmp/setup.sh
labctl cp ./configure.ps1 'win11-1:C:\Temp\configure.ps1'

# Pull file from Linux or Windows guest
labctl cp ubuntu-1:/var/log/syslog ./syslog
labctl cp 'win11-1:C:\Temp\out.txt' ./out.txt

# Cap bytes pulled (default 4 MiB, max 16 MiB) or stream to stdout
labctl cp ubuntu-1:/var/log/syslog - --max-bytes 65536
```

## MCP server (`labctl mcp`)

`labctl mcp` runs a stdio Model Context Protocol (MCP) server so AI coding agents can drive Testlab end to end: inspect capacity and catalog entries, create, resize, and manage VMs, take and revert snapshots, make base images, shape network conditions, install/check/collect logs/uninstall the ControlUp agent, run commands inside guests, transfer files, and capture PNG screenshots.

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
