# Testlab

[![CI](https://github.com/Isaac-Duarte/testlab/actions/workflows/ci.yml/badge.svg)](https://github.com/Isaac-Duarte/testlab/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

Self-hosted, vendor-neutral test-machine portal with a **distributed central control plane (`labd`)** and **outbound multi-node compute workers (`lab-node`)**. Teams and AI agents create Windows, Linux, and macOS VMs from reusable base images, open browser consoles, snapshot/fork/hibernate machines, shape network conditions, run portable **Software Packs** and **Runbook Scripts**, and drive GUIs via a native **Computer-Use & MCP control plane** across a fleet of Linux KVM and Apple Silicon macOS Tart hosts.

> Architecture: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) · Distributed design: [docs/DISTRIBUTED-DESIGN.md](docs/DISTRIBUTED-DESIGN.md) · Deployment guide: [deploy/README.md](deploy/README.md) · User & admin docs: `/docs/` on any Testlab (`docs-site/`)

![Testlab Web Portal — Machines Fleet](web/e2e/screenshots/screenshots.spec.ts/machines-team-desktop-linux.png)

<table>
  <tr>
    <td><img src="web/e2e/screenshots/screenshots.spec.ts/wizard-os-desktop-linux.png" alt="New machine provisioning wizard with live RAM and quota estimates" /></td>
    <td><img src="web/e2e/screenshots/screenshots.spec.ts/admin-nodes-desktop-linux.png" alt="Compute nodes fleet management with KVM and Tart capabilities" /></td>
  </tr>
</table>

![Testlab Distributed Topology](docs/diagrams/distributed-topology.svg)

## Highlights

- **Pure-controller `labd` + PostgreSQL 17:** Zero `libvirt`, `qemu-img`, `xorriso`, or `CAP_NET_ADMIN` coupling on the control plane. Single-active leader guard (`PgAdvisoryLock` + self-fence keepalive), embedded SvelteKit 5 SPA, embedded Astro Starlight `/docs/`, REST API, SSE live bus, and native Streamable HTTP `/mcp`.
- **Multi-node outbound compute fleet (`lab-node`):** Single worker binary per platform — Linux KVM/libvirt (`x86_64`, `aarch64`) and Apple Silicon macOS Tart (`arm64`) — connecting strictly outbound over WSS v2 (zero inbound ports on worker hosts). Co-locate `lab-node` on the same box for single-host setups with zero codepath drift.
- **First-class Cloudflare R2 (or `LocalFS` fallback):** Presigned `GET` (with HTTP `Range` resume) and fixed `64 MiB` uniform-part multipart uploads stream multi-GiB golden images, ISOs, archives, and pack artifacts directly between nodes/browsers/`labctl` and R2 (~1–5 GiB controller local disk, zero WAN hairpin, zero egress fees). Air-gapped and single-host LAN deployments can use `LocalFS` with removable-drive mount guards and same-host `ioctl_ficlone` reflinks.
- **Self-contained HTTPS & authentication:** Bundled **Caddy** automatic Let's Encrypt TLS on ports 80/443, invite-only **local auth** (one-time admin bootstrap, single-use invite links, Argon2id passwords, optional RFC 6238 TOTP 2FA with recovery codes, DB-revocable sessions), generic **OIDC + PKCE**, and optional **Cloudflare Tunnel / Access** (`--profile cloudflared`).
- **Generic Software Packs & Runbooks:** Author vendor-neutral packs and standalone runbooks in the Admin UI (including one-click `.pack.toml` / `.runbook.toml` import/export) or via `packs_dir` GitOps. Secrets stay AEAD-sealed in `SecretBox`, parameters are delivered via ephemeral `0700`/`0600` guest directories (never CLI args), health checks support two-tier structured JSON, and a 3-layer hybrid log collector produces UTF-8/UTF-16LE scrubbed zip bundles. See [`docs/examples/endpoint-agent.pack.toml`](docs/examples/endpoint-agent.pack.toml).
- **Computer-Use control plane & native MCP:** Pure-Rust RFB/VNC client (`lab-rfb`) with visual-settle framebuffer diffing, accessibility-tree epoch indexing (`target_ref`), human-in-the-loop (HITL) pause/handoff gates, secret typing without log leakage, and background `.guac` trajectory recording ([ADR-0009](docs/adr/0009-computer-use-control-plane.md)). Exposed via **`labctl`** and **58 MCP tools** (Streamable HTTP `/mcp` and stdio `labctl mcp`) behind scoped Bearer tokens (`lab:read`, `lab:vm`, `lab:packs`, `lab:guest`) and optional server-enforced `machine_prefix` isolation.
- **Zero-SSRF browser consoles:** Central `guacd` sharing `labd`'s container loopback (`network_mode: service:labd`, zero host networking) over lazy `TcpBridge` relays where workers verify `DomainClass::Ours` and resolve local graphics ports directly from the hypervisor, with live read-only **Watch** and `.guac` session recordings.

![Generic Software Packs & Runbooks Lifecycle](docs/diagrams/software-packs-lifecycle.svg)

## Quick start (Docker Compose + `lab-node`)

### 1. Start the central control plane

```sh
git clone https://github.com/Isaac-Duarte/testlab.git && cd testlab

# Configure domain, PostgreSQL password, and optional Cloudflare R2 credentials
cp deploy/.env.example deploy/.env && chmod 600 deploy/.env
$EDITOR deploy/.env

# Generate the 32-byte ChaCha20-Poly1305 encryption key (mounted via Docker secrets, mode 0600)
mkdir -p deploy/secrets && chmod 700 deploy/secrets
od -An -tx1 -N32 /dev/urandom | tr -d ' \n' > deploy/secrets/labd_key
printf '\n' >> deploy/secrets/labd_key
chmod 600 deploy/secrets/labd_key

# Launch labd + PostgreSQL 17 + guacd (service:labd) + Caddy auto-TLS
docker compose -f deploy/compose.yaml up -d
docker compose -f deploy/compose.yaml logs -f labd   # prints the one-time admin bootstrap URL
```

Open `https://<TESTLAB_DOMAIN>` using the bootstrap URL to create the initial admin account. For CGNAT or environments without inbound port 443, start without `caddy` using `docker compose -f deploy/compose.yaml --profile cloudflared up -d postgres labd guacd cloudflared`.

### 2. Join compute worker nodes (zero `labd` restart)

Mint a short-lived single-use join token (`labjoin_...`) from the Web UI (**Admin → Nodes → Add Node**; human Admin session only — Bearer API tokens receive `403`).

On each Linux KVM or Apple Silicon macOS host, install the signed `lab-node` binary (`deploy/install-node.sh`) and join:

```sh
# Remote Linux KVM worker (installs hardened lab-node.service + DOCKER-USER rules):
printf '%s\n' 'labjoin_...' | sudo lab-node join https://testlab.example.com --token-stdin

# Co-located Linux KVM worker on the same host as Docker Compose:
printf '%s\n' 'labjoin_...' | sudo lab-node join http://127.0.0.1:7610 --token-stdin

# Apple Silicon macOS Tart worker (no sudo; installs LaunchAgent io.testlab.node.plist):
printf '%s\n' 'labjoin_...' | lab-node join https://testlab.example.com --token-stdin
```

### Bare-metal alternative (`labd init`)

Prefer native systemd + local PostgreSQL 17? Run the interactive wizard:

```sh
sudo labd init --all-in-one   # pure controller + auto-enrolled co-located KVM lab-node
sudo labd init --controller   # dedicated pure controller only
```

See [deploy/README.md](deploy/README.md) for Cloudflare R2 CORS/lifecycle setup, bare-metal `deploy/install.sh`, backups, and troubleshooting.

## Workspace layout

| Path | Role |
|---|---|
| `crates/lab-core` | Shared domain contracts, `Provider` trait, `NodeInfo`, `SoftwarePack`/`RunbookScript` types, OpenAPI (`utoipa`) & TypeScript (`ts-rs`) schemas, shared `doctor` report types |
| `crates/lab-node-proto` | Lightweight Protocol v2 wire types, worker hook/metrics/console traits, `fsutil`, `process`, and std-only IP/hostname checks |
| `crates/lab-ssrf` | Shared `SafeDnsResolver`, URL/storage-origin validation, and SSRF-hardened `reqwest` download client builders |
| `crates/lab-node` | Controller-side Protocol v2 WSS transport: `NodeSession`, `RemoteProvider`, and lazy zero-SSRF `TcpBridge` |
| `crates/lab-node-worker` | Worker-side runtime: outbound `NodeClient`, `NodeArtifactCache`, `ArtifactNodeHooks`, multipart/chunked uploads, archive & `seed.iso` builders |
| `crates/lab-node-bin` | Platform-conditional `lab-node` worker binary (`linux` → KVM/libvirt; `macos` → Tart): `join`, `run`, `doctor`, `status`, `service`, `upgrade`, `leave` |
| `crates/lab-libvirt` | Linux KVM/libvirt `Provider`: qcow2 overlays & CoW forks, Secure Boot OVMF + `swtpm`, internal snapshots, `managedSave`, QGA, `nwfilter`/`tc`, ADR-0003 ownership guard |
| `crates/lab-tart` | Apple Silicon macOS Tart `Provider`: APFS `clonefile` snapshots/clones, `tart suspend`, `tart-guest-agent`, macOS memory/APFS metrics |
| `crates/lab-guac` | Guacamole client, WebSocket relay, live read-only session joins, and bounded `.guac` session recorder |
| `crates/lab-rfb` | Pure-Rust RFB/VNC client, keyboard/mouse input injector, batched `execute_guest_act` runner, and visual-settle framebuffer differ for worker providers (never linked into `labd`) |
| `crates/lab-mcp` | Transport-agnostic MCP JSON-RPC 2.0 server with 58 tools used by `labd` (`/mcp`) and `labctl mcp` |
| `crates/labd` | Pure controller daemon: Axum API/SSE/WS/MCP, PostgreSQL 17 (`sqlx 0.9`), `NodeRegistry`, `ArtifactStore` (R2 + `LocalFS`), `GuestScriptRunner`, local/TOTP/OIDC/CF auth, embedded UI & docs |
| `crates/labd-e2e` | Separate E2E fake-mode daemon (`labd-e2e`) for Playwright browser tests and demos (never depended on by `labd`) |
| `crates/labctl` | HTTP CLI client (`login`, `nodes`, `machines`, `software`, `runbook`, guest automation, controller `doctor`, stdio `mcp`) |
| `web/` | Svelte 5 + SvelteKit 3 static SPA (`ts-rs` API types, TanStack Query v6, Vitest + Playwright E2E) |
| `docs-site/` | Astro Starlight documentation embedded into `labd` at `/docs/` |
| `deploy/` | [Deployment guide](deploy/README.md), `compose.yaml`, `Dockerfile`, `labd.Caddyfile`, `install.sh`, `install-node.sh`, systemd units |
| `docs/` | [Architecture](docs/ARCHITECTURE.md), [Distributed design](docs/DISTRIBUTED-DESIGN.md), ADRs (`0001`–`0009`), [storage](docs/storage.md), [macOS nodes](docs/mac-node-setup.md), [diagrams](docs/diagrams/), and [reference pack](docs/examples/endpoint-agent.pack.toml) |

## Development & verification

```sh
# Start an ephemeral PostgreSQL 17 test container on tmpfs (port 54329 + /tmp/testlab-pg-sock)
just test-db
export TEST_DATABASE_URL="postgres://testlab:testlab@127.0.0.1:54329/testlab"

just ci-all        # Rust (fmt, clippy, doc, test, test-doc) + web CI + docs CI
./ci.sh            # Full local CI gate including Playwright E2E and cargo-tree boundary checks
./ci.sh --no-e2e   # Same without Playwright browser tests
just test-db-stop  # Stop the ephemeral PostgreSQL 17 container
```
