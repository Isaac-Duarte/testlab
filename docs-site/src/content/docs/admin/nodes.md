---
title: Multi-node compute fleet
description: Join Linux KVM and macOS Tart workers with zero labd restarts, drain nodes for maintenance, warm caches, and run signed upgrades.
---

Testlab decouples the central controller (`labd`) from compute hosts (`lab-node`). Every compute host — including a single-host KVM server co-located with `labd` — runs `lab-node` connecting strictly **outbound** over WSS (`/api/node/ws`) and HTTPS. Zero inbound ports are opened on worker hosts.

![Zero-Restart Node Onboarding, Protocol v2 & SSRF-Safe Console Relay](/docs/images/node-onboarding-and-console.svg)

## 3-step zero-restart onboarding

Adding a new Linux KVM or Apple Silicon macOS node requires zero `labd.toml` edits and zero `labd` restarts:

### 1. Mint a one-time join token (Admin or Operator human session)

Open **Admin → Nodes → Add Node** in the Web UI (optionally pinning a provider: `libvirt` or `tart`). Node join-token creation requires a human Admin or Operator session (`403` for Bearer API tokens).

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

Manage nodes from **Admin → Nodes** (node mutations require a human Admin or Operator session; `labctl nodes`, `labctl node inspect <id>`, `labctl node metrics <id>`, `labctl node updates`, and `labctl capacity` provide read-only fleet inspection):

- **Drain / Undrain:** Draining stops new machine placements, base-image builds, and archive restores on that node while keeping existing VMs controllable. Use **Drain VMs** to hibernate or stop running VMs before host maintenance.
- **Edit limits, placement labels & update policy:** Adjust per-node `memory_reserve_mib`, `max_vms`, display name, **placement labels** (matched against machine `--node-label` requests plus image and pack `required_node_labels` during scheduling), or per-node `update_policy` (`inherit`, `auto`, `manual`, or `pinned` with an optional hold reason) without restarting `labd`.
- **Warm & evict cache:** Pre-stage a golden base image onto a KVM node ahead of time (**Admin → Nodes → Warm image cache…**), or evict unused cached images to reclaim node disk.
- **Remote diagnostics:** Run `lab-node doctor` remotely from **Admin → Nodes → Diagnostics**.
- **Move machines across nodes:** Relocate a KVM machine to another compatible online node from its **Overview** tab (**Move to another node…**), `labctl move <machine> --node <target-id>`, or MCP `move_machine`. If the machine uses a node-local **isolated** network shared with sibling VMs on the source node, Testlab warns and refuses with `409 Conflict` unless you explicitly confirm breaking the isolated L2 group (`--force-break-isolated` / confirmation checkbox) or move peers together.
- **Revoke / Remove / Leave:** Revoking a node drops its live WebSocket immediately. Run `sudo lab-node leave` on a decommissioned host to uninstall the service without touching existing VMs.

## Controller-managed worker updates

`labd` can update enrolled Linux KVM and Apple Silicon macOS workers directly from **Admin → Nodes** (one-click per-node update or fleet rollout) or on an opt-in automatic schedule—without breaking worker sandboxing or zero-trust boundaries:

- **Zero trust inversion:** `labd` sends only a target semver (`target_version`), never a download URL. Each worker fetches from its configured release source (`update_source = "auto"` tries the controller’s authenticated `/api/node/releases/v{ver}/{asset}` store first and falls back to pinned GitHub Releases on `404`), verifies the Ed25519 `.minisig` signature and signed trusted comments (`version`, `target`, `file`) against embedded release public keys, and enforces strict `target > current` anti-downgrade.
- **Stage before draining:** Workers stream and cryptographically verify the new binary into a `0700` staging directory before `labd` cordons the node, so download or signature failures cause zero disruption.
- **Provider-aware draining & quiescing:** `drain_mode = "auto"` resolves to `quiesce` on Linux KVM (waits for active jobs and console streams to finish; QEMU/libvirt VMs keep running uninterrupted across the restart) and `wait_idle` on macOS Tart (see [Apple Silicon macOS nodes](/docs/admin/mac-nodes/#controller-managed-updates-and-tart-draining)). Prior `nodes.draining` state is preserved and restored after verification.
- **Two-level verification & automatic rollback:**
  1. **Level 1 (worker applier / watchdog, 60s window):** After backing up `.lab-node.prev` and atomically swapping the binary, the OS applier restarts `lab-node` and watches for immediate crashes or timeouts. On crash or timeout, it restores `.lab-node.prev`, restarts the previous binary, and records the failed version locally to prevent crash-loops (overridable only by an explicit manual **Retry update**). If `labd` itself is restarting concurrently, the new worker writes a local-ready verdict so it does not falsely roll back while waiting for `labd` to return.
  2. **Level 2 (controller health check):** Once the new binary reconnects with a fresh `boot_id` and expected version, `labd` runs remote `Doctor` (checking for new failures relative to baseline), reconciles `provider.list()`, waits through a short stability hold, and sends `ConfirmUpdate` (removing `.lab-node.prev`)—or `RollbackUpdate` if verification fails (leaving the node cordoned and pausing any active fleet rollout).
- **Version-skew recovery (`update_only` mode):** Workers whose semver band or deprecated protocol version makes them `incompatible` are excluded from VM scheduling, but if they advertise `remote_update = true`, `labd` admits them into an `update_only` WebSocket session that rejects hypervisor RPCs while allowing in-band signed updates to recover them cleanly.

### Global policy, pinning & rollout controls

Configure fleet update behavior under **Admin → Nodes → Updates** (`/admin/nodes?tab=updates`):

- **Global mode:** `manual` *(default — safe opt-in)* or `auto` (rolls out compatible releases to eligible nodes automatically).
- **Drain mode:** `auto` *(default)*, `quiesce` *(Linux KVM only)*, `wait_idle`, `hibernate_vms` *(auto-resumes hibernated VMs after verification succeeds)*, or `stop_vms`.
- **Concurrency & safety rails:** `max_concurrent` (`1..=10`, default `1`), `pause_on_failure` (default `true` — halts the rollout immediately on any node failure or rollback), `auto_cordon` (default `true`), `drain_timeout_secs` (default `900`), and an optional recurring **UTC maintenance window** gating automatic rollouts. Automatic rollouts preserve at least one online schedulable node per `(provider, arch)` pool when two or more exist.
- **Per-node policy & pinning:** Set any node to `inherit`, `auto`, `manual`, or `pinned` (with an optional hold reason). Pinned nodes are skipped by automatic updates and **Update all** unless an admin explicitly confirms a forced single-node update.
- **Rollout controls:** Start, pause, resume, or cancel fleet rollouts from **Admin → Nodes**. Individual updates can be cancelled during `queued`, `staging`, `draining`, or `quiescing`; once the worker enters `applying` (binary swap), cancellation is rejected (`409 Conflict`) so the atomic swap and rollback watchdog finish deterministically.

### Linux hardened applier (`lab-node-updater.path` & `.service`)

On Linux KVM hosts, `lab-node.service` remains unprivileged (`User=lab-node`, `ProtectSystem=strict`, `NoNewPrivileges=yes`, root-owned `/usr/local/bin/lab-node`). `sudo lab-node service install` (and `lab-node join`) installs two companion units:

- `/etc/systemd/system/lab-node-updater.path` — watches `/var/lib/lab-node/updates/apply.request` (rate-limited).
- `/etc/systemd/system/lab-node-updater.service` — a `Type=oneshot` root applier with `RestrictAddressFamilies=AF_UNIX` (zero network access), `ProtectSystem=strict`, `ProtectHome=yes`, `PrivateTmp=yes`, and `TimeoutStartSec=120s`. It consumes `apply.request` first, copies staged files via `O_NOFOLLOW`, independently re-verifies `.minisig` + trusted comments + dropped-privilege `--version`, atomically swaps `/usr/local/bin/lab-node`, refreshes `/usr/local/libexec/testlab/testlab-docker-user` if needed, and manages `.lab-node.prev` rollback.

Existing Linux nodes enrolled before automatic updates were added report `remote_update = false` until upgraded once manually (or until `sudo lab-node service install` is re-run):

```sh
sudo lab-node upgrade --version <semver>
sudo lab-node service install
sudo systemctl restart lab-node
```

## Self-hosted releases (zero CI)

You do not need GitHub Actions or public GitHub Releases to build, sign, and roll out `lab-node` updates. Use `deploy/release-node.sh` locally on your build machine(s) and host the signed binaries directly on `labd`:

### 1. Generate a signing keypair once (outside the git repo)

```sh
deploy/release-node.sh --init-key
```

This creates an Ed25519 Minisign keypair at `${XDG_CONFIG_HOME:-~/.config}/testlab/release.key` (`0600`) and `release.key.pub` (`0644`), refuses paths inside the repository, and prints the exact public key lines to embed in `crates/lab-node-bin/src/upgrade.rs` (`EMBEDDED_RELEASE_PUBLIC_KEYS`) and `deploy/install-node.sh` (`RELEASE_PUBLIC_KEYS`).

### 2. Build, codesign (macOS), sign & verify locally

Run on each target host (Linux `x86_64` / `aarch64`, Apple Silicon macOS `aarch64-apple-darwin`), or pass `--binary <path> --target <triple>` for a prebuilt binary:

```sh
deploy/release-node.sh
# Emits ./dist/releases/v<ver>/:
#   lab-node-v<ver>-<triple>
#   lab-node-v<ver>-<triple>.minisig
#   SHA256SUMS
```

On macOS, `deploy/release-node.sh` runs `codesign` (ad-hoc by default, or Developer ID via `--sign-identity` / `APPLE_SIGNING_IDENTITY`) **before** Minisign pre-hashed signing (`minisign -S -H`), then immediately verifies the signature and trusted comment bindings.

### 3. Publish to `labd` (or optional GitHub Releases)

Choose any of three delivery options—workers always enforce local `.minisig` verification regardless of where the bytes are fetched:

- **Web UI upload (recommended):** Open **Admin → Nodes → Updates** (`/admin/nodes?tab=updates`) and upload the `lab-node-v<ver>-<triple>` binary and its `.minisig` file. `labd` validates the filename, binary header, and Minisign structure and stores both in your configured artifact backend (`LocalFS` or R2).
- **Controller host CLI import:** Import directly on the controller host without opening a browser:
  ```sh
  labd node release import \
    ./dist/releases/v<ver>/lab-node-v<ver>-<triple> \
    ./dist/releases/v<ver>/lab-node-v<ver>-<triple>.minisig
  ```
- **Local directory fallback (`LAB_NODE_RELEASES_DIR`):** Copy signed artifacts atomically into a directory mounted into `labd`:
  ```sh
  deploy/release-node.sh --copy-to /var/lib/testlab/releases
  ```
- **Optional GitHub Releases:** If you also publish on GitHub, pass `--gh-release` (with optional `--draft` / `--prerelease`) to `deploy/release-node.sh`, or trigger `.github/workflows/release.yml` on `v*` tags.

Workers default to `update_source = "auto"` (try `labd` first, fall back to GitHub Releases on `404`). For air-gapped deployments, set `update_source = "controller"` in `config.toml` so workers never contact GitHub.

## Offline nodes & ownership isolation

- If a worker disconnects (or misses 75 seconds of heartbeats), `labd` marks it **Offline** and skips it in reconciler and lifecycle sweeps without clobbering machine states. Actions against machines on an offline node fail fast with `503`.
- Every Linux KVM worker enforces ADR-0003 instance ownership using the `labd_instance_id` delivered in `Welcome`, refusing hypervisor RPCs until `Welcome` arrives and never touching `Foreign` or unmanaged VMs.
