# Distributed Control Plane & Worker Node Architecture

> **Status:** Proposed Technical Design · **Binding ADR:** [ADR-0007: Distributed Nodes & PostgreSQL](./adr/0007-distributed-nodes-and-postgres.md)

This document specifies how Testlab evolves from a single KVM/libvirt host (with one statically configured macOS Tart node) into a **central controller + multi-node compute architecture** supporting multiple Linux KVM/libvirt nodes and Apple Silicon macOS Tart nodes—while making single-host and multi-host setup substantially simpler than today.

---

## 1. Executive Summary & Key Decisions

Testlab currently couples `labd` tightly to one local `libvirtd` daemon (`crates/labd/src/providers.rs`), one SQLite database sharing disk I/O with QEMU builds (`crates/labd/src/db/mod.rs`), one static `[tart]` node in `labd.toml` (`crates/labd/src/config.rs`), and Cloudflare-only human authentication (`crates/labd/src/auth.rs`). Expanding cleanly to multi-node fleets without breaking single-host simplicity requires three foundational decisions (formalized in [ADR-0007](./adr/0007-distributed-nodes-and-postgres.md)):

### 1.1 Pure Controller `labd` + Co-located `lab-node` (No In-Process Hybrid)

A central design question is whether a single-host install should keep an in-process `LocalNode` (calling `LibvirtProvider` directly inside `labd`) or run `labd` + `lab-node` side by side on the same host over loopback WebSocket (`ws://127.0.0.1:7610/api/node/ws`).

| Dimension | Co-located `labd` + `lab-node` (**Chosen**) | In-Process Hybrid `LocalNode` (Rejected) |
|---|---|---|
| **Codepath parity / bit-rot** | **One execution path.** Solo devs & CI exercise `RemoteProvider`, `TcpBridge`, `SeedSpec`, and artifact cache on every action. | Dual codepaths (`LocalNode` vs `RemoteProvider`). Remote KVM regressions go unnoticed on single-host setups. |
| **Controller blast radius & deps** | `labd` drops `virt` C bindings, `libvirt` group (root-equivalent), `CAP_NET_ADMIN`, `qemu-img`, and `xorriso`. Runs cleanly in a minimal container or dedicated controller host (sized for the central artifact store—~100–500+ GiB unless S3/R2 offload is enabled; see §6.1). | `labd` still links `libvirt.so`, needs `libvirt` group + `CAP_NET_ADMIN` + `ReadWritePaths` systemd plumbing. |
| **`guacd` networking** | Runs with `network_mode: service:labd` (`127.0.0.1:4822` sharing container loopback with `TcpBridge` on `127.0.0.1:<ephemeral>`) — **zero `network_mode: host`** and zero `DOCKER-USER` firewall workarounds. | Requires `network_mode: host` on `guacd` to reach host-loopback QEMU VNC and `virbr0` guest IPs directly. |
| **Single-host setup UX** | Mitigated via `labd init --all-in-one` (or Compose + host `install-node.sh`) which auto-mints a loopback join token and enrolls `lab-node` in one step. | Slightly fewer OS services (1 vs 2), but keeps heavy host build/privilege plumbing in `labd`. |
| **Same-host golden disk duplication** | Mitigated via optional read-only `local_artifact_dir` fast-path on `lab-node`: verifies SHA-256 and reflinks (`FICLONE`, btrfs/XFS) or hardlinks (same UID + same mount under `fs.protected_hardlinks=1`; falls back to copy on ext4 across UIDs/mounts; symlinks forbidden). | Native direct file access, but couples `CreateSpec` to raw host paths. |

**Verdict:** `labd` becomes a **pure controller** with zero hypervisor coupling. Every compute host—including a single-host install—runs `lab-node`. (`FakeProvider` remains compiled only under `--features e2e` for fast in-memory Playwright tests.)

### 1.2 PostgreSQL-Only, Single-Active `labd` (No Dual-Backend, No Active-Active HA)

- **Postgres-only (rejecting SQLite + Postgres dual-backend):** `sqlx::AnyPool` loses type fidelity, breaks `bool`/optional bindings, and forces dual migration trees (`migrations/sqlite` + `migrations/postgres`) and a 2× CI matrix. Switching cleanly to PostgreSQL (~159 runtime `sqlx::query*` calls across 23 files including integration tests; zero `query!` macros) eliminates `SQLITE_BUSY` / `503 db_busy` stalls under concurrent job log streams, reconciler passes, and multi-user writes (note: 25s node heartbeats stay in memory and flush to DB only on connect/disconnect/debounced intervals, and token `last_used_at` is already debounced at 60s), eliminates the `sudo -u labd` `-wal`/`-shm` file-ownership trap (`deploy/README.md:119`), and gives online `pg_dump`/PITR backups in Docker Compose (`postgres:17-alpine`).
- **Explicitly single-active `labd`:** Postgres alone does **not** make `labd` active-active HA—`JobManager::active`, `EventBus`, `ConsoleTickets`, `ActiveConsoles`, `Lifecycle`, `NetState`, `RateLimiters`, `ImageLibrary::busy`, and live worker WebSocket sessions are all in-process (`crates/labd/src/state.rs`). At startup, `labd` acquires a dedicated session-level Postgres advisory lock (`SELECT pg_try_advisory_lock($1)`) and exits with a clear error if another `labd` instance already holds the database, backed by a dedicated-connection keepalive and process-exit self-fence loop (§4.3) to prevent split-brain job reaping.
- **Fast developer & CI testing:** Provide `just test-db` (ephemeral `postgres:17-alpine` container on `tmpfs` or local `initdb`) with per-test isolated schemas/databases so `cargo test` and Playwright E2E stay fast and deterministic.

### 1.3 Direct Self-Hosted HTTPS + Outbound WSS & Resumable Chunked HTTPS

