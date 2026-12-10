---
title: labctl, doctor and MCP
description: Check the host, drive Testlab from the command line, and connect AI coding agents over remote HTTP MCP or local stdio MCP.
---

`labctl` is installed next to `labd` (and builds cleanly on macOS and Linux for remote use). It does two things: `labctl doctor` checks the host directly, and every other command calls labd's API. The full list is in the [labctl reference](/docs/reference/labctl/).

## labctl doctor

```sh
labctl doctor          # human-readable, with a "Fix:" line for anything that isn't right
sudo labctl doctor     # also checks Docker's firewall rules (needs root to read them)
labctl --json doctor   # for scripts
```

Exit code: 0 all passed, 1 warnings only, 2 at least one failure. `deploy/install.sh` runs it first and stops on failures.

It checks: CPU virtualization and `/dev/kvm`; libvirt, the `libvirt` group and the default VM network; swtpm and UEFI firmware (Secure Boot); `qemu-img` and `xorriso`; the firewall rules that let machines reach the internet with Docker installed; Cloudflare Access (`[auth.cloudflare_access]` JWKS reachability and `cloudflared-testlab`/`cloudflared` service status) and Docker; free disk space and each storage location; host memory; and whether labd answers.

It reads `data_dir`, `library_dir`, `archive_dir`, and `[auth.cloudflare_access]` from `/etc/labd/labd.toml` (`--config` for another file).

## Using the API from labctl

`labctl` authenticates with a **scoped Bearer API token** (`lab_...`) minted in the web portal or on the host with `sudo -u labd labd token create`. When Testlab sits behind Cloudflare Access, also supply a Cloudflare Access Service Token (`CF-Access-Client-Id` and `CF-Access-Client-Secret`):

```sh
export LABCTL_URL=https://testlab.example.com
export LABCTL_TOKEN=lab_...
export CF_ACCESS_CLIENT_ID=<client-id>.access
export CF_ACCESS_CLIENT_SECRET=<client-secret>

labctl me
labctl machines
labctl start win11-test
labctl snapshot win11-test before-update --wait
```

Or save defaults in `~/.config/labctl/config.toml` (mode `0600`):

```toml
url = "https://testlab.example.com"
token = "lab_..."
cf_access_client_id = "<client-id>.access"
cf_access_client_secret = "<client-secret>"
# Optional: extra corporate / proxy root CA bundle (PEM)
# ca_cert = "/path/to/corporate-ca.pem"
```

Flags (`--url`, `--token`, `--cf-client-id`, `--cf-client-secret`) override environment variables, which override `config.toml`.

**Corporate TLS / custom root CAs:** `labctl` trusts the OS native certificate store automatically (via `rustls-platform-verifier`), and merges any additional PEM CA bundle configured via `LABCTL_CA_CERT`, `SSL_CERT_FILE`, `NODE_EXTRA_CA_CERTS`, or `ca_cert` in `config.toml`.

Machines are named by name, id or id prefix. `--json` prints raw JSON. Commands that start a job return once it's queued; `--wait` waits for it (up to 30 minutes, 3 hours for base image builds).

`labctl delete win11-test` deletes a machine with its snapshots. Like the web UI, it asks you to type the machine's name; in a script, pass `--yes` instead (without a terminal and without `--yes` it refuses).

Scoped API tokens enforce their configured scopes (`lab:read`, `lab:vm`, `lab:agent`, `lab:guest`) and optional machine prefix. Human-only admin routes (users, team settings, API tokens, agent profile changes, registration-code reveals, browser consoles, guest passwords, archive/restore, image library admin) return `403` for Bearer tokens; use the web UI signed in via Cloudflare Access for those.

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

## Guest commands (`exec`, `wait-guest`, `screenshot`, `cp`, `unlock`, `send-keys`, `mouse`, `ui-tree`, `clipboard`)

On any running Testlab-created machine with the guest agent ready, you can probe guest readiness (`lab:read`), run commands (including inside the active desktop session), capture screenshots (with optional coordinate grid and crop), copy files, unlock the console desktop, send keyboard or mouse input, inspect the desktop UI tree, and read or write the clipboard directly from the CLI (`lab:guest`; all operations are audited without logging passwords, clipboard contents, or typed text). Newly provisioned Windows clones also standardize on UTC (`RealTimeIsUniversal = 1`) so timestamps match Linux guests and `labd`.

### Run commands (`labctl exec`)

Without `--shell`, the first token after `--` is the executable and the rest are passed verbatim as arguments. With `-s` / `--shell`, the command runs through the OS default shell (`/bin/sh -lc` on Linux, `powershell.exe` on Windows with clean plain-text stderr instead of CLIXML), or pass an explicit shell (`--shell powershell`, `--shell cmd` for direct `cmd.exe /d /s /c` on Windows, or `--shell sh` on Linux). Pass `-i` / `--interactive` to run inside `labadmin`'s active logged-in desktop session instead of the background service session (call `labctl unlock` first if no desktop session is active). `labctl exec` writes guest stdout/stderr verbatim and exits with the guest command's exit code, so shell scripts can branch on it directly:

