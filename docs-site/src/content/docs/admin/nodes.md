---
title: Multi-node compute fleet
description: Join Linux KVM and macOS Tart workers with zero labd restarts, drain nodes for maintenance, warm caches, and run signed upgrades.
---

Testlab decouples the central controller (`labd`) from compute hosts (`lab-node`). Every compute host — including a single-host KVM server co-located with `labd` — runs `lab-node` connecting strictly **outbound** over WSS (`/api/node/ws`) and HTTPS. Zero inbound ports are opened on worker hosts.

![Zero-Restart Node Onboarding, Protocol v2 & SSRF-Safe Console Relay](/docs/images/node-onboarding-and-console.svg)

## 3-step zero-restart onboarding

Adding a new Linux KVM or Apple Silicon macOS node requires zero `labd.toml` edits and zero `labd` restarts:

### 1. Mint a one-time join token (human admin only)

Open **Admin → Nodes → Add Node** in the Web UI (optionally pinning a provider: `libvirt` or `tart`). Node join-token creation requires a human Admin session (`403` for Bearer API tokens).

`labd` creates a single-use 256-bit `labjoin_...` token (default 15-minute TTL, SHA-256 stored in `node_join_tokens`).

### 2. Install the signed `lab-node` binary

On the worker host (`linux-x86_64`, `linux-aarch64`, or `darwin-arm64`), install `minisign`, download `install-node.sh` from your controller (no repository checkout needed), and run it (verifies the release `.minisig` Ed25519 signature + signed trusted comments before installing `/usr/local/bin/lab-node`):

```sh
curl -fsSL https://testlab.example.com/api/node/install-node.sh -o install-node.sh && \
  chmod +x install-node.sh && \
  sudo ./install-node.sh --server-url https://testlab.example.com
```

### 3. Join the node

Pass the join token via `--token-stdin` or `LAB_JOIN_TOKEN` (never in URL query strings):

```sh
# Remote Linux KVM worker:
printf '%s\n' 'labjoin_...' | sudo lab-node join https://testlab.example.com --token-stdin

# Co-located Linux KVM worker on the same host as Docker Compose:
printf '%s\n' 'labjoin_...' | sudo lab-node join http://127.0.0.1:7610 --token-stdin

# Apple Silicon macOS Tart worker (no sudo; see macOS nodes):
printf '%s\n' 'labjoin_...' | lab-node join https://testlab.example.com --token-stdin
```

`lab-node join` runs `lab-node doctor`, atomically exchanges `labjoin_...` for a persistent `labnode_...` credential (`0600`), installs and starts the hardened OS service (`lab-node.service` + `testlab-docker-user.service` on Linux; `~/Library/LaunchAgents/io.testlab.node.plist` on macOS), and confirms the live WSS `Hello` ↔ `Welcome` handshake.

> **Behind optional Cloudflare Access (`--profile cloudflared`):** Add a Cloudflare Access **Bypass** policy scoped strictly to `/api/node/*` (every `/api/node/*` enrollment, WebSocket, and artifact route enforces 256-bit constant-time bearer tokens, rejects `Origin` headers with `403`, never resolves human users, and rate-limits by IP; `GET /api/node/install-node.sh` serves only the static installer script), or pass `--cf-client-id` + `--cf-client-secret-file` to `lab-node join`.

## Day-2 fleet operations

Manage nodes from **Admin → Nodes** (node mutations require a human Admin session; `labctl nodes` and `labctl capacity` provide read-only fleet inspection):

- **Drain / Undrain:** Draining stops new machine placements, base-image builds, and archive restores on that node while keeping existing VMs controllable. Use **Drain VMs** to hibernate or stop running VMs before host maintenance.
- **Edit limits & labels:** Adjust `memory_reserve_mib`, `max_vms`, display name, or node labels without restarting `labd`.
- **Warm cache:** Pre-stage a golden base image onto a KVM node ahead of time (**Admin → Nodes → Warm image cache…**).
- **Version skew & signed self-upgrade:** **Admin → Nodes** flags nodes behind the controller version (`version_status`). Upgrade in place without stopping running VMs:
  ```sh
  sudo lab-node upgrade --version <semver>
  # Then restart the worker service to activate the new binary:
  sudo systemctl restart lab-node                       # Linux
  launchctl kickstart -k "gui/$(id -u)/io.testlab.node" # macOS (without sudo)
  ```
  `lab-node upgrade` fetches from the pinned official release origin, verifies `.minisig` + signed trusted comments against the embedded public key, enforces anti-downgrade (`target >= current`), and atomically replaces the binary; restart the `lab-node` service afterward to activate the new binary while QEMU/Tart VMs keep running.
- **Revoke / Remove / Leave:** Revoking a node drops its live WebSocket immediately. Run `sudo lab-node leave` on a decommissioned host to uninstall the service without touching existing VMs.

## Offline nodes & ownership isolation

- If a worker disconnects (or misses 75 seconds of heartbeats), `labd` marks it **Offline** and skips it in reconciler and lifecycle sweeps without clobbering machine states. Actions against machines on an offline node fail fast with `503`.
- Every Linux KVM worker enforces ADR-0003 instance ownership using the `labd_instance_id` delivered in `Welcome`, refusing hypervisor RPCs until `Welcome` arrives and never touching `Foreign` or unmanaged VMs.
