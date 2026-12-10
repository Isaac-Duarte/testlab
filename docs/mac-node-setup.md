# Remote Mac node setup (`lab-tart-node`)

Testlab runs macOS 26 (Tahoe) test machines on an Apple Silicon Mac (MacBook Pro, Mac Studio, or Mac mini) using [Tart](https://tart.run/) and Apple's `Virtualization.framework`.

The Mac runs a lightweight outbound daemon (`lab-tart-node`) that connects **outbound** over `wss://` to `labd`'s `/api/node/ws` endpoint. No inbound ports, port forwarding, or VPN are needed on the Mac—it works behind home/office NAT and through Cloudflare Tunnel + Cloudflare Access, and automatically reconnects after sleep or network changes.

## Prerequisites

- **Apple Silicon Mac** (`arm64` / `aarch64`, M1 or newer) running macOS 15+ (macOS 26 Tahoe recommended for `macos-tahoe-base`).
- **RAM & disk**: At least 32–48 GB unified memory and 100+ GB free APFS space.
  - Default Testlab macOS size presets: Small (`4 vCPU / 8 GB RAM / 50 GB disk`), Medium (`6 vCPU / 12 GB RAM / 64 GB disk`), Large (`8 vCPU / 16 GB RAM / 80 GB disk`).
  - **Apple virtualization limit**: macOS enforces a hard limit of **2 concurrent macOS VMs** per Apple Silicon host. `lab-tart-node` and `labd` default to `max_vms = 1` and clamp `max_vms` to `1..=2`.
- **Homebrew** and a **Rust toolchain** (1.94+) on the Mac to build `lab-tart-node` (or copy a prebuilt `aarch64-apple-darwin` binary).
- **`labd`** running on your Linux Testlab host.

---

## 1. Install Tart and pre-pull the base image (Mac)

Install Tart via Homebrew and pull the Cirrus Labs macOS Tahoe base image once so the first VM creation is an instant APFS copy-on-write clone:

```bash
brew install cirruslabs/cli/tart
tart --version

# ~25–30 GB download once; subsequent VM clones use APFS clonefile (near-instant, ~0 extra initial disk)
tart pull ghcr.io/cirruslabs/macos-tahoe-base:latest
```

`ghcr.io/cirruslabs/macos-tahoe-base:latest` ships with `tart-guest-agent` pre-installed in the auto-logged-in `admin` GUI session (default credentials `admin` / `admin`) and passwordless `sudo`, enabling `labctl exec`, file transfers, clipboard, and automatic ControlUp `.pkg` agent installation without SSH.

### Build and install `lab-tart-node`

From a checkout of this repository on the Mac:

```bash
cargo build --release -p lab-tart --bin lab-tart-node
mkdir -p ~/.local/bin
cp target/release/lab-tart-node ~/.local/bin/lab-tart-node
chmod 755 ~/.local/bin/lab-tart-node
```

`crates/lab-tart` has no `libvirt` or Linux dependencies and builds natively on macOS.

---

## 2. Generate a node token and enable `[tart]` on `labd` (Linux host)

Remote nodes authenticate to `/api/node/ws` with a dedicated machine-to-machine `labnode_...` bearer token that is completely separate from human sessions and `lab_...` user API tokens (a node token can never call `/api/machines`, `/api/tokens`, or `/mcp`).

On the Linux host, mint a fresh 256-bit node token and its SHA-256 digest:

```bash
labd node token-gen
```

Save the printed raw `labnode_...` secret securely—you will copy it to the Mac in Step 4. Only the SHA-256 hash needs to live in `/etc/labd/labd.toml` on the Linux host:

```toml
[tart]
enabled = true
node_id = "mac-node"
node_name = "MacBook Pro (Apple Silicon)"
# Paste the 64-char hex digest printed by `labd node token-gen`:
token_sha256 = "0123456789abcdef..."
# Or point to a mode 0600 file containing the raw `labnode_...` token:
# token_file = "/etc/labd/tart-node.token"
max_vms = 1
memory_reserve_mib = 16384
```

Restart `labd` to apply the config:

```bash
sudo systemctl restart labd
```

> **Note:** `LABD_TART_ENABLED`, `LABD_TART_NODE_ID`, `LABD_TART_NODE_NAME`, `LABD_TART_TOKEN_SHA256`, `LABD_TART_TOKEN_FILE`, `LABD_TART_MAX_VMS`, and `LABD_TART_MEMORY_RESERVE_MIB` environment overrides are also supported.

---

## 3. Configure Cloudflare Access for `/api/node/ws` (if behind Cloudflare Access)

If your Testlab host sits behind Cloudflare Tunnel and Cloudflare Access (for example `https://testlab.example.com`), create a **Service Token** so `lab-tart-node` can pass Cloudflare Access without an interactive browser login:

1. In the **Cloudflare Zero Trust** dashboard, go to **Access → Service Auth → Service Tokens** and click **Create Service Token** (e.g. `testlab-mac-node`).
2. Copy the generated **Client ID** (`*.access`) and **Client Secret**.
3. Go to **Access → Applications** and either:
   - Add a **Self-hosted** application specifically scoped to your domain + path `/api/node/ws` (e.g. `testlab.example.com/api/node/ws`), with a single **Service Auth** policy (`Action: Service Auth`, `Include → Service Token: testlab-mac-node`); **or**
   - Add a **Service Auth** policy allowing `testlab-mac-node` on your existing Testlab Access application.
4. Keep human login policies off `/api/node/ws`: `labd` explicitly rejects any `/api/node/ws` request carrying a browser `Origin` header (`403 Forbidden`) and requires the `Authorization: Bearer labnode_...` token verified in constant time.

Cloudflare Tunnel terminates idle WebSockets after ~100 seconds. `lab-tart-node` sends both an application heartbeat and a WebSocket `Ping` every **25 seconds** (`labd` marks the node offline after **75 seconds** of silence), so connections stay alive reliably through Cloudflare Tunnel.

---

## 4. Configure `lab-tart-node` (Mac)

Create the config directory and store secrets in `0600` files:

```bash
mkdir -p ~/.config/lab-tart-node ~/.local/share/lab-tart-node/logs
chmod 700 ~/.config/lab-tart-node

# Paste the raw `labnode_...` secret from `labd node token-gen`:
printf '%s\n' 'labnode_REPLACE_ME' > ~/.config/lab-tart-node/node.token
chmod 600 ~/.config/lab-tart-node/node.token

# If behind Cloudflare Access, save the Service Token secret as well:
printf '%s\n' 'cf_secret_REPLACE_ME' > ~/.config/lab-tart-node/cf-secret
chmod 600 ~/.config/lab-tart-node/cf-secret
```

Create `~/.config/lab-tart-node/config.toml` (mode `0600`), based on [`crates/lab-tart/lab-tart-node.example.toml`](../crates/lab-tart/lab-tart-node.example.toml):

```toml
# Public WebSocket URL of your Testlab server (`https://...` also works and appends `/api/node/ws`).
server_url = "wss://testlab.example.com/api/node/ws"

# Must match `[tart].node_id` in labd.toml on the Linux host.
node_id = "mac-node"
node_name = "MacBook Pro (Apple Silicon)"

# Mode 0600 file holding the `labnode_...` secret from `labd node token-gen`.
token_file = "/Users/you/.config/lab-tart-node/node.token"

# Cloudflare Access Service Token (omit if labd is not behind Cloudflare Access).
cf_client_id = "your-service-token-client-id.access"
cf_client_secret_file = "/Users/you/.config/lab-tart-node/cf-secret"

# Maximum concurrent running macOS VMs (1 or 2; Apple caps macOS VMs at 2).
max_vms = 1

# RAM held back for macOS and your local desktop apps (MiB; 16384 = 16 GiB).
memory_reserve_mib = 16384

# Default virtual display resolution applied via `tart set --display`.
display = "1440x900"

# VNC backend: "experimental" (`--vnc-experimental`, recommended for guacd) or "screen_sharing" (`--vnc`).
vnc_mode = "experimental"

# Network mode: "nat" (default) or "softnet" (`--net-softnet`).
network_mode = "nat"

# Pass `--suspendable` to `tart run` so running macOS VMs can be hibernated (`tart suspend`).
suspendable = true

# Full path to the Homebrew Tart binary (important under launchd where PATH is minimal).
tart_bin = "/opt/homebrew/bin/tart"

# Optional OCI base images to pre-pull once on startup.
pre_pull = ["ghcr.io/cirruslabs/macos-tahoe-base:latest"]
```

```bash
chmod 600 ~/.config/lab-tart-node/config.toml
```

### Environment variable overrides

Every setting can also be overridden via environment variables:

| Environment variable | Config key | Default |
|---|---|---|
| `LAB_TART_SERVER_URL` | `server_url` | *(required)* |
| `LAB_TART_NODE_ID` | `node_id` | `"mac-node"` |
| `LAB_TART_NODE_NAME` | `node_name` | `"Mac node"` |
| `LAB_TART_TOKEN` / `LAB_TART_TOKEN_FILE` | `token` / `token_file` | *(one required)* |
| `LAB_TART_CF_CLIENT_ID` / `CF_ACCESS_CLIENT_ID` | `cf_client_id` | *(optional)* |
| `LAB_TART_CF_CLIENT_SECRET` / `CF_ACCESS_CLIENT_SECRET` | `cf_client_secret` | *(optional)* |
| `LAB_TART_CF_CLIENT_SECRET_FILE` | `cf_client_secret_file` | *(optional)* |
| `LAB_TART_MAX_VMS` | `max_vms` | `1` (`1..=2`) |
| `LAB_TART_MEMORY_RESERVE_MIB` | `memory_reserve_mib` | `16384` |
| `LAB_TART_DISPLAY` | `display` | `"1440x900"` |
| `LAB_TART_VNC_MODE` | `vnc_mode` | `"experimental"` |
| `LAB_TART_NETWORK_MODE` | `network_mode` | `"nat"` |
| `LAB_TART_SUSPENDABLE` | `suspendable` | `true` |
| `LAB_TART_BIN` | `tart_bin` | `"tart"` |
| `LAB_TART_DATA_DIR` | `data_dir` | `~/.local/share/lab-tart-node` |

---

## 5. Run the preflight check and verify connectivity

Run `lab-tart-node check` to verify Apple Silicon detection, config parsing, token presence, `tart` binary, and live macOS memory/disk metrics:

```bash
~/.local/bin/lab-tart-node --config ~/.config/lab-tart-node/config.toml check
```

Then test an interactive connection:

```bash
RUST_LOG=info ~/.local/bin/lab-tart-node --config ~/.config/lab-tart-node/config.toml run
```

From any machine with `labctl`, verify the node appears as `online`:

```bash
labctl nodes
labctl capacity
labctl catalog
```

In the Testlab web portal:

- **Machines** page: the capacity strip shows your Mac node with an **Online** badge, free RAM, free disk, and VM slot count.
- **Team** page: **Remote nodes** lists detailed RAM/disk meters, CPU threads, and cached OCI images.
- **New machine** wizard: **macOS 26** is now available under the **Mac** group, sized against the Mac node's RAM and VM slot limit.

Press `Ctrl+C` to stop the foreground test before installing the `launchd` LaunchAgent.

---

## 6. Run automatically at login with `launchd` (LaunchAgent)

Use a **LaunchAgent** (not a root LaunchDaemon) so `tart` runs in your user session with access to your `~/.tart` image cache and Apple `Virtualization.framework` entitlements.

Create `~/Library/LaunchAgents/com.controlup.testlab.tart-node.plist` (replace `/Users/you` with your actual macOS home directory):

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN"
  "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>com.controlup.testlab.tart-node</string>

  <key>ProgramArguments</key>
  <array>
    <string>/Users/you/.local/bin/lab-tart-node</string>
    <string>--config</string>
    <string>/Users/you/.config/lab-tart-node/config.toml</string>
    <string>run</string>
  </array>

  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key>
    <string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>
    <key>RUST_LOG</key>
    <string>info</string>
  </dict>

  <key>RunAtLoad</key>
  <true/>

  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>

  <key>ThrottleInterval</key>
  <integer>5</integer>

  <key>StandardOutPath</key>
  <string>/Users/you/.local/share/lab-tart-node/logs/stdout.log</string>
  <key>StandardErrorPath</key>
  <string>/Users/you/.local/share/lab-tart-node/logs/stderr.log</string>
</dict>
</plist>
```

Load and start the LaunchAgent:

```bash
launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/com.controlup.testlab.tart-node.plist
launchctl kickstart -k "gui/$(id -u)/com.controlup.testlab.tart-node"
```

Useful management commands:

```bash
# Inspect status
launchctl print "gui/$(id -u)/com.controlup.testlab.tart-node"

# Tail logs
tail -f ~/.local/share/lab-tart-node/logs/stderr.log

# Stop and unload
launchctl bootout "gui/$(id -u)/com.controlup.testlab.tart-node"
```

When the MacBook sleeps, loses Wi-Fi, or switches networks, `labd` marks the node **Offline** after 75 seconds while preserving all existing macOS machine records in Testlab. As soon as the Mac wakes and regains network access, `lab-tart-node` reconnects with exponential backoff (1s–30s with jitter) and `macOS 26` becomes available again automatically.

---

## Behavior differences & troubleshooting

- **Snapshots require a stopped macOS VM**: Tart does not support live VM memory snapshots. Stop a macOS machine first to take, revert, or delete APFS copy-on-write snapshots (`<vm>--snap--<name>`). During machine creation or ControlUp agent installation on a running macOS VM, Testlab automatically skips the live clean/before-agent snapshot cleanly.
- **Copy-on-write cloning**: Cloning a stopped macOS VM (or cloning from an offline APFS snapshot, even while the source VM is running) uses APFS `clonefile` via `tart clone` and completes near-instantly with minimal extra disk usage. Cloning a running macOS VM without selecting a snapshot requires stopping it first.
- **VM hibernation (`tart suspend`)**: `lab-tart-node` launches VMs with `--suspendable` by default (`suspendable = true`). Hibernating saves guest RAM to `$TART_HOME/vms/<vm>/state.vzvmsave` (freeing the Mac's RAM and concurrent VM slot) so **Resume** (`start`) brings macOS back without a full boot, and **Discard saved state** (`stop --force`) removes `state.vzvmsave` to return the VM to `stopped`. Set `suspendable = false` (or `LAB_TART_SUSPENDABLE=false`) as an escape hatch if a macOS/Tart release ever has issues with `--suspendable` + VirtioFS `--dir`.
- **Network conditions**: `offline`, `isolated`, and `slow` network conditions are Linux/libvirt-only; macOS machines always use normal networking.
- **Browser console (VNC) issues**: `vnc_mode = "experimental"` (`tart run --no-graphics --vnc-experimental`) uses Apple's `Virtualization.framework` RFB server and works best with `guacd` (including early boot). If you hit an upstream Tart issue with `--vnc-experimental`, switch to `vnc_mode = "screen_sharing"` (`--vnc`) in `config.toml` and restart the LaunchAgent.
- **Screenshots**: `screencapture` inside a macOS guest can be blocked by macOS TCC Screen Recording permissions; if so, Testlab reports a clear hint and you can use the browser VNC console instead.
- **ControlUp agent**: Automatic `.pkg` installation, status checks, uninstall, and log collection work on macOS via `Agent profiles` (`sudo installer -pkg "{installer}" -target /`). See [`docs/controlup-agent-install.md`](./controlup-agent-install.md) for details.
- **Preventing Mac sleep during long runs**: On a MacBook running on AC power, you can keep it awake while running tests with `caffeinate -s` or by adjusting **System Settings → Battery → Options → Prevent automatic sleeping on power adapter when the display is off**.