```sh
# Linux (direct exec and shell pipeline)
labctl exec ubuntu-1 -- uname -a
labctl exec ubuntu-1 -s -- "systemctl is-active ssh && uptime"

# Windows (PowerShell default or clean cmd.exe)
labctl exec win11-1 -s -- "Get-Service 'ControlUp Agent Manager' | Select-Object Status"
labctl exec win11-1 --shell cmd -- "where notepad.exe"

# Run inside the logged-in desktop session (GUI apps, desktop state)
labctl exec win11-1 --interactive -s -- "Start-Process notepad.exe"

# Custom timeout (1..=600 seconds) and JSON output
labctl exec ubuntu-1 --timeout 120 -s -- "apt-get update"
labctl --json exec ubuntu-1 -- /bin/hostname
```

### Wait for guest agent (`labctl wait-guest`)

Polls QGA `guest-ping` until the guest agent is ready (requires `lab:read`; exits `0` when ready or `1` on timeout). Pass `--wait-for-reboot` after triggering a reboot so `labd` waits up to 25s for the guest agent to drop before waiting for it to come back:

```sh
labctl wait-guest win11-1 --timeout 180
labctl wait-guest win11-1 --wait-for-reboot --timeout 240
```

### Capture a screenshot (`labctl screenshot`)

Saves a PNG of the guest's display to `<machine>-screenshot.png` in the current directory, to `-o <path>`, or streams raw PNG bytes to stdout with `-o -`. Pass `--grid` to overlay 50px/100px alignment lines with full-screen pixel coordinate labels, and `--region X,Y,W,H` to crop to a specific rectangle (grid labels still show original full-screen coordinates matching `labctl mouse`):

```sh
labctl screenshot win11-1                                       # saves ./win11-1-screenshot.png
labctl screenshot win11-1 --grid --region 100,100,600,400       # cropped + labeled grid
labctl screenshot win11-1 -o /tmp/desktop.png                   # saves to explicit path
labctl screenshot ubuntu-1 -o - | file -                        # raw PNG bytes on stdout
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

### Unlock the console (`labctl unlock`)

Unlocks or signs into a running machine's graphical console desktop server-side so `labctl screenshot` (or MCP `guest_screenshot`) captures the logged-in desktop instead of a login or lock screen. `labd` reattaches disconnected Windows sessions (`tscon`), unlocks Linux sessions (`loginctl`), or signs in via the virtual keyboard using stored guest credentials without exposing the password:

```sh
labctl unlock win11-1
labctl unlock ubuntu-desktop-1
```

### Send keyboard input (`labctl send-keys`)

Sends named keys/chords (such as `Enter`, `Escape`, `Ctrl+Alt+Delete`, `Win+R`, `Alt+F4`) and/or printable US-ASCII text to a running machine's virtual keyboard (optional `--delay-ms`, 0–500 ms, default 40):

```sh
labctl send-keys win11-1 Enter
labctl send-keys win11-1 Ctrl+Alt+Delete
labctl send-keys win11-1 Win+R --text 'notepad.exe\n'
```

### Send pointer input (`labctl mouse`)

Sends absolute pointer actions (`click`, `double_click`, `right_click`, `middle_click`, `move`, `drag`, `scroll`) in framebuffer pixel coordinates (pass the `x`/`y` pixel coordinates from a screenshot; `--screen-width`/`--screen-height` are auto-detected from the live framebuffer when omitted):

```sh
labctl mouse win11-1 click 640 360
labctl mouse win11-1 right_click 300 200
labctl mouse win11-1 drag 100 100 --to-x 500 --to-y 400
labctl mouse win11-1 scroll 640 360 --scroll-delta -3
```

### Inspect desktop UI tree (`labctl ui-tree`)

Enumerates visible top-level windows and interactive UI elements with screen bounds and center coordinates inside the active desktop session (Windows UI Automation; Linux `wmctrl`/`xdotool` + optional AT-SPI). Filter by window title with `--window`, and bound traversal with `--max-depth` (1–6, default 3) and `--max-elements` (1–500, default 150):

```sh
labctl ui-tree win11-1
labctl ui-tree win11-1 --window "Notepad" --max-depth 4 --max-elements 100
```

### Read and write the clipboard (`labctl clipboard`)

Reads or writes UTF-8 text (up to 64 KiB) in the active desktop session's clipboard without logging clipboard contents. Pass `--stdin` to read text from stdin, and `--paste` on `set` to send `Ctrl+V` after writing:

```sh
labctl clipboard win11-1 get
labctl clipboard win11-1 set "hello from host" --paste
printf 'multiline text\n' | labctl clipboard ubuntu-1 set --stdin --paste
```

## Remote HTTP MCP (`/mcp`)

`labd` exposes a native **Streamable HTTP** Model Context Protocol (MCP) server at `POST https://testlab.example.com/mcp` with all 40 tools: inspect capacity and catalog entries, create single or batch VMs (`create_machine`, `create_machines`), resize and manage VMs (with optional `wait_for_guest` on `start_machine`, `restart_machine`, and `guest_exec`), wait for QEMU Guest Agent readiness (`guest_wait`), set expiry (`set_expiry`), toggle idle-stop protection (`keep_running`), cancel running jobs (`cancel_job`), take and revert snapshots, make base images, shape network conditions, install/check/collect logs/uninstall the ControlUp agent, run commands inside guests (`guest_exec` with `shell: "powershell" | "cmd" | "sh"` and `interactive: true` desktop sessions), transfer files, capture PNG screenshots (`guest_screenshot` with pixel dimensions plus optional `grid` overlay and `region` crop), inspect desktop UI windows and controls (`guest_ui_tree`), read or write the desktop clipboard (`guest_clipboard` with optional `paste`), unlock the console desktop (`guest_unlock`, server-side without exposing passwords), send keyboard input (`guest_send_keys`), and send pointer clicks, drags, and scrolls (`guest_mouse`).

