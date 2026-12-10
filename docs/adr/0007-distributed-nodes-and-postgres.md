# ADR-0007: Distributed Compute Nodes, Unified `lab-node`, and PostgreSQL

**Status:** Proposed (extends [ADR-0001](0001-stack.md), [ADR-0003](0003-instance-ownership.md), [ADR-0004](0004-base-images-from-machines.md), [ADR-0005](0005-network-conditions.md), and [ADR-0006](0006-cloudflare-access-and-remote-mcp.md)).

**Companion design:** [`docs/DISTRIBUTED-DESIGN.md`](../DISTRIBUTED-DESIGN.md)

## Context

Testlab currently runs as a single Linux KVM host (`labd` directly linked to `libvirt`, running `qemu-img`, `xorriso`, `tc`, and SQLite on the same box) plus at most one remote Apple Silicon Mac configured under a singular `[tart]` block in `/etc/labd/labd.toml`.

That coupling creates four operational limits:

1. **No multi-node compute:** `labd` indexes providers by `ProviderKind` rather than `NodeId`, assumes local filesystem paths between `labd` and `libvirtd`, and supports only one static remote Mac node.
2. **High setup and onboarding friction:** Standing up `labd` requires building Rust + Node from source on a host that also has `libvirt`, `docker` (`guacd` on `network_mode: host`), `iptables`, and Cloudflare Access. Adding a node requires `labd node token-gen`, editing `labd.toml`, restarting `labd` (which aborts active jobs), creating Cloudflare Service Tokens, writing `config.toml` by hand, and authoring a LaunchAgent plist or systemd unit manually.
3. **Cloudflare-only ingress and browser auth:** Requiring a Cloudflare Tunnel and Cloudflare Access for every deployment blocks self-hosted HTTPS, LAN, and Tailscale installs (`dev_user` is blocked in production, and Bearer `lab_...` tokens cannot access human-only routes) and forces third-party Service Token setup for every CLI, MCP client, and worker node.
4. **SQLite contention and host-file traps:** Concurrent heartbeats, job log streams, and multi-node reconciler writes contend on SQLite's single-writer lock (`503 db_busy`), and host-side CLI commands (`labd token create`) must run via `sudo -u labd` to avoid root-owned `-wal`/`-shm` files.

## Decisions

### 1. Pure controller `labd` + co-located `lab-node`

`labd` becomes a pure control-plane service with zero `libvirt` C-library link, zero `libvirt` group membership, zero `CAP_NET_ADMIN`, and no host-local `qemu-img` or `xorriso` execution. Every compute host—including a single-host Linux KVM deployment—runs the `lab-node` daemon connecting outbound to `labd` (e.g. `ws://127.0.0.1:7610/api/node/ws` when co-located).

- **Same-host disk fast-path:** When `lab-node` shares a host and filesystem with `labd`, an optional read-only `local_artifact_dir` setting lets `lab-node` SHA-256-verify and hardlink/reflink golden images from `labd`'s central `goldens/` directory without duplicating multi-GiB files or altering the control/RPC/console path.
- **Single-host ergonomics:** `labd init --all-in-one` (bare-metal) or Docker Compose + host `lab-node` setup auto-mints a local join token and joins the co-located node in one step.
- **Console proxy off host-net:** Because all remote and co-located consoles tunnel through `lab-node`, central `guacd` no longer requires Docker `network_mode: host` and shares `labd`'s container loopback via `network_mode: service:labd` (`127.0.0.1:4822` and `TcpBridge` on `127.0.0.1:<ephemeral>`), keeping both unauthenticated TCP ports private from the host and other Compose services.
- **E2E tests:** `FakeProvider` stays available inside `NodeRegistry` under `--features e2e` only, keeping Playwright suites fast without libvirt.
- **Rejected alternative:** Keeping an in-process `LocalNode` libvirt adapter inside `labd`. A solo operator running in-process KVM would never exercise the remote KVM transport, `TcpBridge`, or artifact-sync paths (guaranteed bit-rot), and `labd` would retain root-equivalent `libvirt` group membership, `CAP_NET_ADMIN`, `libvirt.so` dynamic linking, and `guacd` host networking.

### 2. PostgreSQL-only, single-active `labd`

