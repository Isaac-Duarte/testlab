# Apple Silicon macOS Node Setup (`lab-node` + Tart)

Testlab runs macOS test machines on Apple Silicon Macs (Mac Studio, Mac mini, or MacBook Pro) using [Tart](https://tart.run/) and Apple's `Virtualization.framework`.

Each Mac runs the unified **`lab-node`** worker daemon (`darwin-arm64`), which connects **strictly outbound** over `wss://` to `labd`'s `/api/node/ws` endpoint. Zero inbound ports, port forwarding, or VPNs are needed on the Mac — it works behind home/office NAT, Caddy auto-TLS, or optional Cloudflare Tunnel, and reconnects automatically after sleep or network changes.

![Zero-Restart Node Onboarding, Protocol v2 & SSRF-Safe Console Relay](diagrams/node-onboarding-and-console.svg)

## Prerequisites

- **Apple Silicon Mac** (`arm64` / `aarch64`, M1 or newer) running macOS 15+ (macOS 26 Tahoe recommended for `macos-tahoe-base`).
- **Memory & disk:** At least 32–48 GB unified memory and 100+ GB free APFS space.
  - Default macOS size presets: Small (`4 vCPU / 8 GB RAM / 50 GB disk`), Medium (`6 vCPU / 12 GB RAM / 64 GB disk`), Large (`8 vCPU / 16 GB RAM / 80 GB disk`).
  - **Apple virtualization limit:** macOS enforces a hard limit of **2 concurrent macOS VMs** per Apple Silicon host. `lab-node` defaults to `max_vms = 1` and clamps `max_vms` to `1..=2`.
- **Tart & minisign** installed via Homebrew.
- A reachable **`labd`** central controller.

## 1. Install Tart, pre-pull the base image, and install `lab-node`

```bash
brew install cirruslabs/cli/tart minisign

# ~25–30 GB download once; subsequent VM clones use APFS clonefile (near-instant, ~0 extra initial disk)
tart pull ghcr.io/cirruslabs/macos-tahoe-base:latest
```

`ghcr.io/cirruslabs/macos-tahoe-base:latest` includes `tart-guest-agent` in the auto-logged-in `admin` GUI session (`admin` / `admin`) with passwordless `sudo`, enabling `labctl exec`, file transfers, screenshots, and automatic `.pkg` Software Pack installation without SSH.

Install the signed `lab-node` binary (`deploy/install-node.sh` verifies the `.minisig` Ed25519 signature + signed trusted comments via `minisign` before installing to `/usr/local/bin/lab-node`):

```bash
# Install prebuilt signed release binary:
deploy/install-node.sh --version 0.1.0

# Or build from source on the Mac (zero libvirt/Linux dependencies):
cargo build --release -p lab-node-bin
mkdir -p ~/.local/bin && cp target/release/lab-node ~/.local/bin/lab-node
```

## 2. Mint a one-time join token (zero `labd` restart)

Open the Testlab Web UI (**Admin → Nodes → Add Node**) and mint a join token (optionally pinning provider `tart`). Node join-token creation requires a human Admin session (`403` for Bearer API tokens).

This generates a single-use 15-minute `labjoin_...` token stored as SHA-256 in PostgreSQL — no `labd.toml` editing and no `labd` restart required.

## 3. Join the Mac node (`lab-node join`)

Run `lab-node join` **without `sudo`** so the LaunchAgent runs in your user GUI session with access to `~/.tart` and Apple `Virtualization.framework` entitlements:

```bash
printf '%s\n' 'labjoin_...' | lab-node join https://testlab.example.com --token-stdin
```

What `lab-node join` does automatically:

1. Runs **`lab-node doctor`** (verifies Apple Silicon, `/opt/homebrew/bin/tart`, APFS free space, and sleep settings).
2. Exchanges the one-time `labjoin_...` token at `POST /api/node/join` for a persistent 256-bit `labnode_...` credential.
3. Writes `0600` credentials and `~/.config/lab-node/config.toml` (auto-detecting `/opt/homebrew/bin/tart`, `max_vms = 1`, `memory_reserve_mib`, `suspendable = true`, and `vnc_mode = "experimental"`).
4. Installs and starts `~/Library/LaunchAgents/io.testlab.node.plist` with your resolved `$HOME` and Homebrew `PATH`.
5. Confirms the live WSS `Hello` ↔ `Welcome` handshake and prints online capacity.

> **Optional — if your controller uses `--profile cloudflared` + Cloudflare Access:** Add a Cloudflare Access **Bypass** policy scoped strictly to `/api/node/*` (every `/api/node/*` endpoint enforces 256-bit constant-time bearer tokens, rejects `Origin`, and rate-limits by IP), or pass `--cf-client-id <id>.access --cf-client-secret-file ~/.config/lab-node/cf-secret` to `lab-node join`.

## 4. Verify & manage the Mac node

```bash
# On the Mac:
lab-node status
lab-node doctor
tail -f ~/Library/Logs/lab-node.stderr.log

# Upgrade in place (minisign-verified; restart LaunchAgent afterward — running VMs stay up):
lab-node upgrade --version <semver>
launchctl kickstart -k "gui/$(id -u)/io.testlab.node"

# Deregister and remove LaunchAgent (keeps existing VMs untouched):
lab-node leave

# From anywhere with labctl:
labctl nodes
labctl capacity
```

Inspect or adjust LaunchAgent state directly if needed:

```bash
launchctl print "gui/$(id -u)/io.testlab.node"
launchctl kickstart -k "gui/$(id -u)/io.testlab.node"
```

When the Mac sleeps or changes networks, `labd` marks the node **Offline** after 75 seconds while preserving all macOS machine records. On wake, `lab-node` reconnects with jittered exponential backoff and resumes automatically.

## Key `~/.config/lab-node/config.toml` settings

| Setting | Default | Purpose |
|---|---|---|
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

## Behavior differences & troubleshooting

- **Snapshots require a stopped macOS VM:** Tart does not support live memory snapshots. Stop a macOS VM before taking, reverting, or deleting APFS copy-on-write snapshots (`<vm>--snap--<name>`). During creation or Software Pack installation on a running macOS VM, Testlab gracefully skips live safety snapshots.
- **Copy-on-write cloning:** Cloning a stopped macOS VM (or cloning from an offline APFS snapshot while the source runs) uses APFS `clonefile` via `tart clone` and finishes near-instantly.
- **VM hibernation (`tart suspend`):** Enabled by default (`suspendable = true`). Hibernating saves guest RAM to `$TART_HOME/vms/<vm>/state.vzvmsave`, freeing both unified memory and the concurrent VM slot. **Discard saved state** (`stop --force`) removes `state.vzvmsave`.
- **Network conditions:** `offline`, `isolated`, and `slow` network shaping are Linux KVM-only; macOS VMs use normal networking.
- **Browser console (VNC):** `vnc_mode = "experimental"` uses Apple's `Virtualization.framework` RFB server and works best with `guacd` (including early boot). If an upstream Tart release has issues with `--vnc-experimental`, switch to `vnc_mode = "screen_sharing"` and restart the LaunchAgent.
- **Software Packs:** Automated `.pkg` installs, structured health checks, Day-2 actions, and `log show` + BSD `stat` log collection work natively on macOS nodes via `tart-guest-agent`. See [`docs/examples/endpoint-agent.pack.toml`](examples/endpoint-agent.pack.toml).
- **Preventing Mac sleep during long runs:** Use `caffeinate -s` or enable **System Settings → Battery → Options → Prevent automatic sleeping on power adapter when the display is off**.
