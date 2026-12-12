---
title: Apple Silicon macOS nodes
description: Run macOS VMs on Apple Silicon Macs using lab-node and Tart with APFS clones and VM hibernation.
---

Apple Silicon Macs (Mac Studio, Mac mini, or MacBook Pro running macOS 15+) join Testlab using the same unified **`lab-node`** binary (`darwin-arm64`) backed by [Tart](https://tart.run/) and Apple's `Virtualization.framework`.

## Prerequisites

- **Hardware:** Apple Silicon Mac (`arm64`) with 32–48 GB unified memory and 100+ GB free APFS space.
- **Concurrent VM limit:** Apple enforces a hard cap of **2 concurrent macOS VMs** per host (`max_vms` defaults to `1` and clamps to `1..=2`).
- **Homebrew packages:**
  ```sh
  brew install cirruslabs/cli/tart minisign
  tart pull ghcr.io/cirruslabs/macos-tahoe-base:latest
  ```
  `macos-tahoe-base` includes `tart-guest-agent` in the auto-logged-in `admin` session (`admin` / `admin`) with passwordless `sudo`, enabling `labctl exec`, file copy, and automatic `.pkg` [Software Packs](/docs/packs/install/).

## Join the Mac node

1. Install the signed `lab-node` binary (`deploy/install-node.sh --version 0.1.0` or `cargo build --release -p lab-node-bin`).
2. Mint a one-time join token from **Admin → Nodes → Add Node** in the Web UI (optionally pinning provider `tart`; requires a human Admin session).
3. Join **without `sudo`** so the LaunchAgent runs in your user GUI session:
   ```sh
   printf '%s\n' 'labjoin_...' | lab-node join https://testlab.example.com --token-stdin
   ```

`lab-node join` runs `lab-node doctor`, writes `~/.config/lab-node/config.toml` and `0600` credentials, installs `~/Library/LaunchAgents/io.testlab.node.plist` with Homebrew's `PATH`, and verifies the live WSS handshake.

## Managing the LaunchAgent

```sh
lab-node status
lab-node doctor
tail -f ~/Library/Logs/lab-node.stderr.log
lab-node upgrade --version <semver>
launchctl kickstart -k "gui/$(id -u)/io.testlab.node"
launchctl print "gui/$(id -u)/io.testlab.node"
```

## macOS node specifics

- **Offline APFS snapshots:** Tart does not support live memory snapshots. Stop a macOS machine before taking, reverting, or deleting snapshots. Cloning a stopped VM or any offline snapshot uses near-instant APFS `clonefile`.
- **Hibernation (`tart suspend`):** Enabled by default (`suspendable = true`), saving guest RAM to `$TART_HOME/vms/<vm>/state.vzvmsave` and freeing both RAM and the VM slot. **Force stop** discards saved state.
- **Network conditions:** `offline`, `isolated`, and `slow` are Linux KVM-only; macOS VMs always use normal networking.
- **Console VNC:** `vnc_mode = "experimental"` (`--vnc-experimental`) works best with `guacd`; fall back to `"screen_sharing"` if an upstream Tart release regresses.
- **Prevent sleep during long runs:** Use `caffeinate -s` or enable **System Settings → Battery → Options → Prevent automatic sleeping on power adapter when the display is off**.