`labd` migrates from SQLite (`sqlx::SqlitePool`) to **PostgreSQL-only** (`sqlx::PgPool`, PostgreSQL 17+ recommended), while remaining a **single-active** controller process guarded by a PostgreSQL session-level advisory leader lock (`pg_try_advisory_lock`) acquired at startup. If a second `labd` process starts against the same database, it exits immediately rather than corrupting in-flight jobs or node sessions.

- **Why PostgreSQL without active-active HA:** `JobManager` locks/cancellation tokens, `EventBus`, `ActiveConsoles`, rate limiters, and worker WebSocket sessions remain in-process—keeping the architecture simple while eliminating `SQLITE_BUSY` write contention under multi-node heartbeats/log streams, removing the `sudo -u labd` SQLite WAL permission trap, and fitting Docker Compose (`labd` + `postgres:17-alpine` + `guacd`) with online `pg_dump`/PITR backups.
- **Required MVCC guardrails:** First-admin election in `upsert_user` serializes via `pg_advisory_xact_lock`; paginated count+list queries use `COUNT(*) OVER()` or `REPEATABLE READ READ ONLY`; `is_db_busy` maps PostgreSQL retryable SQLSTATEs (`55P03`, `40P01`, `40001`, `53300`); `select_node` + `insert_machine(Creating)` serializes through an in-process scheduler `Mutex` to prevent concurrent overcommit.
- **Secrets at rest:** `SecretBox` (ChaCha20-Poly1305) keeps its external 32-byte key file (`/etc/labd/key`, mode `0600`) or Docker `secrets:` mount—never stored in PostgreSQL and never passed as a plain `compose.yaml` environment variable.
- **Developer/CI speed:** Provide an ephemeral PostgreSQL harness (`just test-db` / per-test schema or template DB) so `cargo test` and E2E runs remain fast and zero-config.
- **Rejected alternatives:**
  - *Dual SQLite + Postgres (`sqlx::AnyPool` or dual migration trees):* Doubles SQL/migration/CI maintenance surface across ~145 runtime queries and 9 SQLite-to-Postgres dialect differences (`BOOLEAN`, `$1`, `string_agg`, `IS DISTINCT FROM`, `COLLATE NOCASE`, identity columns).
  - *Active-active multi-instance `labd` HA:* Premature complexity requiring distributed job leasing, cross-instance WS routing, `LISTEN/NOTIFY` event fan-out, and shared console proxying.

### 3. Unified `lab-node` binary and outbound WebSocket Protocol v2

Generalize `crates/lab-tart`'s outbound WebSocket transport into a shared `crates/lab-node` crate (`NodeSession`, `RemoteProvider`, `TcpBridge`, `NodeClient`) wrapping any `Arc<dyn Provider>`. Keep internal provider crates separate (`lab-libvirt`, `lab-tart`), but ship **one user-facing binary name `lab-node`**: Linux builds (`x86_64`, `aarch64`) compile the KVM/libvirt backend; macOS builds (`arm64`) compile the Tart backend with zero libvirt dependencies.

- **Protocol v2 additions:**
  - `Hello` reports `provider`, `arch`, `supported_os`, `labels`, `capabilities` (`live_snapshots`, `hibernate`, `send_key`, `send_mouse`, `net_offline`, `net_isolated`, `net_slow_tc`, `flatten_disk`, `archive_export`, `domain_stats`), optional `max_vms` (removing hardcoded Mac `1..=2` clamping from shared hub code), `cached_images`, `node_version`, and `protocol_version`.
  - Server derives `node_id` strictly from the DB row matching `Bearer labnode_...` and immediately rejects a mismatched `Hello.node_id`.
  - `Welcome` delivers `labd_instance_id`, effective `max_vms`, `memory_reserve_mib`, and artifact transfer config.
  - Add Libvirt-parity RPC ops (`SyncTime`, `SendKey`, `SendMouse`, `Nic`, `ApplyNetwork`, `Claim`, `DomainStats`, `Consoles`, `ExportSize`, `RemoveExported`, `DiscardExport`) plus streaming `RpcProgress`, `RpcLog`, and bidirectional `RpcCancel` so job cancellation aborts in-flight node work and cold image pulls emit live progress (beating reverse-proxy and optional Cloudflare 100s idle timeouts via SSE/MCP keepalives).
  - WebSocket disconnect fails in-flight RPCs cleanly rather than attempting distributed two-phase RPC resume; `MakeImage` safety snapshots (ADR-0004) and resumable chunk offsets handle recovery.
