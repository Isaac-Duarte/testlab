---
title: labctl, doctor, and MCP
description: Run controller and node readiness checks, drive Testlab from the CLI, and connect AI agents over remote Streamable HTTP MCP or local stdio MCP.
---

`labctl` is the HTTP CLI client for `labd` (runs on Linux and macOS) plus controller readiness checks (`labctl doctor`) and a local stdio MCP bridge (`labctl mcp`). Hypervisor-specific readiness checks on compute hosts run via `lab-node doctor`. See the full [labctl command reference](/docs/reference/labctl/).

## Readiness checks (`labctl doctor` & `lab-node doctor`)

```sh
# Controller checks (PostgreSQL, key file, storage/R2, guacd, labd health):
labctl doctor
labctl --json doctor

# Compute worker checks (run on each Linux KVM or macOS Tart worker host):
sudo lab-node doctor   # Linux KVM: /dev/kvm, libvirt, qemu-img, xorriso, swtpm, OVMF, DOCKER-USER, save space
lab-node doctor        # macOS Tart: Apple Silicon, tart binary, APFS space, sleep settings
```

Exit codes: `0` all green, `1` warnings only, `2` at least one failure. Every red line prints a verbatim `Fix:`.

## Authenticating `labctl`

Sign in interactively with `labctl login` (or mint a scoped Bearer API token in **API tokens**):

```sh
labctl login https://testlab.example.com
```

Or configure environment variables / `~/.config/labctl/config.toml` (mode `0600`):

```toml
url = "https://testlab.example.com"
token = "lab_..."
# Optional: only needed when Testlab sits behind Cloudflare Access
# cf_access_client_id = "<client-id>.access"
# cf_access_client_secret = "<client-secret>"
# Optional: custom corporate / proxy root CA bundle (PEM)
# ca_cert = "/path/to/corporate-ca.pem"
```

`labctl` trusts the OS native certificate store automatically and merges extra PEM roots from `LABCTL_CA_CERT`, `SSL_CERT_FILE`, `NODE_EXTRA_CA_CERTS`, or `ca_cert`.

## Common CLI workflows

```sh
# Fleet, node updates (read-only), capacity, and machines
labctl nodes
labctl node inspect kvm-1
labctl node updates
labctl --json node updates
labctl capacity
labctl machines
labctl create win11-test --os win11-24h2 --node kvm-1 --pack endpoint-agent:prod --wait
labctl resize win11-test --size large --restart --wait
labctl clone win11-test win11-repro --snapshot clean --start --wait

# Software packs & runbooks (requires lab:packs, NOT lab:guest)
labctl software list win11-test
labctl software install win11-test endpoint-agent --profile prod --wait
labctl software check win11-test endpoint-agent
labctl software logs win11-test endpoint-agent -o diag.zip
labctl software action win11-test endpoint-agent restart --wait
labctl runbook run win11-test collect-net-trace -o trace.zip
```

> **Human-only admin actions (ADR-0006/0007 token isolation):** `labctl` authenticates with Bearer API tokens (`lab_...`). Node inspection commands (`labctl nodes`, `labctl node inspect`, `labctl node updates`, `labctl node metrics`) are strictly read-only (`lab:read`); all mutating node update operations (triggering node updates or fleet rollouts, pausing/resuming/cancelling rollouts or `update_node` jobs, editing global/per-node update policies, and uploading or deleting hosted releases), along with node enrollment/mutations, Software Pack/Profile authoring & TOML import, ISO/pack uploads, base-image builds/deletion, and machine archive/restore, return `403` for Bearer tokens and must be performed by a human admin in the Web UI (or locally via `labd node release import` on the controller host).

## Guest automation (`lab:guest`)

On running machines with the guest agent ready:

```sh
labctl wait-guest win11-1 --timeout 180
labctl exec ubuntu-1 -s -- "systemctl is-active ssh && uptime"
labctl exec win11-1 -s -- "Get-Service | Select-Object -First 5 Name,Status"
labctl exec win11-1 --interactive -s -- "Start-Process notepad.exe"
labctl cp ./setup.sh ubuntu-1:/tmp/setup.sh
labctl screenshot win11-1 --grid --region 100,100,600,400
labctl unlock win11-1
labctl send-keys win11-1 Win+R --text 'notepad.exe\n'
labctl mouse win11-1 click 640 360
labctl ui-tree win11-1 --window "Notepad"
labctl clipboard win11-1 set "hello" --paste
```

## Remote Streamable HTTP MCP (`/mcp`)

`labd` exposes a native **Streamable HTTP** MCP server at `POST https://testlab.example.com/mcp` with **60 tools** covering fleet discovery (`list_nodes`, `host_capacity`), catalog/images, single & batch VM lifecycle, snapshots, clones, hibernation, `make_base_image`, `delete_image`, network shaping, Software Packs & Runbooks (`list_packs`, `list_pack_profiles`, `list_runbooks`, `install_pack`, `uninstall_pack`, `check_pack_health`, `collect_pack_logs`, `run_pack_action`, `run_runbook`), and full guest automation (`guest_exec`, `guest_screenshot`, `guest_ui_tree`, `guest_clipboard`, `guest_unlock`, `guest_send_keys`, `guest_mouse`, `guest_act`, `guest_wait_for`, `guest_push_file`, `guest_pull_file`, `guest_wait`, HITL handoff, and trajectory recording).

- **Authentication:** `Authorization: Bearer lab_...` only (cookies and query parameters return `401`). Scopes (`lab:read`, `lab:vm`, `lab:packs`, `lab:guest`) and optional server-enforced `machine_prefix` apply identically to the REST API.
- **SSE progress streaming:** When the client sends `Accept: text/event-stream` on long-running tools (or passes `_meta.progressToken`), `labd` streams MCP `notifications/progress` frames alongside 15-second keepalive comments before the final JSON-RPC response. JSON-only callers cap sync waits at 60 seconds.
- `GET /mcp` and `DELETE /mcp` return `405 Method Not Allowed`.

### Claude Code / MCP client setup (`headersHelper`)

Keep tokens outside project `.mcp.json` files:

```sh
mkdir -p ~/.config/testlab && chmod 700 ~/.config/testlab
printf 'TESTLAB_TOKEN=lab_<prefix>_<secret>\n' > ~/.config/testlab/mcp-token.env
chmod 600 ~/.config/testlab/mcp-token.env

cat > ~/.config/testlab/mcp-headers.sh <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
source "$HOME/.config/testlab/mcp-token.env"
printf '{"Authorization":"Bearer %s"}\n' "$TESTLAB_TOKEN"
EOF
chmod 700 ~/.config/testlab/mcp-headers.sh
```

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

*(If your controller uses optional `--profile cloudflared` with Cloudflare Access Service Tokens, include `"CF-Access-Client-Id"` and `"CF-Access-Client-Secret"` in `mcp-headers.sh`.)*

## Local stdio MCP (`labctl mcp`)

For stdio-only MCP clients, `labctl mcp` runs the same 60 tools locally and forwards requests to `labd`:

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