- **Primary ingress — bundled Caddy (automatic Let's Encrypt on ports 80/443):** Fronts `labd` (`127.0.0.1:7610`) with automatic TLS, zero Nginx config templates, zero third-party account dependency, full LAN throughput, and direct HTTPS access for remote Claude `/mcp` clients. Optional exposure modes remain supported: bring-your-own reverse proxy, Tailscale/LAN-only, or `--profile cloudflared` (Cloudflare Tunnel for CGNAT / environments without inbound port 443).
- **Primary human auth — built-in invite-only `local` auth (orthogonal to distributed nodes/Postgres):** First-boot one-time admin bootstrap link, admin-issued single-use invite links (zero open signup), Argon2id password hashing, optional TOTP 2FA with backup/recovery codes, password/TOTP reset & user offboarding, and DB-backed revocable session cookies—making Testlab fully self-contained out of the box, with `cloudflare_access` as an optional adapter and OIDC in Phase 5. Because `labd` already isolates human auth behind `IdentityResolver` (`auth.rs:95-101`) and mounts `/api/node/*` outside `require_user`, built-in local auth + Caddy is architecturally independent of multi-node/Postgres and can ship on its own cadence (Phase 4).
- **Outbound-only worker connectivity (zero inbound ports on nodes):**
  - *Control & interactive streams:* Persistent outbound WebSocket (`wss://<server>/api/node/ws`, or `ws://127.0.0.1:7610/api/node/ws` co-located) carrying JSON RPCs, heartbeats (25s, keeping NAT/proxy/optional Cloudflare connections alive), cancellation/progress/log frames, and multiplexed ≤ 64 KiB binary frames (console VNC/RDP/SSH tunnels and guest file push/pull) with a **priority control lane** and **per-stream credit flow control** so bulk transfers never head-of-line block interactive consoles or liveness pings.
  - *Bulk artifacts (golden `.qcow2`, ISOs, `MakeImage`, archives):* Authenticated HTTPS endpoints (`/api/node/artifacts/*`, plus admin human/CLI chunked ISO uploads at `/api/images/uploads/*`) using HTTP `Range` downloads and **≤ 64 MiB chunked resumable uploads** for WAN/Wi-Fi transfer resilience (also staying safely under optional Cloudflare Free's 100 MiB body limit) without head-of-line blocking interactive VNC/RPC traffic on the WebSocket.

---

## 2. System Topology & Crate Architecture

![Testlab Distributed Topology](./diagrams/distributed-topology.svg)

In the primary deployment, bundled **Caddy** terminates TLS on ports 80/443 and reverse-proxies to `labd` on `127.0.0.1:7610` (with optional BYO-proxy, Tailscale/LAN, or `--profile cloudflared` profiles). All worker nodes connect strictly outbound over WSS + HTTPS.

### 2.1 Workspace Crate Map

The existing `crates/lab-tart` transport (`protocol.rs`, `hub/{mod,session}.rs`, `bridge.rs`, `provider.rs`, `node/client/`) already implements ~80% of a generic worker transport. We extract it into a shared `lab-node` crate and ship **one user-facing worker binary (`lab-node`)** per platform:

```text
                        lab-core (domain models, Provider trait, API/OpenAPI/TS schemas,
                                  PNG/CPU-pct/XML/AGENT_HINT pure helpers)
                     ╱      │        │         │          ╲
                    ╱       │        │         │           ╲
             lab-guac   lab-mcp   lab-node  lab-libvirt   lab-tart
               │         │       ╱    │    ╲    │            │
               │         │      ╱     │     ╲   │            │
               └────┬────┴─────┘      │      └──┴───┐    ┌───┘
                    ▼                 │             ▼    ▼
              labd (pure controller)  │      lab-node (unified worker binary:
              labctl (CLI + doctor)   │       linux-* -> KVM/libvirt,
                                      │       darwin-arm64 -> Tart)
```

| Crate | Role | Key Dependencies |
|---|---|---|
| `lab-core` | Leaf contract crate: `Machine`, `NodeInfo`, `NodeCapabilities`, `Provider` trait, `ImageRef`, `SeedSpec`, `ApiError`, OpenAPI/TS exports, plus extracted pure helpers (`encode_rgb8_png`, `stats::cpu_pct`, `AGENT_HINT`, `xml::esc`) | `serde`, `uuid`, `time`, `utoipa`, `ts-rs`, `thiserror` |
| `lab-node` *(new)* | Shared Protocol v2 wire types (`NodeMessage`, `NodeRpcOp`, `StreamTarget`), server-side `NodeSession`, `RemoteProvider` (`impl Provider`), `TcpBridge` (lazy loopback tunnel), and generic worker `NodeClient` wrapping any `Arc<dyn Provider>` + `NodeMetricsProbe` + `ConsoleDialer` | `lab-core`, `tokio`, `tokio-tungstenite`, `futures-util`, `reqwest` |
| `lab-libvirt` | Local KVM/libvirt `Provider` implementation, XML generation, qcow2 overlays/clones, UEFI NVRAM, snapshots, `managedSave`, QGA, `nwfilter`/`tc`, ADR-0003 ownership guards (`guard.rs`), plus Linux node metrics probe. **No longer a dependency of `labd`.** | `lab-core`, `virt`, `tokio`, `roxmltree`, `rustix` |
| `lab-tart` | Local Apple Silicon Tart `Provider` implementation (replacing custom `TartRunner`) + macOS metrics probe (`vm_stat`, APFS free space). Transport/hub/bridge code moves into `lab-node`. | `lab-core`, `tokio` |
| `lab-node-bin` *(binary `lab-node`)* | Single user-facing worker binary compiled with `lab-libvirt` on `linux-*` and `lab-tart` on `darwin-arm64`. Subcommands: `join`, `run`, `doctor`, `status`, `service`, `leave`, `upgrade`. | `lab-node`, `lab-libvirt` *(linux)* / `lab-tart` *(macos)*, `clap` |
| `labd` | Pure central controller: Axum REST/SSE/WS/MCP, Postgres (`sqlx`), `NodeRegistry`, scheduler, `JobManager`, artifact/archive store, `guacd` tunnel orchestration, embedded SPA & docs. **Zero `virt` C-library or local hypervisor deps.** | `lab-core`, `lab-node`, `lab-guac`, `lab-mcp`, `axum`, `sqlx` (postgres), `aws-lc-rs`, `argon2` |
| `labctl` | HTTP CLI client (`login`, `nodes`, `machines`, etc.), stdio MCP wrapper, and shared `doctor` check library (split by `--role controller\|kvm-node\|tart-node`). | `lab-core`, `lab-mcp`, `clap`, `reqwest` |

### 2.2 Concrete Code Couplings to Decouple

Every coupling in today's codebase that blocks distributed nodes:

| File / Symbol | Current Coupling | Target Decoupled Design |
|---|---|---|
| `crates/labd/src/providers.rs`: `Registry`, `BuiltProviders`, `build_with_tart` | `HashMap<ProviderKind, Arc<dyn Provider>>`; singleton `libvirt` + singleton `tart_hub` | `NodeRegistry` (`RwLock<HashMap<NodeId, Arc<NodeHandle>>>`) backed by Postgres `nodes` table |
| `crates/labd/src/state.rs`: `Inner.{providers, tart_hub, tart_token_sha256, probe}` | Singleton Tart fields + local host `HostProbe` | `Inner.nodes: Arc<NodeRegistry>`; cluster/per-node capacity aggregated from `NodeRegistry` |
| `crates/labd/src/services/machines/mod.rs:125`: `provider_for(st, &m.provider)` | ~25 callers resolve provider by `ProviderKind` | `node_for(st, &m.node_id)` resolving `Arc<NodeHandle>` (fails fast if node offline) |
| `crates/labd/src/images/golden.rs:130-139`, `main.rs:228` | `KeySender` trait + `impl KeySender for LibvirtProvider` | Delete `KeySender`; use `Provider::send_key` (`lab-core/src/provider.rs:176`) directly via `RemoteProvider` |
| `crates/labd/src/images/mod.rs:248,351-364` | `ImageLibrary.tart_hub` checks single Tart node online | Query `NodeRegistry` for any online schedulable node supporting `OsFamily::MacOs` |
| `crates/labd/src/images/{golden,desktop,custom,mod}.rs` | Reads `data_dir/machines/<vm>/disk0.qcow2`, runs `xorriso`/`qemu-img` on `labd`, stores `sha256: None` (`custom.rs:511`) | Node-local `SeedSpec` ISO generation, node-local flatten + mandatory SHA-256, chunked upload-back to central store |
| `crates/labd/src/services/archive.rs` & `lab-libvirt/src/storage.rs` | Passes `labd`'s `archive_dir` `&Path` to `export`/`import_export`; leaves `swtpm` on source host | Node stages compressed export + bundled `swtpm`, uploads chunks to `labd`; restore downloads to any compatible KVM node + rewrites OVMF paths |
| `crates/labd/src/{screenshot.rs:86, lifecycle/state.rs:146, guest.rs:456}` | Imports `encode_rgb8_png`, `stats::cpu_pct`, `agent::AGENT_HINT` from `lab_libvirt` | Move pure utility functions/constants into `lab-core` so `labd` drops `lab-libvirt` dependency |
| `crates/labd/src/reconciler.rs:103,116,148` & `lifecycle/sweep.rs:24,55,70` | Keys machines/stats/ownership by `(ProviderKind, backend_ref)` | Key by `(NodeId, backend_ref)`; skip offline nodes without marking machines `Unknown` |
| `crates/labd/src/services/machines/admission.rs:110,278-414,587` | Hardcodes `admit_local_host` vs `admit_tart` and local `st.storage.require_space_as(Data)` | Unified per-node scheduler + admission checking target node RAM, disk, and optional `max_vms` |
| `crates/labd/src/netcond.rs:78,95,139,168` | Probes `labd`'s `/proc/self/status` `CAP_NET_ADMIN`; `peers()` filters by `ProviderKind` | Check target node's `NodeCapabilities.net_slow_tc`; scope `isolated` peers to `m.node_id` |
| `crates/labd/src/api/nodes.rs:73,128` | Single-node `st.tart_hub` + single `st.tart_token_sha256` from TOML | DB-backed multi-node auth on `/api/node/ws` + `POST /api/node/join` + full `/api/nodes` CRUD |
| `crates/lab-tart/src/hub/mod.rs:53,178,208` | Hardcodes `ProviderKind::Tart`, `clamp(1, 2)` `max_vms`, Mac error messages | Generalized in `lab-node` (`max_vms: Option<u32>`, provider-agnostic messages) |
| `crates/labd/src/api/console/mod.rs:141` & `lab-tart/src/provider.rs:279` | Eagerly binds `VncBridge` inside `consoles()` before `pick_endpoint()` | Return logical endpoints in `consoles()`; bind `TcpBridge` lazily in `connect_guacd()` for picked endpoint only |
| `crates/labd/src/storage/migrate.rs` | Coupled to SQLite `wal_checkpoint` + `lab_libvirt::storage::Host` | Split into controller artifact-store migration vs `lab-node` local VM storage tooling |

---

## 3. Unified Node Wire Protocol v2 (`lab-node`)

Protocol v2 evolves `crates/lab-tart/src/protocol.rs` (v1) into a provider-agnostic protocol shared by KVM and Tart workers. JSON control messages travel on WebSocket text frames (`NodeMessage`), and high-throughput byte streams travel on binary frames prefixed with `[stream_id: u32 BE][payload]` (max chunk `64 KiB`).

### 3.1 Handshake, Identity Verification & Liveness

1. **Pre-upgrade auth (`GET /api/node/ws`):**
   - Rejects any request containing an `Origin` header (`403`, CSWSH defense).
   - Extracts `Authorization: Bearer labnode_<8hex>_<secret>`, enforces `auth_failures` IP rate limit, looks up the candidate row in `nodes` by `token_prefix`, and verifies SHA-256 in constant time (`subtle::ConstantTimeEq`).
   - **Authoritative identity:** The server derives `authed_node_id` strictly from the authenticated DB row—never trusting client-asserted identity.
2. **`Hello` → `Welcome` (15s handshake bound):**
   - Node sends `Hello`:
     ```rust
     NodeMessage::Hello {
         protocol_version: u32,        // 2
         node_id: String,              // MUST match authed_node_id; mismatch -> Close + reject
         node_name: String,
         node_version: String,         // semver for skew detection
         provider: ProviderKind,       // Libvirt | Tart
         arch: String,                 // "x86_64" | "aarch64"
         supported_os: Vec<OsFamily>,  // e.g. [Windows, Linux] or [MacOs]
         capabilities: NodeCapabilities,
         capacity: NodeCapacity,       // includes cached_images: Vec<String> (sha256s or OCI refs)
     }
     ```
   - `NodeCapabilities` (serialized booleans, probed dynamically on the worker at startup and refreshed on heartbeat):
     - `live_snapshots`, `hibernate`, `send_key`, `send_mouse`, `net_offline`, `net_isolated`, `net_slow_tc` (probed via node `/proc/self/status` `CAP_NET_ADMIN`), `flatten_disk`, `archive_export`, `domain_stats`.
   - Server validates `protocol_version == 2`, `hello.node_id == authed_node_id`, and `hello.provider == db_node.provider`, then replies:
     ```rust
     NodeMessage::Welcome {
         protocol_version: u32,
         labd_instance_id: String,          // ADR-0003 ownership UUID from labd DB
         effective_max_vms: Option<u32>,    // e.g. Some(1..=2) on macOS, None on KVM
         memory_reserve_mib: u64,           // max(server_override, node_local_reserve)
         artifact_chunk_bytes: u64,         // default 64 MiB (Cloudflare Free safe)
     }
     ```
   - **ADR-0003 startup invariant:** `lab-node` (KVM/libvirt backend) **refuses all hypervisor RPCs until `Welcome` delivers `labd_instance_id`**, initializes its `LibvirtProvider` ownership context with that exact `labd_instance_id`, and enforces `DomainClass::{Ours, Legacy, Foreign, PreExisting}` identically to today's `lab-libvirt/src/guard.rs`—never auto-reclaiming `Foreign` domains.
   - **Atomic session replacement:** A new authenticated session for `node_id` atomically supersedes any stale session, failing the old session's in-flight RPCs/streams and closing the stale socket.
   - **Immediate sync on reconnect:** Activating a session updates `nodes.last_seen_at`, marks the node `Online`, and triggers `st.reconcile.notify_one()` + a `netcond` drift check for that node's machines.
3. **Heartbeats, Liveness & Backpressure Isolation:**
   - Node sends `Heartbeat { capacity, capabilities }` + WebSocket `Ping` every `25s` (`HEARTBEAT_INTERVAL`). `Heartbeat` updates live capacity and `last_seen_at` **in memory** (`NodeRegistry`); DB `nodes.last_seen_at` is written on connect/disconnect and debounced periodically (not every 25s).
   - **Decoupled metrics sampling:** `sample_capacity()` runs in its own background/bounded task on `lab-node` so slow libvirt or disk I/O never delays `Ping` or `Heartbeat` frames.
   - **Bidirectional liveness watchdog:** Server tears down stalled sessions after `75s` (`LIVENESS_TIMEOUT`) with zero inbound frames and transitions the node to `Offline`. `lab-node` runs an equivalent `75s` inbound-activity / `Pong` watchdog so silent NAT/firewall drops close half-open sockets cleanly instead of hanging until OS TCP timeout.
   - **Priority control lane & non-blocking reader:** Both server and node split outbound framing into a **high-priority control channel** (`Heartbeat`, `Ping`/`Pong`, `Rpc*`, `RpcCancel`, `StreamOpen`/`StreamReady`/`StreamCredit`/`StreamFin`/`StreamClose`) and a **bulk data channel** (binary stream chunks), drained with `tokio::select! { biased; ... }`. Neither side ever awaits an untimed `outbound_tx.send(Pong)` or a 30s-blocking `stream_tx.send()` inline inside the single WS `reader_fut`; slow stream consumers never freeze control traffic or drop `StreamClose`.
   - **Per-stream credit flow control:** Every binary stream (`Console`, `PushFile`, `PullFile`) starts with a bounded credit window (e.g., 2–4 MiB) replenished via `StreamCredit { stream_id, bytes }` as the consumer drains data. Bulk `PushFile` transfers (including 100 MiB–2 GiB agent installers) and stalled console consumers backpressure only their own stream without saturating the shared WebSocket or starving VNC/RDP/SSH and RPCs.

### 3.2 RPC Operations, Progress, Logs & Cancellation

`NodeMessage` extends v1's `RpcRequest`/`RpcResponse` with streaming updates and cooperative cancellation:

```rust
NodeMessage::RpcRequest  { id: u64, timeout_ms: u64, op: NodeRpcOp }
NodeMessage::RpcProgress { id: u64, progress: f32 }        // node -> labd (0.0..=1.0)
NodeMessage::RpcLog      { id: u64, message: String }      // node -> labd (forwarded to JobCtx + MCP SSE)
NodeMessage::RpcCancel   { id: u64 }                       // labd -> node (aborts in-flight task)
NodeMessage::RpcResponse { id: u64, result: Result<NodeRpcResult, RpcError> }
```

- **Why `RpcLog`, `RpcProgress`, and `RpcCancel` matter:** Cold golden image pulls, `qemu-img convert`, and Windows sysprep run for minutes. `RpcLog`/`RpcProgress` stream live milestones to the Web UI and MCP SSE (`notifications/progress`, keeping connections alive past Cloudflare's 100s timeout). `RpcCancel` lets job cancellation abort the remote node's `CancellationToken` (stopping downloads, `qemu-img`, or staging) instead of leaking work on the worker.
- **Complete `NodeRpcOp` set (full `Provider` parity):**
  - *Discovery & stats:* `List`, `State`, `Claim`, `DomainStats`.
  - *Lifecycle:* `Create { spec: RemoteCreateSpec }`, `Clone { spec: CloneSpec }`, `Start`, `Stop { backend_ref, force, timeout_secs }`, `Hibernate`, `DiscardSavedState`, `Reboot`, `Delete`, `Resize`.
  - *Snapshots:* `Snapshots`, `Snapshot`, `Revert`, `DeleteSnapshot`.
  - *Guest & input:* `IpAddress`, `GuestPing`, `SyncTime`, `Exec`, `Screenshot`, `SendKey`, `SendMouse`.
  - *Consoles:* `Consoles { backend_ref }` → `Vec<ConsoleEndpoint>` (logical endpoints only; no socket bound yet).
  - *Networking:* `Nic { backend_ref }` → `NicInfo`, `ApplyNetwork { backend_ref, plan: NetworkPlan }` → `NicInfo`.
  - *Artifacts & archives:* `EnsureImage { image: ImageRef }` (used for pre-warming), `FlattenAndUpload { backend_ref, upload: UploadGrant }`, `ExportAndUpload { backend_ref, upload: UploadGrant }`, `ImportFromArtifact { export: MachineExport, artifact: ArtifactRef, base_image: Option<ImageRef> }`, `ExportSize`, `RemoveExported`, `DiscardExport`.
- **Disconnect semantics & explicit reconciliation recovery rules:** If the WebSocket drops while an RPC is in flight, `NodeSession::fail_all` fails the RPC cleanly with `LabError::Backend`. Testlab does **not** attempt distributed 2PC RPC replay in v1; instead, each mutating flow defines explicit, non-destructive recovery semantics:
  - *`Create`:* Mark DB row `Error` (keeping `node_id`, `backend_ref`, and `setup_incomplete` metadata). Reconciler must **not** silently flip a half-initialized `Error` VM to healthy `Stopped`/`Running` (skipping readiness, `clean` snapshot, agent install, and `netcond`); surface as incomplete/error for explicit retry or delete.
  - *`Delete`:* On disconnect/`Backend` error, keep the DB row in `MachineState::Deleting` (never overwrite to `Error`) so `reconciler::handle_missing` automatically cleans up the row, recordings, and `netcond` state once the node reconnects and confirms the domain is gone (or retries deletion).
  - *`Clone`:* Never delete the child DB row on uncertain disconnect (`Backend` error); keep it in `Creating`/`Error` so reconnect reconciles or cleans up under the original owner rather than re-adopting an orphaned domain under `first_admin`.
  - *`MakeImage`:* Keep the ADR-0004 `before-base-image` safety snapshot and preserve the pending `images` row + `upload_sessions` entry across transient WS blips so chunked upload resume works; if the node disconnects after generalization before revert, retain the snapshot and trigger auto-revert (or clear one-click revert) on reconnect.
  - *`Archive` (`RemoveExported` safety):* Once the archive bundle and `manifest.json` are durably promoted on `labd`, treat `LabError::NotFound` from `RemoveExported` as success; on any other `RemoveExported` error/disconnect, **never delete the written archive directory**—preserve the valid archive and surface an actionable cleanup warning so neither the VM nor the archive can be lost.
  - *`Restore`:* Transition the machine through an explicit `Restoring` state (recording `target_node_id`) before invoking `ImportFromArtifact`. On disconnect, reconnect reconciles against `target_node_id` (adopting the restored domain into the existing machine row rather than deadlocking on `409 Conflict` same-node or adopting a duplicate `imported` VM under `first_admin` cross-node).
  - *`BuildGolden` / `CloudBuild`:* Persist active build VM `(node_id, vm_name)` while pending and reap orphaned stopped or running `tl-golden-*` VMs on **node reconnect** (not only at `labd` startup).

### 3.3 SSRF-Safe Multiplexed Streams (`StreamTarget`)

```rust
pub enum StreamTarget {
    /// Console TCP relay (VNC, RDP, or SSH). The node resolves the authoritative local
    /// graphics port or guest IP/port from its own hypervisor state after verifying ownership.
    Console {
        backend_ref: String,
        protocol: ConsoleProtocol,
    },
    /// Host-to-guest file transfer (labd streams chunks -> StreamFin -> node writes to guest).
    PushFile {
        backend_ref: String,
        guest_path: String,
        size_bytes: u64,
    },
    /// Guest-to-host file transfer (node reads from guest -> streams chunks -> StreamClose).
    PullFile {
        backend_ref: String,
        guest_path: String,
        max_bytes: u64,
    },
}
```

**Security invariant (Zero-SSRF Console Tunneling):** `labd` **never** sends an arbitrary `(host, port)` in `StreamTarget`. For `StreamTarget::Console { backend_ref, protocol }`, `lab-node` first runs `guard::ensure_access(..., Access::Use)` (KVM) or instance ownership verification (Tart), then looks up the VM's authoritative loopback graphics port (`Vnc`/`Spice`) or live guest IP (`Rdp` → `3389`, `Ssh` → `22`) directly from the hypervisor before dialing. A compromised controller cannot pivot a worker node into scanning the worker's LAN.

---

## 4. Database Schema & PostgreSQL Migration Plan

### 4.1 New & Updated Tables (PostgreSQL DDL)

```sql
-- Compute nodes (replaces static [tart] in labd.toml and implicit local libvirt host)
CREATE TABLE nodes (
    id                  TEXT PRIMARY KEY,              -- slug, e.g. "kvm-main", "mbp-m4"
    name                TEXT NOT NULL,
    provider            TEXT NOT NULL,                 -- 'libvirt' | 'tart'
    arch                TEXT NOT NULL DEFAULT '',
    token_prefix        TEXT NOT NULL UNIQUE,          -- 'labnode_<8hex>' for O(1) lookup
    token_hash          TEXT NOT NULL,                 -- lowercase hex SHA-256
    draining            BOOLEAN NOT NULL DEFAULT FALSE,
    schedulable         BOOLEAN NOT NULL DEFAULT TRUE,
    memory_reserve_mib  BIGINT NOT NULL DEFAULT 0,
    max_vms             INTEGER NULL,                  -- NULL = unlimited (KVM); 1..=2 (Tart)
    labels_json         TEXT NOT NULL DEFAULT '[]',
    capabilities_json   TEXT NOT NULL DEFAULT '{}',
    version             TEXT NULL,
    last_seen_at        TEXT NULL,                     -- RFC 3339 UTC
    created_at          TEXT NOT NULL
);

-- Short-lived one-time enrollment tokens (15m default TTL, admin human-only)
CREATE TABLE node_join_tokens (
    id              TEXT PRIMARY KEY,
    token_prefix    TEXT NOT NULL UNIQUE,              -- 'labjoin_<8hex>'
    token_hash      TEXT NOT NULL,                     -- SHA-256
    suggested_name  TEXT NULL,
    expected_provider TEXT NULL,                       -- optional pin ('libvirt' | 'tart')
    created_by      TEXT NOT NULL REFERENCES users(id),
    created_at      TEXT NOT NULL,
    expires_at      TEXT NOT NULL,
    used_at         TEXT NULL,
    used_by_node_id TEXT NULL REFERENCES nodes(id) ON DELETE SET NULL
);

-- Built-in invite-only local human auth sessions (primary default, Phase 4 / orthogonal)
CREATE TABLE user_sessions (
    id              TEXT PRIMARY KEY,
    user_id         TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    token_hash      TEXT NOT NULL UNIQUE,              -- SHA-256 of session cookie (full sessions only; never pre-2FA challenges)
    created_at      TEXT NOT NULL,
    expires_at      TEXT NOT NULL,
    last_seen_at    TEXT NOT NULL,
    revoked_at      TEXT NULL
);

-- Admin-issued single-use user invite & password-reset links (zero open signup)
CREATE TABLE user_invites (
    id              TEXT PRIMARY KEY,
    email           TEXT NOT NULL,
    role            TEXT NOT NULL,                     -- 'admin' | 'member'
    purpose         TEXT NOT NULL DEFAULT 'invite',    -- 'invite' | 'password_reset'
    token_hash      TEXT NOT NULL UNIQUE,              -- SHA-256 of single-use token
    created_by      TEXT NOT NULL REFERENCES users(id),
    expires_at      TEXT NOT NULL,
    used_at         TEXT NULL,
    created_at      TEXT NOT NULL
);

-- Single-use hashed TOTP recovery codes (generated on 2FA enrollment)
CREATE TABLE user_totp_recovery_codes (
    id              TEXT PRIMARY KEY,
    user_id         TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    code_hash       TEXT NOT NULL,                     -- Argon2id or SHA-256 of high-entropy backup code
    used_at         TEXT NULL,
    created_at      TEXT NOT NULL
);

-- Persistent resumable chunked upload sessions (node artifacts & admin ISO uploads)
CREATE TABLE upload_sessions (
    id              TEXT PRIMARY KEY,
    node_id         TEXT NULL REFERENCES nodes(id) ON DELETE SET NULL,
    user_id         TEXT NULL REFERENCES users(id) ON DELETE SET NULL,
    job_id          TEXT NULL REFERENCES jobs(id) ON DELETE SET NULL,
    purpose         TEXT NOT NULL,                     -- 'golden' | 'archive' | 'iso'
    target_kind     TEXT NOT NULL,                     -- 'data' | 'archive' | 'library'
    expected_sha256 TEXT NULL,
    max_bytes       BIGINT NOT NULL,
    written_bytes   BIGINT NOT NULL DEFAULT 0,
    staging_path    TEXT NOT NULL,                     -- inside target_kind's .staging/ dir (same mount)
    expires_at      TEXT NOT NULL,
    created_at      TEXT NOT NULL
);
-- users table gains:
--   password_hash       TEXT NULL   (Argon2id, used in local auth mode)
--   totp_secret_sealed  TEXT NULL   (sealed via SecretBox for optional TOTP 2FA)
--   totp_last_step      BIGINT NULL (replay protection: rejects reused 30s TOTP windows)
--   disabled_at         TEXT NULL   (admin offboarding: blocks login, sessions, and API tokens)

-- machines table updates:
-- 1. Add node_id TEXT NOT NULL REFERENCES nodes(id)
-- 2. Unique index on (node_id, backend_ref) replacing (provider, backend_ref)
-- 3. Drop legacy machine_guest.seed_path (seeds are now node-local ephemeral ISOs)
-- 4. images.sha256 becomes mandatory (NOT NULL for state = 'ready')
```

### 4.2 Consolidated PostgreSQL Migration (All 10 SQLite → Postgres Conversions)

All ~159 runtime `sqlx::query*` calls across 23 files (`db/*.rs` [84 across 10 files], `images/store.rs` [15], `agent/mod.rs` [18], `estimates.rs` [4], `api/tour.rs` [3], `secrets.rs` [2], `storage/migrate.rs` [7], `e2e.rs` [3], plus 23 queries across 6 integration test files under `crates/labd/tests/`) migrate cleanly via a single consolidated Postgres baseline migration (`migrations/0001_initial.sql`) replacing SQLite migrations `0001`–`0020`:

1. **Parameter placeholders:** `?1`/`?2` (and positional `?` in `db/recordings.rs`, `storage/migrate.rs`) → `$1`/`$2`.
2. **Native booleans (incl. Rust bindings):** Replace `INTEGER` `0`/`1` columns (`machines.{gpu,agent_installed,shared,imported,keep_running,disk_expand_pending}`, `images.{managed,custom,agent_first_boot}`, `machine_guest.password_sealed`, `machine_agent.start_on_boot`, `snapshot_meta.running`, `console_recordings.capped`) with `BOOLEAN` and SQL literals `TRUE`/`FALSE`, and update `RecordingRow.capped` + bindings in `db/recordings.rs:22,37,61,85` from `i64` to `bool`.
3. **64-bit floats:** Convert `jobs.progress REAL` (`migrations/0001_init.sql:46`, bound to Rust `Option<f64>` in `db/jobs.rs:22,73,110`) to `DOUBLE PRECISION` (Postgres `REAL` is 32-bit `FLOAT4` and fails `sqlx` runtime type checks with `f64`).
4. **String aggregation:** `group_concat(..., char(10))` (`images/store.rs:74-77`) → `string_agg(..., chr(10))`.
5. **Case-insensitive uniqueness/matching:** Replace all 4 `COLLATE NOCASE` sites (`0004_agent.sql:12`, `db/machines.rs:215`, `images/store.rs:217`, `agent/mod.rs:837`) with `LOWER(col)` expressions and standalone functional unique indexes (`CREATE UNIQUE INDEX ... ON agent_profiles (LOWER(name))` — never inline `UNIQUE (LOWER(name))` inside `CREATE TABLE`, which is invalid Postgres syntax).
6. **Null-safe inequality:** `IS NOT ?2` (`db/machines.rs:283,391`) → `IS DISTINCT FROM $2`.
7. **Subquery alias:** Add `) AS sub` on `db/jobs.rs:172-174` (`SELECT at, message FROM (...) AS sub ORDER BY id`).
8. **Auto-increment keys:** `INTEGER PRIMARY KEY AUTOINCREMENT` (`audit_log`, `job_log`, `job_timings`) → `BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY`.
9. **Upsert conflict syntax:** `INSERT OR IGNORE` (`0016`, `0020`) → `INSERT ... ON CONFLICT (...) DO NOTHING`.
10. **Driver & pool types:** `pub type Db = sqlx::PgPool` (`db/mod.rs:43`); replace `&mut sqlx::SqliteConnection` in `db/jobs.rs:144` (`add_job_log_line`) with `&mut sqlx::PgConnection`; remove SQLite `PRAGMA` / `0600` `.sqlite/-wal/-shm` chmod logic.

### 4.3 Mandatory MVCC Concurrency & Error-Mapping Fixes

- **First-admin race (`db/users.rs:94-101` `upsert_user`):** Under Postgres `READ COMMITTED`, `CASE WHEN EXISTS (SELECT 1 FROM users)` allows two simultaneous first sign-ins to both become `Admin`. Fix: acquire `SELECT pg_advisory_xact_lock(hashtext('testlab:users:first_admin'))` inside the transaction before the `INSERT`.
- **Consistent pagination snapshots (`db/jobs.rs:269`, `db/audit.rs:156`):** `COUNT(*)` + `SELECT ... LIMIT/OFFSET` inside a default `READ COMMITTED` transaction can observe skewed counts. Fix: wrap the two queries in `SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY` (do **not** use `COUNT(*) OVER()`, which returns zero rows and misreports `total = 0` when `offset >= total`).
- **Single-active leader guard with self-fencing (`db/mod.rs`):** On startup, open one dedicated persistent connection (outside the query pool) and execute `SELECT pg_try_advisory_lock($1)` with bound `i64` key `0x544553544C414231` (`'TESTLAB1'`). If `false`, abort startup immediately with an actionable message. Because Postgres releases session advisory locks immediately if that connection drops (PG restart, network blip, `idle_session_timeout`), run a background **keepalive + self-fence loop** on the dedicated connection (periodic `SELECT 1` + lock check); if the connection drops or the lock is lost, immediately cancel `state.shutdown` and terminate the process so a second `labd` cannot cause split-brain.
- **Postgres busy/contention mapping (`error.rs:85` `is_db_busy`):** Map `PoolTimedOut` plus Postgres SQLSTATEs `55P03` (`lock_not_available`), `40P01` (`deadlock_detected`), `40001` (`serialization_failure`), and `53300` (`too_many_connections`).
- **Clean greenfield PostgreSQL cutover (no SQLite import shim):** No backwards compatibility with legacy SQLite files is required—`labd` boots directly against PostgreSQL using `migrations/0001_initial.sql` (no `labd db import-sqlite` migration tool).
- **`SecretBox` key handling (`secrets.rs`):** Continue loading the 32-byte ChaCha20-Poly1305 key from a `0600` file (`key_file = "/run/secrets/labd_key"` in Docker Compose via Docker `secrets:` or `0600` bind mount; `/etc/labd/key` on bare metal). **Never** pass the secret key as a plain `LABD_KEY` environment variable in `compose.yaml` (which leaks into `docker inspect`).

---

## 5. Scheduling, Admission, Consoles & Network Conditions

![Node Onboarding and Zero-Inbound-Port Console Flow](./diagrams/node-onboarding-and-console.svg)

### 5.1 Atomic Scheduler & Unified Per-Node Admission

Replace `provider_kind_for(os)` + `admit_local_host` / `admit_tart` (`services/machines/admission.rs`) with `crates/labd/src/services/machines/scheduler.rs`:

1. **Serialized placement lock:** Under Postgres MVCC, concurrent `POST /api/machines` requests could both pass capacity checks and overcommit a node. Acquire an in-process `st.scheduler_lock: tokio::sync::Mutex<()>` (valid because `labd` is single-active) around `select_node(s) + insert_machine(state = Creating)`.
2. **Candidate filtering:**
   - Node is `Online`, `schedulable == true`, and `draining == false`.
   - `node.supported_os.contains(&req.os)`.
   - If `req.node_id` is explicitly provided, restrict to that single node (return a clear `409 Conflict` / `422` if offline, draining, or incompatible OS).
   - If `req.network_condition` is non-normal, node must report the matching capability (`net_offline`, `net_isolated`, or `net_slow_tc`).
   - **Node-pinned isolated groups:** If `network_condition == Isolated`, check all non-archived machines in the same `group_key` (`group:<name>` or `owner:<id>`). If any exist on node `N`, pin placement strictly to `N` (fail with an actionable error if `N` is offline, draining, or conflicts with an explicit `req.node_id`).
3. **Per-node admission check (uniform across KVM and Tart):**
   - `reserve = max(db_node.memory_reserve_mib, cap.memory_reserved_mib)`.
   - `pending_mib` = sum of `memory_mib` for machines on `node_id` in `Creating | Starting` (plus earlier items in a batch).
   - Require `cap.memory_available_mib - reserve - pending_mib >= need_mib`.
   - Require `cap.data_free_gib >= min_disk_free_gib` (e.g., `20 GiB` for Tart, `CLONE_NEED_BYTES` + safety margin + uncached golden size on cache miss for KVM).
   - If `effective_max_vms = Some(limit)`, require `max(db_active_on_node, cap.running_vms) + add_slots <= limit`.
4. **Scoring (when `req.node_id` is omitted):**
   - Primary boost (`+1000`): node's `cached_images` already contains the requested `sha256` / OCI ref (avoids cold multi-GiB download).
   - Secondary score: highest free-RAM ratio (`usable_ram_mib / cap.memory_total_mib`) to spread load evenly across nodes.
5. **Batch creation (`POST /api/machines/batch`):**
   - Tracks virtual `(pending_mib, pending_slots, pending_disk)` per node while iteratively placing `1..=count` machines across eligible nodes—so a 6-VM batch naturally spreads across 2–3 KVM nodes unless pinned by `node_id` or an `isolated` group. If only `fit < count` VMs fit across the cluster, returns the existing `batch_capacity_error(fit, count, reason)`.
6. **Cloning (`POST /api/machines/{id}/clone`):**
   - Always pins to `source.node_id` for O(1) node-local CoW/APFS clones (`lab-libvirt/src/clone.rs`, `tart clone`). Admission checks `source.node_id`'s disk & (if `start: true`) RAM/slots.

### 5.2 Draining, Offline-Node Semantics, Reconciler & Lifecycle

- **Draining (`PATCH /api/nodes/{id} { draining: true }`):**
  - Blocks all new machine placements, golden builds, and archive restores targeting that node.
  - Existing VMs on the node remain visible and controllable (start/stop/hibernate/console/delete); admins also get a convenience action to stop or hibernate all running VMs on a draining node before maintenance.
- **Offline nodes:**
  - `NodeRegistry` marks a node `Offline` on WebSocket close or 75s liveness timeout.
  - **Reconciler (`reconciler.rs`):** Iterates online nodes only, matching by `(node_id, backend_ref)`. Offline nodes are skipped—their machines keep their last-known DB state (never clobbered to `Unknown`, and adopted rows are never forgotten).
  - **Lifecycle sweep (`lifecycle/sweep.rs`):** `collect_domain_stats` and `ours` key by `(NodeId, String)` and skip offline nodes quietly (no spurious timeout warnings; idle/expiry actions pause safely until reconnect).
  - **API / UI feedback:** `Machine` carries `node_id` (and hydrated `node_status` or UI lookup from `/api/nodes`). Any mutating action on a machine whose node is offline fails immediately with `503` / `backend` error `"Node '<name>' is offline"`.

### 5.3 Console Routing: Central `guacd` + Lazy `TcpBridge`

- **Central `guacd` wins over per-node `guacd` (with WAN hairpinning caveat):** Keeping one `guacd` beside `labd` preserves zero extra dependencies on macOS/Linux workers, zero inbound worker ports, central `.guac` recording (`RecordingTarget`), and live read-only session joining (`ActiveConsoles` `guacd` connection IDs). In Docker Compose, `guacd` uses `network_mode: service:labd` (completely off `network_mode: host`, zero host ports exposed): `labd` and `guacd` share container loopback so `labd` dials `127.0.0.1:4822` and `guacd` dials `labd`'s `TcpBridge` on `127.0.0.1:<ephemeral>`, keeping both unauthenticated TCP ports private from other Compose services.
  - *Topology caveat:* If `labd` + `guacd` run on a remote WAN VPS while both the browser user and the compute node sit on the same LAN, interactive console traffic hairpins across the WAN twice (`VM → lab-node → WSS raw VNC to VPS → guacd → WSS to LAN browser`), adding 2× WAN RTT and consuming LAN uplink. For LAN-heavy teams, host `labd` on the LAN (or co-located on a compute host).
- **Fixing the eager-bind listener leak:**
  - *Today:* `TartProvider::consoles()` (`crates/lab-tart/src/provider.rs:279-312`) eagerly binds a `VncBridge` listener during `POST /api/machines/{id}/console`. On a remote KVM node returning VNC + RDP + SSH, eager binding would leak 2 unused listeners per request for 75s.
  - *New flow:* `provider.consoles()` returns purely logical endpoints (`ConsoleEndpoint` with `protocol`, `scope`, credentials/password). `POST /api/machines/{id}/console` runs `pick_endpoint()` and stores `(node_id, backend_ref, picked_protocol, creds)` in the 60s `Ticket`—binding **zero** sockets.
  - When the browser upgrades `GET /api/console/ws`, `connect_guacd()` (`api/console/tunnel.rs`) binds a **single** single-use `TcpBridge` right before dialing `guacd` (tight 10s accept timeout), drops the listener on first accept, and opens `StreamTarget::Console { backend_ref, protocol }` over the node's WebSocket.

### 5.4 Network Conditions (`tc` & Node-Pinned `isolated` Groups)

- **Host-local `CAP_NET_ADMIN`:** Remove `has_net_admin()` from `labd` (`netcond.rs:78`). Each Linux `lab-node` probes its own `/proc/self/status` `CapEff` and reports `capabilities.net_slow_tc` in `Hello`/`Heartbeat`. `labd` validates `NetworkCondition` against the target node's capabilities (`options_for_node`), and `GET /api/network-conditions` exposes both cluster-wide availability and per-node capability details.
- **Node-pinned `isolated` groups (Phase 1):** Libvirt's `testlab-isolated-v1` `nwfilter` operates at Layer-2 (`ebtables`) on a single host's `virbr0`. In Phase 1, isolated groups are pinned to a single node:
  - `netcond::peers()` filters peers to `other.node_id == m.node_id`.
  - Creating a machine in an existing isolated group auto-pins it to that group's node (Section 5.1).
  - Moving an existing machine on Node B into an isolated group already active on Node A returns `409 Conflict` with a clear hint (*"Isolated group '<g>' is on node '<A>'. Create a machine on '<A>' or use a new group name."*).
  - Cross-host L2 overlays (VXLAN/OVS) are explicitly deferred to avoid host-firewall/MTU fragility in v1.

---

## 6. Content-Addressed Image, Seed, `MakeImage` & Archive Flows

![Image Cache, Seed ISO, and Chunked MakeImage Flow](./diagrams/image-and-make-image-flow.svg)

### 6.1 Mandatory Content Addressing & Central Artifact Store

- **Single source of truth & realistic sizing:** Central `labd` owns the canonical artifact store (`library/` ISOs, `goldens/` base qcow2s, `archive/` machine archives + image backups, `recordings/` `.guac`, `agent/` installers), retaining `/proc/self/mountinfo` removable-mount guards (`library_mount`, `archive_mount`) on the controller.
  - **Controller storage & WAN trade-off:** Plan controller storage realistically: a minimal 2-Windows + 2-Linux lab consumes **~100–160 GiB** centrally (Windows ISOs ~5–7 GB each, Windows goldens ~14–22 GiB each, Ubuntu Desktop ~5.4 GB, custom `MakeImage` goldens 5–25 GiB, flattened archives 6–20+ GiB, up to 25 GiB in-flight `.part` staging, plus `.guac` recordings up to 256 MiB default each); a full 4-Windows catalog + active team custom images/archives reaches **~250–500+ GiB**. Moreover, placing `labd` on a remote VPS with LAN KVM nodes causes **20–50 GB WAN hairpins** per golden build, `MakeImage`, or archive/restore (until optional S3/R2 offload lands in Phase 5). Size the controller with attached block/local storage (or host `labd` on the LAN) rather than a 20–50 GB micro-VPS.
- **Mandatory SHA-256:** Every `ready` image in `images` must have a non-null `sha256` (fixing `images/custom.rs:511`).
- **Logical `ImageRef` in `RemoteCreateSpec`:** Replaces raw host paths (`CreateSpec::{base_image, install_media}`):
  ```rust
  pub enum ImageRef {
      Artifact { image_id: Uuid, sha256: String, size_bytes: u64, format: String },
      Oci { reference: String }, // Tart macOS images
  }
  ```

### 6.2 Pull-on-Demand Node Cache, Single-Flight & Safe Eviction

- **Cache layout on KVM `lab-node`:** `<node_data_dir>/cache/sha256/<hex>.qcow2` (or `.iso`), mode `0444`.
- **Co-located same-host fast path (`local_artifact_dir`):** When `lab-node` runs on the same host as `labd`, configuring `local_artifact_dir = "/var/lib/testlab/goldens"` (read-only) lets `lab-node` verify SHA-256 and clone into `cache/sha256/` without HTTP transfer while keeping 100% of control/RPC paths identical, subject to Linux filesystem constraints:
  - **Reflink (`FICLONE`, preferred):** On **btrfs** or **XFS** (with reflink), `ioctl(FICLONE)` succeeds on `0444` files across different UIDs (`labd`/container UID → `lab-node`) and across bind mounts on the same superblock with zero disk duplication.
  - **Hardlink (`linkat`, `fs.protected_hardlinks=1`):** Linux defaults to `fs.protected_hardlinks=1`, which returns `EPERM` when a non-root `lab-node` tries to hardlink a `0444` file owned by a different UID (`labd` or a Docker container UID), and returns `EXDEV` across any two mounts (including bind mounts and Docker named volumes). Hardlinking only works when `labd` and `lab-node` share both the **same UID** and the **same mount**.
  - **ext4 fallback:** `FICLONE` returns `EOPNOTSUPP` on ext4; if UIDs or mounts differ on ext4, `lab-node` falls back to a local file copy (still avoiding network/HTTP overhead, at the cost of a local copy).
  - **Symlinks strictly forbidden:** `lab-node` must **never** symlink `cache/sha256/<hex>.qcow2` to `local_artifact_dir`: `lab-libvirt/src/lifecycle.rs:81,154` calls `canonicalize()` on `base_image`, which would embed raw `labd` paths into QEMU backing chains—breaking cache-eviction accounting and VM isolation if `labd` moves or deletes files.
- **Single-flight pull:** On cache miss, `lab-node` acquires a per-`sha256` `tokio::sync::Mutex` so concurrent creates don't double-download, streams `GET /api/node/artifacts/{sha256}` with HTTP `Range` resume (emitting `RpcProgress`/`RpcLog` back to `labd`), verifies SHA-256 into a `.part` file, `chmod 0444`, and atomically renames into place.
- **Safe eviction (race-free):** Before evicting LRU cache entries (when cache exceeds `max_cache_gib` or node free space dips below threshold), `lab-node` holds the per-`sha256` single-flight lock **and** scans local VM backing files (`qemu-img info`)—never evicting any image referenced by an existing VM (running, stopped, or hibernated) or an active create.
- **Optional pre-warming:** Admins can call `POST /api/nodes/{id}/cache/warm { image_id }` to pull a golden image onto a node ahead of time via `NodeRpcOp::EnsureImage`.

### 6.3 Node-Local `SeedSpec` ISO Generation

- `labd` stops running `xorriso` and stops writing `seed.iso` to `<data_dir>/seeds/`.
- Instead, `RemoteCreateSpec` carries `seed: Option<SeedSpec>` (`volume_label`, `files: Vec<(String, Vec<u8>)>` — ~350 KiB–1 MiB of cloud-init YAML or Windows unattend XML) over the encrypted WSS channel.
- `lab-node` generates `<node_data_dir>/machines/<vm>/seed.iso` locally (using a pure-Rust ISO9660 writer or node-side `xorriso`), sets restrictive permissions (`0640`, owner `lab-node`, group `libvirt-qemu`/`kvm`), and deletes it automatically when `provider.delete()` removes the machine directory. Plaintext guest passwords never touch `labd`'s disk.

### 6.4 Resumable Chunked Uploads (`MakeImage`, Catalog Builds & Archives)

Transferring 5–25 GiB Windows goldens or machine archives over WAN/Wi-Fi in a single monolithic `PUT` risks losing hours of progress on a transient disconnect (and breaks optional Cloudflare Free's 100 MiB body limit / 100s idle timeout). All node→controller bulk uploads use a **resumable chunked protocol**:

1. **Grant & upload session start (`POST /api/node/artifacts/uploads`):** When dispatching `FlattenAndUpload` / `ExportAndUpload`, `labd` includes a scoped `UploadGrant { grant_id, max_bytes, expires_at }` bound to `(node_id, job_id, purpose)`. After flattening and hashing locally, the node calls `POST /api/node/artifacts/uploads { grant_id, size_bytes, sha256 }` (with `Bearer labnode_...`); `labd` verifies the grant, enforces `size_bytes <= max_bytes`, runs central free-space preflight **accounting for upfront in-flight byte reservations** (`Storage::require_space` subtracts all active reserved bytes across concurrent uploads/jobs from `statvfs` free space so concurrent 5–25 GiB transfers cannot race to `ENOSPC`), persists a row in `upload_sessions`, and returns `{ upload_id }`.
2. **Chunked upload (`PATCH /api/node/artifacts/uploads/{upload_id}?offset=<bytes>`):**
   - Authenticated with the node's `Bearer labnode_...` (verified against `session.node_id`).
   - Each chunk is **≤ 64 MiB** (bounding retry cost on flaky links and staying safely under optional Cloudflare Free's 100 MiB cap), carrying `X-Chunk-Sha256` and `Content-Length`.
   - **Per-target staging directories (zero `EXDEV`):** `labd` writes chunks into a staging folder on the **same filesystem/mount as the destination** (`<data_dir>/images/golden/.staging/<upload_id>.part`, `<archive_dir>/.staging/<upload_id>.part`, or `<library_dir>/.staging/<upload_id>.part`) so atomic `rename()` on finalize never fails with `EXDEV` when `archive_dir` or `library_dir` live on separate mounts.
   - `labd` verifies `offset == current_written`, enforces `current_written + len <= max_bytes`, appends to the `.part` file, updates `written_bytes`, and returns `{ written_bytes }`. Resuming after a disconnect simply queries `HEAD .../uploads/{upload_id}` for `written_bytes` and resumes from that offset.
   - **Orphan `.part` garbage collection:** On startup, `labd` sweeps all `.staging/*.part` files that have no live non-expired `upload_sessions` row; a periodic TTL reaper deletes expired/cancelled `upload_sessions`, unlinks their `.part` files, and releases their in-flight space reservations.
   - **Dedicated semaphore:** `/api/node/artifacts/*`, `/api/images/uploads/*`, and `/api/node/ws` use dedicated bounded semaphores **outside** `hardening.rs`'s 256-permit `http_concurrency` semaphore so bulk transfers never starve interactive UI/API traffic.
   - **Admin/CLI chunked ISO uploads (`POST|PATCH|HEAD|POST(complete) /api/images/uploads/*`):** Because containerized and remote controllers cannot rely solely on host-local paths in `POST /api/images/register` (`api/images.rs:86-109`), admins (human session or `labctl`) can upload 5–7 GB Windows ISOs directly to `library_dir/.staging/` using the exact same ≤ 64 MiB resumable chunked protocol and reservation/GC machinery.
   - **Optional S3/R2 object storage offload (Phase 5):** When S3/R2 object storage is configured on `labd`, `GET /api/node/artifacts/{sha256}` returns `302` to a short-lived presigned GET URL, and chunked uploads coordinate S3 multipart presigned part URLs—offloading both controller disk capacity and data-plane bandwidth entirely from `labd`.
3. **Finalize (`POST /api/node/artifacts/uploads/{upload_id}/complete { sha256 }`):** `labd` verifies the full-file SHA-256 matches, atomically `rename()`s within the target mount into `goldens/`, `archive/`, or `library/`, deletes the `upload_sessions` row (releasing its reservation), and updates Postgres.

### 6.5 `MakeImage`, Catalog Builds & Cross-Node Archive/Restore

- **Custom `MakeImage`:** Runs on the machine's owning `lab-node`. Preserves ADR-0004's safety invariant: takes `before-base-image` snapshot → generalizes (`sysprep`/`linux-generalize.sh`) → flattens locally (`qemu-img convert -O qcow2`) → computes SHA-256 → uploads via ≤ 64 MiB chunks → hardlinks flattened file into node's own `cache/sha256/` (immediately warm!) → reverts & deletes `before-base-image` snapshot.
- **Catalog Builds (`Autounattend` Windows & `CloudBuild` Linux Desktop):** `labd` schedules the build onto an eligible KVM node with sufficient RAM and `2× expected_golden` free disk. The node pulls the required ISOs/base qcow2, creates `tl-golden-*`, drives install via `Provider::send_key` + `exec`, flattens, computes SHA-256, and uploads back via chunked upload.
- **Cross-node Archive & Restore:**
  - *Archive:* Owning node compresses disks (`qemu-img convert -c`), bundles domain XML + optional `swtpm` state into an archive bundle, uploads chunks to `labd`'s `archive_dir/.staging/` (preserving `archive_mount` guard), `labd` atomically promotes the archive and writes `manifest.json` (with sealed guest credentials), then calls `RemoveExported`. If `RemoveExported` returns `NotFound`, treat as already removed; on any other `RemoveExported` error or WS disconnect, **never delete the written archive directory**—keep the valid archive intact and report an actionable cleanup warning.
  - *Restore:* Can target **any** online, schedulable KVM node. `labd` marks the machine `Restoring` (with `target_node_id`), target node pulls the compressed archive, re-links against its local cached golden (`qemu-img convert -B` if `sha256` matches), **rewrites OVMF UEFI loader/VARS template paths** to match the target node's discovered firmware (`FirmwareSet::detect()` — handling `/usr/share/OVMF` vs `/usr/share/edk2/ovmf` distro differences), restores bundled `swtpm` state best-effort (with clear warning if incompatible/missing; BitLocker is already disabled), and defines the domain.

---

## 7. Server & Node Setup / Onboarding DX

### 7.1 Central Server Deployment Options

Both deployment models run the exact same `labd` binary, Postgres schema, and `labd.toml` bootstrap schema (shrunk to bootstrap-only keys: `listen`, `database_url`, `data_dir`, `key_file`, `public_origin`, `allowed_hosts`, `trusted_proxies`, `[auth]`, `guacd_addr`):

1. **Docker Compose Stack (Recommended default for dedicated servers & multi-node teams):**
   - Ships `deploy/compose.yaml` with `labd` (`ghcr.io/.../labd`), `postgres:17-alpine`, `guacd` sharing `labd`'s container loopback via `network_mode: service:labd` (`127.0.0.1:4822`, **no `network_mode: host`**), and **bundled `caddy`** (automatic Let's Encrypt TLS on ports 80/443 fronting `labd`, no Nginx template needed). Optional profiles support `--profile cloudflared` (for CGNAT / no port 443) or disabling bundled Caddy for bring-your-own reverse proxy / Tailscale-only installs.
   - `SecretBox` key mounted via Docker `secrets:` (`0600` file at `/run/secrets/labd_key`).
   - Zero host Rust/Node build, zero `libvirt`/`CAP_NET_ADMIN`/polkit/`DOCKER-USER` plumbing on the controller.
   - If the same Linux machine also runs KVM VMs, run native `lab-node` on the host joining `ws://127.0.0.1:7610`.
2. **Bare-Metal Single-Binary Installer + `labd init` Wizard:**
   - Prebuilt signed release binaries (`labd`, `labctl`, `lab-node` for `linux-x86_64`, `linux-aarch64`, `darwin-arm64`) eliminate on-host compilation (`--from-source` stays an opt-in fallback).
   - Interactive `labd init [--all-in-one | --controller]`: configures Postgres connection (or local Postgres), picks exposure (**Caddy auto-TLS** default vs BYO-proxy / Tailscale / optional Cloudflare Tunnel), generates `0600` key + systemd units, and in `--all-in-one` mode automatically enrolls the co-located `lab-node`.

### 7.2 Human Auth Modes (Built-in Primary, Cloudflare Optional — Orthogonal Track)

Built-in invite-only `local` auth and bundled Caddy are **architecturally orthogonal** to distributed nodes and PostgreSQL (`IdentityResolver` is already abstracted at `auth.rs:95-101`, and `/api/node/*` sits outside `require_user`). They can ship independently of the multi-node phases (scheduled in Phase 4).

- **Mode 1 — Built-in Invite-Only `local` Auth (Primary Default):** Self-contained human authentication requiring zero third-party IdP or tunnel:
  - **Bootstrap & invites (no secret URL paths):** First boot prints a short-lived single-use admin bootstrap link; admins invite team members via single-use expiring invite links (`user_invites`, SHA-256 hashed); **zero open signup** exists anywhere. One-time bootstrap/invite/reset tokens are delivered via URL fragment (`#token=...`) or POST form exchange—never in URL path segments (which are logged by `TraceLayer` in `lib.rs:78-83` and proxy access logs).
  - **Passwords, TOTP 2FA & recovery:** Passwords hashed with **Argon2id**; optional **TOTP 2FA** (`users.totp_secret_sealed`, encrypted via `SecretBox`) with **single-use recovery codes** (`user_totp_recovery_codes`), replay protection (`users.totp_last_step`), per-account TOTP brute-force lockout, and a separate pre-2FA challenge token that cannot satisfy `require_user`. Admins (and host CLI `labd user reset-password` / `labd user reset-totp`) can issue single-use password-reset links or clear lost TOTP without direct SQL.
  - **User offboarding & session revocation:** Admins can disable accounts (`users.disabled_at`), immediately blocking login, revoking all `user_sessions`, and invalidating the user's `api_tokens`. Password changes, TOTP changes, and admin role demotions revoke all other `user_sessions` and actively close open `/api/console/ws` tunnels and `/api/events` SSE streams for revoked sessions.
  - **Session cookies (HTTPS vs plain-HTTP LAN):** On HTTPS origins (bundled Caddy / BYO-proxy / Tailscale HTTPS / Cloudflare), sessions use DB-revocable `__Host-lab_session` (`HttpOnly`, `Secure`, `Path=/`, `SameSite=Lax`). Because browsers reject `__Host-` + `Secure` cookies over plain `http://` (other than `localhost`), plain-HTTP LAN installs must either enable Caddy internal TLS / Tailscale HTTPS or explicitly opt into an insecure-LAN cookie name (`lab_session` without `__Host-`/`Secure`, loudly warned at startup).
  - **Trusted proxies, rate limiting & strict boundaries:** Protected by per-IP and per-account login rate limiting. `labd` configures `trusted_proxies` (covering loopback **and** Docker Compose's Caddy bridge CIDR) and extracts client IP via the **rightmost untrusted `X-Forwarded-For` hop** (never leftmost); `CF-Connecting-IP` is honored **only** when Cloudflare mode is enabled, and Caddy strips client-supplied `CF-Connecting-IP` (`header_up -CF-Connecting-IP` in `deploy/labd.Caddyfile`). Preserves strict Bearer-over-cookie precedence (`CompositeAuth` never falls back to a cookie on an invalid Bearer token) and rejects `AuthMethod::LocalSession` on `POST /mcp` (matching `api/mcp.rs:164-177`).
- **Mode 2 — `cloudflare_access` (Optional Adapter):** Existing RS256 JWKS verification + `allowed_emails`, enabled when deploying behind `--profile cloudflared` + Cloudflare Access.
- **Mode 3 — `oidc` (Phase 5, deferred):** Standard OIDC + PKCE (Authentik, Keycloak, Entra ID, Okta, Google) plugs cleanly into the same `IdentityResolver` abstraction.

### 7.3 3-Step Zero-Restart Worker Node Onboarding (`lab-node join`)

Replaces today's 10-step manual TOML + plist + `systemctl restart labd` procedure:

1. **Mint a one-time join token (human admin only; zero `labd` restart):**
   - Web UI (*Nodes → Add Node*) or CLI: `labctl node token create --name kvm-2 --ttl 15m [--provider libvirt|tart]`
   - Generates 256-bit `labjoin_<8hex>_<32B>` (15m default TTL, single-use, SHA-256 stored in `node_join_tokens`, audit-logged) and prints a copyable one-liner.
2. **Install & join on the worker host:**
   - Linux: Download signed `lab-node` release binary + `.minisig`/Ed25519 signature (or run the signed `install-node.sh`, which verifies the release signature before installing to `/usr/local/bin/lab-node`).
   - macOS: `brew install <tap>/lab-node` (or verified signed release binary).
   - Join (token passed via `--token`, `--token-stdin`, or `LAB_JOIN_TOKEN` env—never in URL query strings):
     ```bash
     lab-node join https://testlab.example.com --token labjoin_...
     ```
3. **What `lab-node join` executes automatically:**
   - **Auto-detection:** Detects OS/arch/provider, CPU/RAM/disk, `/opt/homebrew/bin/tart` (macOS) or `qemu:///system` (Linux), and safe defaults (`max_vms = 1` on macOS, scaled `memory_reserve_mib`).
   - **Role-scoped preflight (`lab-node doctor`):** Reuses `labctl doctor` split into `--role controller|kvm-node|tart-node`. Verifies KVM/libvirt/swtpm/OVMF/virbr0/`DOCKER-USER`/save-space on Linux, or Apple Silicon/Tart/APFS/sleep settings on macOS; fails fast with exact `Fix:` commands (`--skip-doctor` escape hatch).
   - **Atomic token exchange (`POST /api/node/join`):** Sends `Authorization: Bearer labjoin_...` + hardware manifest directly to `https://<server>/api/node/join` (zero third-party Access policies or Service Tokens required in the default Caddy deployment). Inside a single Postgres transaction, `labd` binds RFC 3339 UTC `$now` (avoiding `TEXT > TIMESTAMPTZ` errors from `NOW()`), atomically claims the token (`UPDATE node_join_tokens SET used_at = $now WHERE token_prefix = $1 AND used_at IS NULL AND expires_at > $now`), inserts the `nodes` row with a freshly minted persistent `labnode_<8hex>_<32B>` (storing only SHA-256), then updates `node_join_tokens.used_by_node_id = $node_id` (preserving FK order), returning `{ node_id, node_token, ws_url, protocol_version }`.
     > **Optional — if using `--profile cloudflared` with Cloudflare Access:** Add a Cloudflare Access **Bypass** policy on `/api/node/*` (safe because every `/api/node/*` route enforces 256-bit constant-time bearer tokens, rejects `Origin`, never resolves human users, and rate-limits by IP), or pass `--cf-client-id` + `--cf-client-secret-file` if your org mandates edge Service Tokens.
   - **Self-managed OS service (`lab-node service install`):**
     - *Linux:* Creates `lab-node` user in `libvirt` group, writes `0600` token + `/etc/lab-node/config.toml`, installs hardened `/etc/systemd/system/lab-node.service` (with `CAP_NET_ADMIN` + `ReadWritePaths=`) and `testlab-docker-user.service` if Docker is present, runs `systemctl enable --now lab-node`.
     - *macOS:* Writes `0600` token + `~/.config/lab-node/config.toml`, generates `~/Library/LaunchAgents/com.controlup.testlab.node.plist` with resolved `$HOME` and Homebrew `PATH`, loads via `launchctl bootstrap` + `kickstart`.
   - **Live confirmation:** Waits up to 15s for the WebSocket `Hello`/`Welcome` handshake and prints online status + detected capacity.

### 7.4 Day-2 Lifecycle & `labctl login`

- **Day-2 server controls (Web UI + `labctl node`):** `list`, `inspect`, `drain`/`undrain`, `update` (`memory_reserve_mib`, `max_vms`, `labels`, `name`), `revoke` (immediately drops active WS + invalidates `token_hash`, zero restart), `remove` (refuses while VMs exist unless `--force`).
- **Day-2 node controls (`lab-node`):** `status`, `doctor`, `logs`, `leave` (deregisters + removes service, never touches VMs), `service install|uninstall|restart`, `upgrade` (fetches the server-matched version from the **pinned official release origin**, verifies a **cryptographic Ed25519/minisign signature against a public key embedded in `lab-node`** plus SHA-256, enforces **anti-downgrade** `target_version >= current_version` unless `--allow-downgrade`, then atomically swaps and restarts; running QEMU/Tart VMs survive daemon restart and re-sync on reconnect).
- **Version skew visibility:** `GET /api/nodes` surfaces `version_status: up_to_date | update_available | incompatible` comparing `Hello.node_version` / `protocol_version` against `labd`.
- **Clean DB-only node registry (no `[tart]` TOML shim):** Remove `[tart]` and `LABD_TART_*` config keys completely from `labd.toml`—all KVM and Tart nodes live exclusively in the PostgreSQL `nodes` table via `lab-node join`.
- **CLI DX:** Add `labctl login <url>` to interactively configure `~/.config/labctl/config.toml` (`0600`) and verify `/api/me`.

---

## 8. Security Boundaries & API / MCP Contract

### 8.1 Strict 3-Way Credential Isolation

| Credential | Prefix / Mechanism | Allowed Surface | Hard Invariants |
|---|---|---|---|
| **Human Session** | Built-in invite-only `__Host-lab_session` cookie (Argon2id + optional TOTP 2FA) or optional CF Access RS256 JWT | Full SPA, consoles, token/user/invite/node admin, images, archives | Zero open signup; per-IP & per-account login/TOTP throttling; `Origin` & `Sec-Fetch-Site` enforced on mutations & `/api/console/ws` (even when `public_origin` is unset); rejected on `POST /mcp`; CF Service Tokens cannot impersonate humans. |
| **User API Token** | `Authorization: Bearer lab_<8hex>_<secret>` | Scoped REST + `POST /mcp` (`lab:read`, `lab:vm`, `lab:agent`, `lab:guest`) | `check_api_token_route` hard-blocks all node admin/join/drain/revoke/cache-warm routes (`403`). Allows `GET /api/nodes` and `GET /api/nodes/{id}` under `lab:read`. Enforces `machine_prefix` + imported-VM blocks. |
| **Node Credentials** | `labjoin_...` (one-time) & `labnode_...` (persistent) | Mounted **outside** `require_user`: `/api/node/join`, `/api/node/ws`, `/api/node/artifacts/*` | Rejects any `Origin` header (`403`); never resolves a human `User`; tight IP rate limiting (`5 fails / 5 min` on `/api/node/join`); per-node DB identity prevents cross-node spoofing or artifact tampering. |

### 8.2 Direct-Exposure Perimeter & Worker Node Security Rules

- **Direct-exposure perimeter (`labd` behind bundled Caddy):** With Testlab exposed directly on ports 80/443 (no mandatory Cloudflare edge WAF), `labd` enforces strict perimeter defenses in-process: `Host` allowlist (`allowed_hosts`), exact `Origin` validation on `/api/*`, `/mcp`, and mandatory on `/api/console/ws` (**still enforced when `public_origin` is unset** by deriving the expected origin from the validated `Host` header + request scheme), rejecting missing `Origin` or `Sec-Fetch-Site: cross-site|same-site` on cookie-backed mutations, SHA-256 hashed SPA CSP, per-IP and per-account login/TOTP rate limits, and `trusted_proxies` rightmost-untrusted `X-Forwarded-For` extraction (`CF-Connecting-IP` is stripped by `deploy/labd.Caddyfile` and ignored outside Cloudflare mode).
- **Zero inbound ports on worker nodes:** All compute nodes connect outbound-only over WSS + HTTPS.
- **Supply-chain hardening on `lab-node upgrade`:** Because `lab-node` holds root-equivalent `libvirt` group membership + `CAP_NET_ADMIN` on Linux (and runs in the user's interactive session on macOS), SHA-256 checksums alone are insufficient—a compromised `labd` controller or release mirror must never be able to push trojanized worker binaries. `lab-node upgrade` pins the official release origin, verifies an **Ed25519/minisign signature** using an embedded release signing public key, and enforces version monotonicity (`target >= current` unless `--allow-downgrade`).
- **Secret scrubbing on `lab-node`:** Worker nodes transiently receive decrypted guest passwords (`SeedSpec`) and ControlUp registration codes (`Provider::exec`). `lab-node` **must never log** `exec` command arguments, env vars, stdin/stdout payloads, or `SeedSpec` file contents—only operation name, machine ref, duration, and exit code. `seed.iso` is written `0640` and deleted with the VM directory.
- **`ssrf.rs` remains strict & untouched:** Never relax `SafeDnsResolver` (`crates/labd/src/ssrf.rs`) for RFC1918/loopback/Tailscale CGNAT/hostnames. `lab-node`'s artifact HTTP client pins strictly to its configured `server_url` (requiring `https://` + optional `--ca-cert`; plaintext `http://` allowed only for loopback `127.0.0.1`/`::1` or explicit `--insecure-http`).
- **Scoped artifact access:** `GET /api/node/artifacts/{sha256}` serves only `ready` catalog/golden images or an active restore assigned to *that* authenticated `node_id`. Upload sessions enforce `(upload_id, node_id, job_id, max_bytes)` and full SHA-256 verification before promotion.
- **Isolated semaphores:** `/api/node/ws` and `/api/node/artifacts/*` use dedicated semaphores outside `hardening.rs`'s 256-permit `http_concurrency` cap while preserving `Host` allowlist, `Origin` rejection, and defensive headers.

### 8.3 Clean REST API & MCP Contract (`lab-core`, `lab-mcp`)

No backwards-compatibility shims are required across Protocol v2, REST/MCP schemas, or `labd.toml`—prefer the cleanest multi-node target contract directly:
- **REST endpoints & schemas:**
  - `GET /api/nodes`, `GET /api/nodes/{id}` (`CurrentUser`, allowed for `lab:read` tokens)
  - `PATCH /api/nodes/{id}`, `DELETE /api/nodes/{id}`, `POST /api/nodes/{id}/revoke`, `POST /api/nodes/{id}/cache/warm` (human admin only)
  - `POST /api/nodes/join-tokens`, `GET /api/nodes/join-tokens`, `DELETE /api/nodes/join-tokens/{id}` (human admin only)
  - `POST /api/node/join`, `GET /api/node/ws`, `GET /api/node/artifacts/{sha256}`, `POST|PATCH|HEAD|POST(complete) /api/node/artifacts/uploads/*` (node-auth only)
  - `POST|PATCH|HEAD|POST(complete) /api/images/uploads/*` (human admin / `labctl` chunked ISO upload for containerized/remote controllers)
  - `Machine`: carries `node_id: String` (and `node_name`).
  - `CreateMachineRequest`: adds optional `node_id: Option<String>`.
  - `ClusterCapacity` (replacing legacy single-host `HostCapacity` fields): returns `nodes: Vec<NodeInfo>` as the authoritative per-node capacity, `draining`, `capabilities`, and `cached_images`, plus controller storage locations (`storage`).
- **MCP (`crates/lab-mcp`, strict `deny_unknown_fields`):**
  - New tool `list_nodes` (`lab:read`).
  - Optional `node_id` parameter on `list_machines` (filter), `create_machine`, and `create_machines` (placement pin).
  - `cluster_capacity` (or updated `host_capacity`) returns per-node capacity + controller storage cleanly without legacy single-host shim fields; `get_network_options` returns per-node capability availability.
  - Long-running cold pulls stream `RpcLog`/`RpcProgress` into MCP SSE `notifications/progress` frames automatically.

---

## 9. Phased Implementation Roadmap & CI Strategy

Each phase lands cleanly with green tests and zero big-bang breakage:

### Phase 0 — Core Decoupling & Pure-Utility Extraction
- Move `encode_rgb8_png`, `stats::cpu_pct`, `agent::AGENT_HINT`, and `xml::esc` from `lab-libvirt` into `lab-core`.
- Delete `KeySender` (`crates/labd/src/images/golden.rs:130-139`) and switch golden builds to `Provider::send_key`.
- Make `images.sha256` mandatory (fix `crates/labd/src/images/custom.rs:511`).
- Extract `crates/lab-node` from `crates/lab-tart` with Protocol v2 (`Hello`/`Welcome`, `NodeCapabilities`, `RpcProgress`/`RpcLog`/`RpcCancel`, priority control lane + per-stream credits, decoupled `sample_capacity()`, node-side `LIVENESS_TIMEOUT` watchdog, `PullFile { max_bytes }`, SSRF-safe `StreamTarget::Console`, `TcpBridge`, generic `RemoteProvider` + `NodeClient`).

### Phase 1 — PostgreSQL Migration & `NodeRegistry`
- Migrate `crates/labd/src/db/` + remaining 13 query/test files (~159 queries across 23 files) and consolidated `migrations/0001_initial.sql` to PostgreSQL (`PgPool`), including `nodes`, `node_join_tokens`, `upload_sessions`, `user_sessions`, `user_invites`, `user_totp_recovery_codes`, `users.{password_hash, totp_secret_sealed, totp_last_step, disabled_at}`, `machines.node_id`, `jobs.progress DOUBLE PRECISION`, `RecordingRow.capped` → `bool`, standalone `CREATE UNIQUE INDEX ... (LOWER(...))`, startup `pg_try_advisory_lock` + keepalive self-fence loop, `upsert_user` advisory xact lock, pagination `REPEATABLE READ READ ONLY`, and PG SQLSTATEs in `is_db_busy`.
- Implement `just test-db` ephemeral Postgres test harness (greenfield Postgres cutover; no SQLite import shim).
- Replace `Registry` + `tart_hub` + `provider_for` (~25 call sites) with `NodeRegistry` + `node_for`.
- Update `reconciler.rs`, `lifecycle/sweep.rs`, and mutating job error paths (`Create`, `Delete`, `Clone`, `MakeImage`, `Archive`, `Restore`, `BuildGolden`) to key by `(NodeId, backend_ref)` and enforce §3.2's disconnect recovery invariants.

### Phase 2 — Unified `lab-node` (KVM + Tart), Scheduling, Consoles & Netcond
- Build the unified `lab-node` binary wrapping `LibvirtProvider` (Linux, gated on `Welcome.labd_instance_id`) and local `TartProvider` (macOS).
- Drop `lab-libvirt` dependency from `labd`; ship pure-controller `labd`.
- Implement atomic `scheduler.rs` (filtering, node-pinned `isolated` groups, cached-image affinity, batch spreading, same-node clone pinning) and draining/offline semantics.
- Refactor `api/console/{mod,tunnel}.rs` to bind `TcpBridge` lazily in `connect_guacd()` for VNC/RDP/SSH; move `guacd` off `network_mode: host`.
- Move `CAP_NET_ADMIN` probe to worker nodes and scope `netcond::peers()` to `m.node_id`.

### Phase 3 — Content-Addressed Artifacts, `SeedSpec`, Chunked Uploads & Cross-Node Archives
- Replace raw paths in `CreateSpec` with `ImageRef` + `SeedSpec` (node-local ISO generation, `0640` perms).
- Implement `/api/node/artifacts/{sha256}` (`Range` GET + optional `local_artifact_dir` reflink/same-UID-hardlink/copy fast-path with symlinks forbidden), resumable ≤ 64 MiB chunked `/api/node/artifacts/uploads/*` and admin `/api/images/uploads/*` on dedicated semaphores with upfront in-flight byte reservations, per-target `.staging/` directories, and startup + TTL `.part` GC.
- Wire single-flight node cache + safe eviction, `POST /api/nodes/{id}/cache/warm`, distributed `MakeImage` + catalog builds, and cross-node archive/restore (with `remove_exported` archive preservation, `Restoring` state, OVMF path rewrite & best-effort `swtpm` bundle).

### Phase 4 — Onboarding DX, Built-in Invite Auth, Bundled Caddy & MCP/UI Polish *(Orthogonal Auth/Ingress Track)*
- Implement `POST /api/node/join` (RFC 3339 `$now` + FK-safe transaction order), `lab-node join` + role-scoped `doctor` + `service install` (systemd / LaunchAgent) + signature-verified `upgrade` (pinned Ed25519/minisign key + anti-downgrade), remove `[tart]` TOML config keys, and add `labctl login` / `labctl node`.
- Ship built-in invite-only `local` auth (fragment/form bootstrap & invite tokens, Argon2id, optional TOTP 2FA with recovery codes/replay protection/lockout, password/TOTP reset, user disable/offboarding, active console/SSE teardown on session revocation, `AuthMethod::LocalSession` rejection on `/mcp`, `trusted_proxies` rightmost-untrusted XFF + `CF-Connecting-IP` stripping, `Origin` check fallback when `public_origin` is unset) as the primary default, keeping `cloudflare_access` as an optional adapter.
- Ship `deploy/compose.yaml` (`labd` + `postgres:17-alpine` + `guacd` via `network_mode: service:labd` + bundled `caddy` auto-TLS, with `--profile cloudflared` optional), `labd init` wizard, and CI-published signed release binaries + OCI image.
- Add SvelteKit Nodes & Invites management UI (join one-liner modal, drain/revoke, node selector on Create, offline indicators) and clean multi-node MCP tools (`list_nodes`, optional `node_id`, per-node capacity/network schemas).

### Phase 5 — Optional S3/R2 Object Storage Offload & OIDC
- Add optional S3/R2 artifact backend (`302` presigned GET on `/api/node/artifacts/{sha256}` and presigned multipart URLs for chunked uploads), removing the 100–500+ GiB central controller disk and WAN data-plane bottleneck for remote-VPS controller deployments.
- Add generic OIDC + PKCE human auth adapter behind `IdentityResolver`.

### CI Anti-Bit-Rot Strategy
- **Multi-node loopback-WS integration suite:** Spawn real `labd` (against ephemeral Postgres) + **2+ fake/real `lab-node` processes over loopback WebSocket** in CI covering: concurrent placement serialization, batch spread across 2 nodes, node-pinned isolated groups, lazy `TcpBridge` VNC/RDP/SSH console relay, cold image pull with single-flight dedupe, ≤ 64 MiB chunked upload resume after mid-transfer disconnect, `RpcCancel`, node offline/reconnect reconciliation, and ADR-0003 `Foreign` domain refusal.
- **No-libvirt-in-controller check:** CI asserts `cargo tree -p labd` contains zero `lab-libvirt` or `virt` crates (and default release `labd` retains the existing no-fake-backdoor check).