- **SSRF-safe lazy console bridging:**
  - Replace arbitrary host/port targets with `StreamTarget::Console { backend_ref, protocol: Vnc | Spice | Rdp | Ssh }`. The node verifies `DomainClass::Ours` and resolves the authoritative local graphics port or guest IP/port directly from its own hypervisor state.
  - Bind `TcpBridge` lazily in `connect_guacd` for the single chosen console endpoint, fixing the eager-bind leak when a KVM machine exposes VNC, RDP, and SSH simultaneously.
- **Concurrency isolation:** `/api/node/ws` and `/api/node/artifacts/*` use dedicated bounded semaphores outside `hardening.rs`'s 256-permit `http_concurrency` guard so long-lived node sessions and multi-GiB transfers cannot starve human/MCP API requests.
- **Rejected alternative:** Separate `lab-libvirt-node` and `lab-tart-node` user-facing binaries or inbound RPC ports on worker nodes. Outbound-only WSS works behind home/office NAT, Tailscale, and Cloudflare Tunnel with zero firewall openings on compute hosts.

### 4. Content-addressed central artifact store, pull-on-demand node cache, and chunked uploads

Central `labd` owns the canonical artifact store (`library/` ISOs, `goldens/` base images, `archive/` machine archives and golden backups, `recordings/`, `agent/` installers), preserving `library_mount` and `archive_mount` removable-drive guards. Worker nodes own ephemeral VM overlays, build scratch, and a content-addressed read-only image cache (`<node_data_dir>/cache/sha256/<hex>.qcow2`, mode `0444`).

