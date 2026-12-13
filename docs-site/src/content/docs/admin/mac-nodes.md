---
title: Apple Silicon macOS nodes
description: Run macOS VMs on Apple Silicon Macs using lab-node and Tart with APFS clones and VM hibernation.
---

Apple Silicon Macs (Mac Studio, Mac mini, or MacBook Pro running macOS 15+; macOS 26 Tahoe recommended for `macos-tahoe-base`) join Testlab using the same unified **`lab-node`** binary (`darwin-arm64`) backed by [Tart](https://tart.run/) and Apple’s `Virtualization.framework`.

Each Mac connects **strictly outbound** over `wss://` to `labd`’s `/api/node/ws` endpoint. Zero inbound ports, port forwarding, or VPNs are needed — it works behind home or office NAT, Caddy auto-TLS, or optional Cloudflare Tunnel, and reconnects automatically after sleep or network changes.

![Zero-Restart Node Onboarding, Protocol v2 & SSRF-Safe Console Relay](/docs/images/node-onboarding-and-console.svg)

## Prerequisites

- **Hardware:** Apple Silicon Mac (`arm64` / `aarch64`, M1 or newer) with 32–48 GB unified memory and 100+ GB free APFS space.
  - Default macOS size presets: Small (`4 vCPU / 8 GB RAM / 50 GB disk`), Medium (`6 vCPU / 12 GB RAM / 64 GB disk`), Large (`8 vCPU / 16 GB RAM / 80 GB disk`).
- **Concurrent VM limit:** Apple enforces a hard cap of **2 concurrent macOS VMs** per host (`max_vms` defaults to `1` and clamps to `1..=2`).
- **Homebrew packages:**
  ```sh
  brew install cirruslabs/cli/tart minisign
  # ~25–30 GB download once; VM clones use near-instant APFS clonefile
  tart pull ghcr.io/cirruslabs/macos-tahoe-base:latest
  ```
  `ghcr.io/cirruslabs/macos-tahoe-base:latest` includes `tart-guest-agent` in the auto-logged-in `admin` GUI session (`admin` / `admin`) with passwordless `sudo`, enabling `labctl exec`, file copy, screenshots, and automatic `.pkg` [Software Packs](/docs/packs/install/) without SSH.
- A reachable **`labd`** central controller.

## Join the Mac node

1. Install the signed `lab-node` binary (`install-node.sh` verifies the `.minisig` Ed25519 signature and signed trusted comments via `minisign` before installing to `/opt/homebrew/bin/lab-node`), or build from source on the Mac (zero Linux/libvirt dependencies):
   ```sh
   # Signed release binary (fetched directly from your controller):
   curl -fsSL https://testlab.example.com/api/node/install-node.sh -o install-node.sh && \
     chmod +x install-node.sh && \
     ./install-node.sh --install-dir /opt/homebrew/bin --server-url https://testlab.example.com

   # Or build from source:
   cargo build --release -p lab-node-bin
   mkdir -p ~/.local/bin && cp target/release/lab-node ~/.local/bin/lab-node
   ```
2. Mint a one-time 15-minute `labjoin_...` token from **Admin → Nodes → Add Node** in the Web UI (optionally pinning provider `tart`; requires a human Admin session, zero `labd` restart).
3. Join **without `sudo`** so the LaunchAgent runs in your user GUI session with access to `~/.tart` and Apple `Virtualization.framework` entitlements:
   ```sh
   printf '%s\n' 'labjoin_...' | lab-node join https://testlab.example.com --token-stdin
   ```

`lab-node join` runs `lab-node doctor`, exchanges the one-time token at `POST /api/node/join` for a persistent 256-bit `labnode_...` credential (`0600`), writes `~/.config/lab-node/config.toml` (auto-detecting `/opt/homebrew/bin/tart`, `max_vms = 1`, `memory_reserve_mib`, `suspendable = true`, and `vnc_mode = "experimental"`), installs and starts `~/Library/LaunchAgents/io.testlab.node.plist` with your resolved `$HOME` and Homebrew `PATH`, and verifies the live WSS `Hello` ↔ `Welcome` handshake.

> **Behind optional Cloudflare Access (`--profile cloudflared`):** Add a Cloudflare Access **Bypass** policy scoped strictly to `/api/node/*` (every `/api/node/*` enrollment, WebSocket, and artifact route enforces 256-bit constant-time bearer tokens, rejects `Origin`, and rate-limits by IP; `GET /api/node/install-node.sh` serves only the static installer script), or pass `--cf-client-id <id>.access --cf-client-secret-file ~/.config/lab-node/cf-secret` to `lab-node join`.

## Managing the LaunchAgent

```sh
# On the Mac:
lab-node status
lab-node doctor
tail -f ~/Library/Logs/lab-node.stderr.log

# Upgrade in place (minisign-verified; restart LaunchAgent afterward — running VMs stay up):
lab-node upgrade --version <semver>
launchctl kickstart -k "gui/$(id -u)/io.testlab.node"
launchctl print "gui/$(id -u)/io.testlab.node"

# Deregister and remove LaunchAgent (keeps existing VMs untouched):
lab-node leave

# From anywhere with labctl:
labctl nodes
labctl capacity
```

When the Mac sleeps or changes networks, `labd` marks the node **Offline** after 75 seconds while preserving all macOS machine records. On wake, `lab-node` reconnects with jittered exponential backoff and resumes automatically.

## Key `~/.config/lab-node/config.toml` settings

| Setting | Default | Purpose |
| --- | --- | --- |
| `server_url` | *(from join)* | Controller URL (`https://...` or `wss://...`) |
| `node_id` / `node_name` | *(from join)* | Unique node slug and display label |
| `token_file` | `~/.config/lab-node/node.token` | Mode `0600` persistent `labnode_...` credential |
| `max_vms` | `1` (`1..=2`) | Max concurrent running macOS VMs (Apple caps at 2) |
| `memory_reserve_mib` | `16384` | Unified memory held back for macOS and local apps |
| `display` | `"1440x900"` | Virtual display resolution (`tart set --display`) |
| `vnc_mode` | `"experimental"` | `"experimental"` (`--vnc-experimental`, recommended for `guacd`) or `"screen_sharing"` (`--vnc`) |
| `network_mode` | `"nat"` | `"nat"` or `"softnet"` |
| `suspendable` | `true` | Enables VM hibernation (`tart suspend` → `state.vzvmsave`) |
| `tart_bin` | `"/opt/homebrew/bin/tart"` | Explicit Homebrew `tart` path for `launchd` |
| `pre_pull` | `[]` | Optional OCI base images to pre-pull at startup |

## macOS node specifics

- **Offline APFS snapshots:** Tart does not support live memory snapshots. Stop a macOS machine before taking, reverting, or deleting snapshots (`<vm>--snap--<name>`). During creation or Software Pack installation on a running macOS VM, live safety snapshots are skipped gracefully.
- **Copy-on-write cloning:** Cloning a stopped macOS VM (or cloning from an offline APFS snapshot while the source runs) uses APFS `clonefile` via `tart clone` and finishes near-instantly.
- **Hibernation (`tart suspend`):** Enabled by default (`suspendable = true`), saving guest RAM to `$TART_HOME/vms/<vm>/state.vzvmsave` and freeing both unified memory and the concurrent VM slot. **Force stop** (`stop --force`) discards `state.vzvmsave`.
- **Network conditions:** `offline`, `isolated`, and `slow` are Linux KVM-only; macOS VMs always use normal networking.
- **Console VNC:** `vnc_mode = "experimental"` uses Apple’s `Virtualization.framework` RFB server and works best with `guacd` (including early boot). Fall back to `"screen_sharing"` and restart the LaunchAgent if an upstream Tart release regresses.
- **Software Packs:** Automated `.pkg` installs, structured health checks, Day-2 actions, and `log show` + BSD `stat` log collection work natively on macOS nodes via `tart-guest-agent`. See [Software packs on a machine](/docs/packs/install/) and [`docs/examples/endpoint-agent.pack.toml`](https://github.com/Isaac-Duarte/testlab/blob/main/docs/examples/endpoint-agent.pack.toml).
- **Prevent sleep during long runs:** Use `caffeinate -s` or enable **System Settings → Battery → Options → Prevent automatic sleeping on power adapter when the display is off**.
