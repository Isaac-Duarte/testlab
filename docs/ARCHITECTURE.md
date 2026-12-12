# Architecture

Testlab is a self-hosted, vendor-neutral portal for creating, snapshotting, and managing Windows, Linux, and macOS test VMs across a **distributed multi-node compute fleet**. A pure-controller Rust daemon (`labd`) backed by **PostgreSQL 17** orchestrates outbound **Linux KVM** and **Apple Silicon macOS Tart** worker daemons (`lab-node`), serves an embedded SvelteKit 5 web portal and Astro Starlight documentation site, proxies browser consoles through a loopback-isolated `guacd` container, and exposes a native Streamable HTTP `/mcp` server.

> Detailed design specification and ADRs (`0001`–`0009`): [DISTRIBUTED-DESIGN.md](DISTRIBUTED-DESIGN.md), [ADR-0007](adr/0007-distributed-nodes-and-postgres.md), [ADR-0008](adr/0008-generic-software-packs.md), and [ADR-0009](adr/0009-computer-use-control-plane.md).

![Testlab Distributed Topology](diagrams/distributed-topology.svg)

## System Overview

Testlab splits cleanly into two runtime tiers:

1. **Central control plane (`labd` + PostgreSQL 17 + `guacd` + Caddy):**
   - `labd` is a **pure controller** with zero `libvirt` C bindings, zero `libvirt` group membership, zero `CAP_NET_ADMIN`, and no local `qemu-img` or `xorriso` execution.
   - `postgres:17-alpine` stores all cluster state, nodes, jobs, sessions, invites, audit logs, Software Packs, Pack Profiles, and Runbook Scripts. `labd` enforces a **single-active leader guard** using a dedicated PostgreSQL session advisory lock (`PgAdvisoryLock`) with a keepalive + self-fence loop to prevent split-brain execution.
   - `guacd` (`1.6.0`) runs with `network_mode: service:labd` in Docker Compose (sharing container loopback `127.0.0.1:4822` with `labd`'s lazy `TcpBridge` listeners — zero `network_mode: host`, zero published ports).
   - Bundled **Caddy** terminates automatic Let's Encrypt HTTPS on ports `80`/`443` and proxies to `labd` (`127.0.0.1:7610`), with optional bring-your-own reverse proxy, Tailscale/LAN, or `--profile cloudflared` (Cloudflare Tunnel for CGNAT).
   - Both the SvelteKit 5 UI (`web/build`) and Astro Starlight docs (`docs-site/dist`) are embedded into `labd` via `rust-embed` at release build time (zero Node runtime in production).
2. **Outbound compute worker fleet (`lab-node`):**
   - Every compute host — including single-host setups co-located with `labd` — runs `lab-node`, connecting strictly **outbound** over WSS (`/api/node/ws`) and HTTPS. Zero inbound firewall ports are needed on worker hosts.
   - Linux workers (`x86_64` / `aarch64`) embed `lab-libvirt` (KVM/QEMU, `swtpm`, UEFI Secure Boot, `nwfilter`, `tc` with `CAP_NET_ADMIN`).
   - Apple Silicon macOS workers (`arm64`) embed `lab-tart` (Tart, Apple `Virtualization.framework`, APFS `clonefile`, `tart suspend`).

## Workspace Crate Map

The Rust workspace contains fourteen crates under `crates/`, enforcing strict compile-time dependency boundaries verified in CI (`cargo tree -e normal`):

```text
                       lab-core (domain types, Provider trait, API/TS schemas, doctor types)
                      ╱    │           │                 │            ╲
                     ╱     │     lab-node-proto       lab-rfb          ╲
              lab-guac  lab-mcp   ╱    │      ╲       ╱     ╲           ╲
                 │        │  lab-ssrf  │   lab-node  │       │           ╲
                 │        │   ╱   ╲    │       │     │       │            │
                 └────┬───┴──┘     │   ├───────┼─────┤       ▼            ▼
                      ▼            ▼   ▼       │     │  lab-libvirt   lab-tart
                labd (controller) ◄────┼───────┘     │       │            │
                labd-e2e (E2E)    lab-node-worker ───┴───────┴─────┬──────┘
                labctl (CLI+MCP)                                   ▼
                                                          lab-node-bin (`lab-node`:
                                                            linux-* -> lab-libvirt,
                                                            darwin-arm64 -> lab-tart)
```

| Crate | Role | Boundary Guarantee |
|---|---|---|
| `lab-core` | Leaf contract crate: domain models (`Machine`, `NodeInfo`, `NodeCapabilities`, `SoftwarePack`, `PackProfile`, `RunbookScript`), `Provider` trait, `ImageRef`, `SeedSpec`, `TokenScope`, `LabError`, `utoipa::ToSchema`, `ts-rs` exports, `doctor` types, and feature-gated PNG/RGB8 helpers (`png` feature) | Zero HTTP, DB, or hypervisor dependencies |
| `lab-node-proto` | Shared Protocol v2 wire types (`NodeMessage`, `NodeRpcOp`, `StreamTarget`), worker adapter traits (`NodeHooks`, `NodeMetricsProbe`, `ConsoleDialer`, `ProviderConsoleDialer`), `fsutil`, `process`, std-only IP/hostname checks, and session helpers | Zero `reqwest`, `rustls`, `tokio-tungstenite`, `tar`, `backon`, or `object_store` dependencies |
| `lab-ssrf` | Shared SSRF defense: `SafeDnsResolver`, `validate_url_syntax`, `validate_storage_origin`, and hardened `reqwest` download client builders used by `labd` and `lab-node-worker` | Zero `lab-libvirt`, `virt`, or `object_store` dependencies |
| `lab-node` | Controller-side Protocol v2 WSS transport: server-side `NodeSession`, `RemoteProvider` (`impl Provider`), and lazy zero-SSRF `TcpBridge` | Zero `lab-libvirt`, `virt`, `object_store`, `reqwest`, `rustls`, `tokio-tungstenite`, `tar`, or `backon` dependencies |
| `lab-node-worker` | Worker-side runtime: outbound `NodeClient`, `NodeArtifactCache`, `ArtifactNodeHooks`, multipart/chunked `upload`, `archive`, and `seed` ISO builders | Zero `lab-libvirt`, `virt`, or `object_store` dependencies; never linked into `labd` |
| `lab-node-bin` | Thin platform-conditional `lab-node` binary (`join`, `run`, `doctor`, `status`, `service`, `leave`, `upgrade`) with `minisign-verify` signed self-upgrade | Never depends on `labctl`, `object_store`, or controller `lab-node`; compiles `lab-libvirt` on Linux and `lab-tart` on macOS only |
| `lab-libvirt` | Local Linux KVM/libvirt `Provider`: qcow2 overlays & independent CoW forks, Secure Boot OVMF + `swtpm`, internal snapshots, `managedSave`, QGA, `nwfilter`/`tc`, ADR-0003 ownership guard, Linux metrics probe | Never linked into `labd`; zero `reqwest`/`rustls`/`tokio-tungstenite`/`tar`/`backon` deps |
| `lab-tart` | Local Apple Silicon Tart `Provider`: APFS `clonefile` snapshots/clones, `tart suspend`, `tart-guest-agent`, macOS metrics probe (`rustix::fs::statvfs`) | Never linked into `labd`; zero `reqwest`/`rustls`/`tokio-tungstenite`/`tar`/`backon` deps |
| `lab-rfb` | Pure-Rust RFB/VNC client, keyboard/mouse input injector, batched `execute_guest_act` runner, and visual-settle framebuffer differ (ADR-0009) used by `lab-libvirt` and `lab-tart` | Never linked into `labd`; zero hypervisor deps |
| `lab-guac` | Guacamole protocol client, WebSocket relay, live read-only joins, and bounded `.guac` session recorder (`GuacRecorder`) | Depends only on `lab-core` |
| `lab-mcp` | Transport-agnostic MCP JSON-RPC 2.0 server with **60 tools** over `ApiTransport`, enforcing token scopes, optional `machine_prefix`, progress streaming, transient poll retries, and sync wait caps | Shared identically by `labd` (`POST /mcp`) and `labctl mcp` |
| `labd` | Pure controller daemon: Axum API/SSE/WS/MCP, PostgreSQL 17 (`sqlx 0.9`), `NodeRegistry`, atomic scheduler, `JobManager`, unified `ArtifactStore` (`object_store` R2 primary + `LocalFS` fallback), `GuestScriptRunner`, local/TOTP/OIDC/CF auth, embedded SPA & docs | Zero `lab-libvirt`, `virt`, `lab-tart`, `lab-rfb`, `lab-node-worker`, `labd-e2e`, or `reqwest 0.12` deps; E2E fakes excluded from production binaries |
| `labd-e2e` | Separate E2E fake-mode daemon (`crates/labd-e2e`) for browser tests and demos (`FakeProvider`, test identity header/cookie, `/__test/reset`) | Never depended on by `labd`; never deployed |
| `labctl` | HTTP CLI client (`login`, `nodes`, `machines`, `software`, `runbook`, guest automation, controller `doctor`, local stdio `mcp`) | Zero `object_store` dep; talks to `labd` over HTTP + presigned HTTPS only |

## Authentication, Authorization & HTTP Hardening

1. **Pluggable human identity (`crates/labd/src/auth.rs`):**
   - **Built-in invite-only `local` auth (primary default):** First-boot one-time admin bootstrap link (token passed in URL fragment `#token=...`, never logged URL paths), admin-issued single-use invite and password-reset links (`user_invites`, zero open signup), Argon2id password hashing, optional RFC 6238 TOTP 2FA (secret sealed in `SecretBox`, client-side QR SVG, replay protection via `users.totp_last_step`, 10 single-use recovery codes, pre-2FA challenge token), user offboarding (`users.disabled_at`), and DB-revocable `__Host-lab_session` cookies (`HttpOnly`, `Secure`, `SameSite=Lax`) whose revocation actively tears down open SSE streams and console tunnels.
   - **Generic OIDC + PKCE (`S256`):** Optional standards-compliant OIDC (`openidconnect` over workspace `reqwest 0.13`) plugging into the same `IdentityResolver` and DB session model.
   - **Cloudflare Access (optional adapter):** RS256 JWKS verification (`Cf-Access-Jwt-Assertion`) with `allowed_emails` for `--profile cloudflared` deployments.
2. **Scoped Bearer API tokens (`Authorization: Bearer lab_...`):**
   - Used by `labctl` and remote MCP (`POST /mcp`), stored as SHA-256 hashes, verified in constant time, and checked for expiry, revocation, and user `disabled_at` on every request. Never falls back to cookies or Cloudflare Access; `/mcp` rejects browser cookies (`AuthMethod::LocalSession`).
   - Enforces four scopes (`lab:read`, `lab:vm`, `lab:packs`, `lab:guest`), optional server-side `machine_prefix` isolation, and hard `403` blocks on human-only routes (users, invites, team settings, API tokens, node enrollment/mutations, pack/profile/runbook authoring, secret reveals, uploads, guest logins, browser consoles, archive/restore, and catalog image mutations).
3. **HTTP hardening, 3-profile CSP, concurrency isolation & SSRF guards (`hardening.rs`, `ratelimit.rs`, `lab-ssrf` / `ssrf.rs`):**
   - Explicit `Host` allowlist (`allowed_hosts`), exact `Origin` matching (`public_origin`), `Sec-Fetch-Site: cross-site` rejection on cookie-backed mutations, rightmost-untrusted `X-Forwarded-For` parsing against `trusted_proxies` CIDRs, and `CF-Connecting-IP` ignored outside Cloudflare mode (stripped by `deploy/labd.Caddyfile`).
   - Three CSP profiles: strict `default-src 'none'; sandbox` + `Cache-Control: no-store` on `/api/*` & `/mcp`; startup-hashed `script-src 'self' 'sha256-...'` (zero `'unsafe-inline'` scripts) on the SvelteKit SPA; Starlight/Pagefind WASM CSP on `/docs/*`.
   - Separate bounded semaphores keep long-lived `/api/node/ws` connections and multi-GiB `/api/node/artifacts/*` / `/api/images/uploads/*` / `/api/packs/uploads/*` transfers outside the 256-permit `http_concurrency` guard.
   - Shared `lab-ssrf` (`SafeDnsResolver`) enforces HTTPS-only outbound downloads and blocks private, loopback, link-local, metadata, ULA, CGNAT, multicast, and DNS-rebound IP addresses across redirects.

## Node Onboarding, Wire Protocol v2 & Zero-SSRF Consoles

![Zero-Restart Node Onboarding, Protocol v2 & SSRF-Safe Console Relay](diagrams/node-onboarding-and-console.svg)

- **3-step zero-restart join (`lab-node join`):** Human admin mints a single-use 15m `labjoin_...` token → operator runs `lab-node join https://<server> --token-stdin` (runs `lab-node doctor`, calls `POST /api/node/join` with atomic Postgres claim) → `labd` returns a persistent `labnode_...` secret (`0600`), installs `lab-node.service` (Linux) or `io.testlab.node.plist` (macOS), and verifies the live WSS `Hello` ↔ `Welcome` handshake (delivering `labd_instance_id` for ADR-0003 ownership and `artifact_storage_origin`).
- **Priority control lane & credit flow control:** Outbound WSS splits a high-priority control channel (`Heartbeat` 25s, `Ping`/`Pong` with bidirectional 75s watchdog, `Rpc*`, `RpcCancel`, `Stream*` control) drained ahead of zero-copy binary frames (`[stream_id: u32 BE][≤ 64 KiB Bytes]`) via `tokio::select! { biased; }`. Every binary stream (`Console`, `PushFile`, `PullFile { max_bytes }`) enforces a 2–4 MiB credit window so 2 GiB pack pushes never head-of-line block interactive VNC or heartbeats.
- **Lazy zero-SSRF `TcpBridge` consoles:** `POST /api/machines/{id}/console` picks the logical endpoint and mints a 60s single-use ticket without binding any socket. On WebSocket upgrade (`GET /api/console/ws`), `connect_guacd()` binds a single ephemeral `127.0.0.1:<port>` listener, hands it to `guacd` (`network_mode: service:labd`), and opens `StreamTarget::Console { backend_ref, protocol }`. `labd` **never** sends raw `(host, port)` to a worker — `lab-node` verifies `DomainClass::Ours` and resolves the authoritative local graphics/guest port directly from its hypervisor.

## Artifacts, Node Cache, `SeedSpec` & `MakeImage`

![Artifact Flow — R2 Presigned Pull, Dual-Client SSRF Guard & 64 MiB Multipart Uploads](diagrams/image-and-make-image-flow.svg)

- **Unified `ArtifactStore` (`R2ArtifactStore` primary + `LocalFsArtifactStore` fallback):**
  - **Cloudflare R2 (primary):** Implemented on `labd` **only** (`object_store`). `labd` issues 15-minute presigned `GET` (HTTP `Range` resume) and `UploadPart` `PUT` URLs against immutable keys (`goldens/sha256/<hex>.qcow2`, `library/sha256/<hex>.iso`, `archives/<id>.tar`, `packs/sha256/<hex>`), keeping controller local disk at **~1–5 GiB** with zero WAN hairpinning. Fixed `part_size_bytes = 64 MiB` satisfies R2's uniform-part rule (`10048`) up to 640 GiB.
  - **`LocalFS` (air-gapped / single-host fallback):** Authenticated `ServeFile` `200`/`206` Range downloads, per-target `.staging/` chunked uploads with upfront in-flight byte reservations, `/proc/self/mountinfo` removable-drive guards, and optional same-host `local_artifact_dir` reflink (`rustix::fs::ioctl_ficlone`) / `copy_sparse` fast-path (symlinks forbidden).
- **Dual-client SSRF boundary & single-flight cache:** `lab-node` keeps `control_client` (`Bearer labnode_...`, `redirect::Policy::none()`) strictly separate from `object_client` (zero auth headers, HTTPS + `SafeDnsResolver`, pinned to `Welcome.artifact_storage_origin`). Per-`sha256` `Weak<Mutex>` single-flight locks deduplicate concurrent pulls and coordinate with `qemu-img info` backing-chain checks during LRU eviction.
- **Node-local `SeedSpec` ISO & cross-node archives:** `labd` sends structured `SeedSpec` parameters over WSS; `lab-node` builds `seed.iso` (`0640`) locally and deletes it with the VM. Cross-node archives bundle compressed `qemu-img -c` disks + NVRAM + XML + `swtpm/` into uncompressed `.tar` (`tar >= 0.4.45`); restore onto any compatible KVM node rewrites OVMF firmware paths via `FirmwareSet::detect()`.

## Generic Software Packs & Runbooks

![Software Packs & Runbooks Lifecycle](diagrams/software-packs-lifecycle.svg)

- **Four vendor-neutral primitives (ADR-0008):** `software_packs` (portable TOML/UI/GitOps blueprints, zero secrets), `pack_profiles` + `pack_profile_secrets` (environment bindings with `SecretBox` AEAD, purpose-bound AAD), `machine_packs` (1:N multi-pack per VM with `snapshot_meta.packs_snapshot_json` and `images.baked_packs_json`), and `runbook_scripts` (standalone admin-authored scripts).
- **Ephemeral `GuestScriptRunner` & defense-in-depth scrubbing:** Pre-creates locked ephemeral guest directories (`0700` on Linux/macOS; `icacls` `SYSTEM` + `Administrators` only *before* secrets on Windows), writes `0600` `params.json` and `env.sh`/`env.ps1` (zero CLI argument interpolation), enforces `trap`/`finally` cleanup, and scrubs all `secret` and `scrub = true` values (length ≥ 3) in **both UTF-8 and UTF-16LE** across job logs, errors, health JSON, and collected diagnostic zips.
- **Two-tier health checks & 3-layer hybrid log collector:** Combines LSB exit codes (`0`/`1`/`2`/`3`) with optional `$LAB_RESULT_FILE` structured JSON (`checks[]`, `version`, `deferred_cleared`), post-install polling with `deferred_start` support, and a bounded zip collector spanning declarative `logs.paths`, OS-native logs (`Get-WinEvent`, `journalctl -u`, macOS `log show`), and custom `logs.script`.
- **Reference pack:** [`docs/examples/endpoint-agent.pack.toml`](examples/endpoint-agent.pack.toml).

## Scheduling, Lifecycle & Network Conditions

- **Atomic scheduler (`crates/labd/src/services/machines/scheduler.rs`):** Serializes `select_node(s) + insert_machine(Creating)` under an in-process mutex (valid under single-active `labd`), checking target node online/draining status, OS/capability compatibility, RAM reserve, disk space, optional `max_vms`, and cache-affinity scoring (`+1000` when the golden `sha256` is already cached). Batches naturally spread across eligible nodes unless pinned by `node_id` or an `isolated` group.
- **Network conditions (ADR-0005 / ADR-0007):** `normal`, `offline` (`<link state='down'/>`), `isolated` (node-pinned libvirt `nwfilter` `testlab-isolated-v1`), and `slow` (`tc` `netem` + `tbf` + ingress `police` executed on Linux `lab-node` daemons with `CAP_NET_ADMIN`).
- **Lifecycle sweeps:** Automatic expiry (with 24h warning and monotonic grace periods) and idle auto-hibernate/stop (`idle_action = hibernate` default, falling back to `stop` when unsupported or save space is low, with guest clock sync on resume). Offline nodes pause reconciler/lifecycle sweeps cleanly without clobbering machine states.

## Embedded Web UI & Docs Serving

`labd` serves four surfaces on one listener:

- `/api/*` — JSON REST API, SSE `/api/events`, authenticated `/api/openapi.json`, WebSocket `/api/console/ws`, node `/api/node/*`.
- `/mcp` — Streamable HTTP MCP (60 tools, Bearer tokens only, SSE `notifications/progress` + 15s keepalives).
- `/docs/` — Embedded Astro Starlight static site (`docs-site/dist`, bundled `@fontsource-variable/*` fonts, offline Pagefind search).
- `/*` — Embedded Svelte 5 + SvelteKit 3 static SPA (`web/build`, TanStack Query v6, `bits-ui`, zero external CDNs).