- **Authentication:** `Authorization: Bearer lab_...` only (cookies and query parameters are rejected with `401`), plus `CF-Access-Client-Id` and `CF-Access-Client-Secret` at the Cloudflare Access edge.
- **Prefix isolation:** mint the token with `--prefix claude-` (for example) so `labd` enforces on the server that the agent can only create, list, or touch machines starting with `claude-` (including batch names generated by `create_machines`) and never touches imported VMs.
- **Long-running tools & live progress:** when the client sends `Accept: text/event-stream` (Claude Code does by default) on a long-running tool or any request carrying `_meta.progressToken`, `labd` streams SSE emitting spec-compliant MCP `notifications/progress` frames (incremental job log lines, batch steps, and `guest_unlock` milestones) alongside 15-second `: keep-alive` comments so builds and machine creation stay well under Cloudflare's 100-second idle timeout before the final JSON-RPC response. JSON-only callers cap synchronous waits at 60 seconds and return the running `job_id`.
- `GET /mcp` and `DELETE /mcp` return `405 Method Not Allowed` (stateless server).

### Claude Code setup (`headersHelper`)

Use a local `headersHelper` script so neither your Cloudflare Service Token nor your `lab_...` API token is ever written into project `.mcp.json` files or committed to git.

1. Store credentials in `~/.config/testlab/` (directory `0700`, files `0600`):

   ```sh
   mkdir -p ~/.config/testlab && chmod 700 ~/.config/testlab

   cat > ~/.config/testlab/cf-mcp.env <<'EOF'
   CF_MCP_CLIENT_ID=<client-id>.access
   CF_MCP_CLIENT_SECRET=<client-secret>
   EOF

   cat > ~/.config/testlab/mcp-token.env <<'EOF'
   TESTLAB_TOKEN=lab_<prefix>_<secret>
   EOF

   chmod 600 ~/.config/testlab/cf-mcp.env ~/.config/testlab/mcp-token.env
   ```

2. Create `~/.config/testlab/mcp-headers.sh` (`chmod 700`):

   ```sh
   #!/usr/bin/env bash
   set -euo pipefail
   # shellcheck disable=SC1091
   source "$HOME/.config/testlab/cf-mcp.env"
   # shellcheck disable=SC1091
   source "$HOME/.config/testlab/mcp-token.env"

   printf '{"Authorization":"Bearer %s","CF-Access-Client-Id":"%s","CF-Access-Client-Secret":"%s"}\n' \
     "$TESTLAB_TOKEN" "$CF_MCP_CLIENT_ID" "$CF_MCP_CLIENT_SECRET"
   ```

3. Configure Claude Code (in `~/.claude.json` or project `.mcp.json`):

   ```json
   {
     "mcpServers": {
       "testlab": {
         "type": "http",
         "url": "https://testlab.example.com/mcp",
         "headersHelper": "~/.config/testlab/mcp-headers.sh"
       }
     }
   }
   ```

## Local stdio MCP (`labctl mcp`)

For MCP clients that only speak stdio, `labctl mcp` runs the same 40 tools locally over stdin/stdout and forwards API calls to `labd` using `~/.config/labctl/config.toml` or `LABCTL_URL`, `LABCTL_TOKEN`, `CF_ACCESS_CLIENT_ID`, and `CF_ACCESS_CLIENT_SECRET`.

Pass `--prefix` (for example `--prefix e2e-`) to restrict the client on the CLI side as well (any server-side `--prefix` on the API token is always enforced regardless):

```json
{
  "mcpServers": {
    "testlab": {
      "command": "labctl",
      "args": ["mcp", "--url", "https://testlab.example.com", "--prefix", "e2e-"]
    }
  }
}
```

Only JSON-RPC frames are written to stdout; diagnostics go to stderr.