- **Mandatory SHA-256 & pull-on-demand cache:** Every golden image carries a SHA-256 digest. `CreateSpec` references `ImageRef { sha256 }` instead of `labd`-local paths. On cache miss, `lab-node` pulls `GET /api/node/artifacts/{sha256}` (HTTP `Range` resumable) under a per-`sha256` single-flight lock, verifies SHA-256, and creates CoW overlays locally. Cache eviction acquires the same per-`sha256` lock and checks active VM backing files (`qemu-img info`) so a golden is never evicted mid-create. Optional `POST /api/nodes/{id}/cache/warm` pre-stages images.
- **Resumable chunked uploads:** Golden builds (`MakeImage`, catalog builds) and machine archives are 3–25 GiB and must survive WAN/Wi-Fi interruptions without restarting from byte zero. Nodes upload via `POST /api/node/artifacts/uploads` (scoped to `(upload_id, node_id, job_id, max_bytes)` with central free-space preflight) → `PATCH .../uploads/{id}?offset=...` in `<=64 MiB` chunks → `POST .../complete` with full SHA-256 verification before promotion. Keeping chunks `<=64 MiB` also preserves compatibility when deployed behind Cloudflare Free's 100 MiB request cap, and the API permits optional Phase-2 S3-compatible presigned GET/multipart redirects without changing the node contract.
- **Node-local seed ISO generation (`SeedSpec`):** `labd` sends structured `SeedSpec` parameters over WSS; `lab-node` generates `seed.iso` locally (`0640` permissions, deleted with the VM). Plaintext guest passwords never touch `labd` disk. `lab-node` never logs `exec` command/env/stdin/stdout payloads or `SeedSpec` contents.
- **Strict SSRF boundaries & cross-node restore:** `ssrf.rs` (`SafeDnsResolver`) remains untouched for user-supplied URLs; worker artifact clients pin strictly to their configured `server_url` (HTTPS + optional `--ca-cert`; plaintext HTTP allowed only for loopback or explicit `--insecure-http`). Cross-node archive restore rewrites OVMF firmware loader paths to the target node's discovered firmware paths and handles `swtpm` state portability gracefully.
- **Rejected alternatives:** Mandatory shared NFS/Ceph storage (breaks NAT/WAN/Mac nodes and adds heavy ops dependencies), sending multi-GiB images over the single multiplexed WebSocket (head-of-line blocks VNC and heartbeats), or single-request `PUT` uploads (blocked by Cloudflare's 100 MiB cap).

### 5. Self-hosted HTTPS (bundled Caddy), built-in invite-only auth, and zero-restart node enrollment

Node credentials, metadata, limits (`max_vms`, `memory_reserve_mib`, `labels`), and `draining`/`schedulable` flags move from `labd.toml` into PostgreSQL (`nodes` and `node_join_tokens` tables).

- **Primary ingress (bundled Caddy):** Ship prebuilt release binaries (`labd`, `labctl`, `lab-node`) and an official OCI image, with a Docker Compose default stack (`labd` + `postgres:17-alpine` + `guacd` on `network_mode: service:labd` + bundled `caddy`) and a bare-metal `labd init` option. Caddy terminates automatic Let's Encrypt TLS on ports 80/443 and proxies to `labd` on `127.0.0.1:7610`—no Nginx template or third-party tunnel account required, full LAN speed, and direct remote `/mcp` reachability. `labd` reads `X-Forwarded-For` / `X-Real-IP` only when the direct peer is a trusted loopback/Caddy proxy (never spoofable). Bring-your-own reverse proxy, Tailscale/LAN, and Cloudflare Tunnel (`--profile cloudflared` for CGNAT/no port 443) remain optional exposure modes.
- **Primary human auth (built-in invite-only `local` auth):** Replace Cloudflare Access as the mandatory default with built-in invite-only `local` authentication: a one-time first-boot admin bootstrap URL printed at startup, admin-issued single-use invite links (`user_invites`, zero open signup), Argon2id password hashing, optional TOTP 2FA (secret sealed via `SecretBox`), DB-backed revocable `__Host-` `HttpOnly` `Secure` `SameSite=Lax` cookie sessions (preserving `Origin`/`Sec-Fetch-Site` CSRF checks), and per-IP + per-account login throttling. `cloudflare_access` remains supported as an optional auth adapter (demoting ADR-0006's Cloudflare requirement to optional), with generic OIDC deferred to Phase 2.
- **3-step zero-restart join (`lab-node join`):**
  1. An admin (human session only; hard-blocked for `lab_...` Bearer tokens in `check_api_token_route`) mints a short-lived single-use join token (`labjoin_<8hex>_<32B>`, default 15m TTL, optionally bound to `provider`/`name`) via the Web UI or `labctl node token create`.
  2. Operator runs `lab-node join https://<server> --token ...` (or `--token-stdin` / `LAB_JOIN_TOKEN`)—requiring zero Cloudflare Access Bypass or Service Token plumbing on the default Caddy path. `lab-node` runs role-scoped preflight checks (`lab-node doctor`: KVM/libvirt/swtpm/OVMF/DOCKER-USER on Linux; Apple Silicon/Tart/APFS on macOS), auto-detects hardware defaults, and calls `POST /api/node/join` (token in `Authorization` header, never query string; strict IP rate limit; atomic `UPDATE ... WHERE used_at IS NULL AND expires_at > NOW()`).
  3. `labd` returns a unique per-node persistent `labnode_...` secret (only SHA-256 stored in `nodes.token_hash`). `lab-node` writes `0600` credentials to `/etc/lab-node/` (Linux) or `~/.config/lab-node/` (macOS), installs and starts its hardened systemd unit or macOS LaunchAgent, and verifies the live `Hello`/`Welcome` handshake—with zero `labd` restart and zero TOML editing.
- **Optional `--profile cloudflared` notes:** When deployed behind Cloudflare Access, admins can add a single Cloudflare Access Bypass policy scoped strictly to `/api/node/*` (safe because `/api/node/*` enforces 256-bit constant-time bearer tokens, rejects `Origin` headers with `403`, never resolves human users, and rate-limits failures) or pass optional `--cf-client-id` / `--cf-client-secret-file` Service Token flags to `lab-node join`.
- **Day-2 ops & legacy migration:** Support `drain`/`undrain`, live `revoke` (drops WS immediately), `remove`, version-skew reporting in `GET /api/nodes`, `lab-node upgrade` (checksum-verified atomic swap without stopping VMs), and `labctl login`. On upgrade from single-node `[tart]` in `labd.toml`, auto-import once into `nodes` and warn until `[tart]` is removed to avoid TOML-vs-DB split-brain.
- **Rejected alternatives:** Static multi-node TOML blocks requiring `labd` restarts; keeping Cloudflare Tunnel/Access mandatory for every install; shipping full OIDC + passkeys in Phase 1 (unnecessary security scope creep).

### 6. Node-pinned `isolated` networks and preserved ADR-0003 ownership

- **Network conditions (`ADR-0005`):** Move `CAP_NET_ADMIN` and `tc` execution from `labd` to Linux KVM `lab-node` daemons (`NodeCapabilities.net_slow_tc`). Because libvirt's `testlab-isolated-v1` nwfilter is host-local L2 ebtables on `virbr0`, `isolated` groups are **node-pinned** in Phase 1: creating or moving a machine into an existing isolated group pins it to that group's node (and `netcond::peers()` scopes strictly to `m.node_id`); cross-node isolated group assignments return a clear error rather than silently failing to reach peers.
- **Instance ownership (`ADR-0003`):** Every KVM `lab-node` enforces `DomainClass::{Ours, Legacy, Foreign, PreExisting}` and `deletable_files()` identically to today. `lab-node` (KVM/libvirt backend) refuses all hypervisor RPCs until `Welcome` supplies `labd_instance_id`, and never auto-reclaims `Foreign` domains. Reconciler and lifecycle sweeps key on `(node_id, backend_ref)` instead of `(provider, backend_ref)`, preserving `Ours` rows when a node is offline.
- **Rejected alternative:** Cross-host VXLAN/OVS L2 overlays for `isolated` groups in v1 (high firewall/MTU/NAT complexity for rare cross-host isolated tests).

## Consequences

### Superseded or extended ADRs

| ADR | Impact |
|---|---|
| **[ADR-0001](0001-stack.md)** | `labd` switches from embedded SQLite + direct `virt` bindings to PostgreSQL + pure controller; `libvirt` moves into `lab-node`; `guacd` drops host networking on controller-only stacks. |
| **[ADR-0003](0003-instance-ownership.md)** | Ownership stamps and guards execute on every KVM `lab-node` using `labd_instance_id` delivered in `Welcome`; reconciler tracks `(node_id, backend_ref)`. |
| **[ADR-0004](0004-base-images-from-machines.md)** | `MakeImage` safety-snapshot/sysprep/revert invariant is preserved on the owning `lab-node`; flattened `.qcow2` uploads back to central `goldens/` via chunked resumable upload (`<=64 MiB` chunks) with SHA-256 verification. |
| **[ADR-0005](0005-network-conditions.md)** | `CAP_NET_ADMIN` / `tc` moves from `labd.service` to `lab-node.service`; `isolated` groups are node-pinned in Phase 1. |
| **[ADR-0006](0006-cloudflare-access-and-remote-mcp.md)** | Demotes Cloudflare Tunnel and Cloudflare Access from mandatory default to optional (`--profile cloudflared`); makes bundled Caddy (automatic Let's Encrypt) + invite-only `local` auth (with optional TOTP 2FA and trusted-proxy client IP handling) the primary default; isolates node WS/artifact concurrency from `http_concurrency`, keeps `lab_...` hard-blocks on node admin endpoints, and extends `lab-mcp` additively (`list_nodes`, optional `node_id`, per-node capacity/network options). |

### Trade-offs

- **PostgreSQL dependency:** Bare-metal single-host installs now run PostgreSQL (bundled in Compose or local system service) instead of a zero-daemon SQLite file.
- **Two processes on a single host:** Single-host KVM deployments run both `labd` and a co-located `lab-node`, mitigated by `labd init --all-in-one` and the `local_artifact_dir` hardlink/reflink fast-path.
- **Single-active controller:** `labd` does not run active-active HA; controller upgrades still briefly interrupt in-flight jobs while running VMs on worker nodes continue undisturbed and re-sync on reconnect.
- **Cold image pull latency:** The first VM created from an uncached golden image on a new remote node incurs a one-time download (mitigated by `Range` resume, live `RpcProgress`/`RpcLog` streaming, cache-aware scheduling, and `POST /api/nodes/{id}/cache/warm`).
