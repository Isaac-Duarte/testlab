# Distributed Control Plane & Worker Node Architecture

> **Status:** Proposed Technical Design · **Binding ADRs:** [ADR-0007: Distributed Nodes & PostgreSQL](./adr/0007-distributed-nodes-and-postgres.md), [ADR-0008: Generic Software Packs & Runbooks](./adr/0008-generic-software-packs.md)

This document specifies how Testlab evolves from a single KVM/libvirt host (with one statically configured macOS Tart node and built-in ControlUp agent code) into a **vendor-neutral, central controller + multi-node compute architecture** supporting multiple Linux KVM/libvirt nodes, Apple Silicon macOS Tart nodes, and portable **Software Packs, Runbook Scripts, structured health checks, and hybrid diagnostic log collection** (§9)—while making single-host and multi-host setup substantially simpler than today.

---

## 1. Executive Summary & Key Decisions

Testlab currently couples `labd` tightly to one local `libvirtd` daemon (`crates/labd/src/providers.rs`), one SQLite database sharing disk I/O with QEMU builds (`crates/labd/src/db/mod.rs`), one static `[tart]` node in `labd.toml` (`crates/labd/src/config.rs`), and Cloudflare-only human authentication (`crates/labd/src/auth.rs`). Expanding cleanly to multi-node fleets without breaking single-host simplicity requires three foundational decisions (formalized in [ADR-0007](./adr/0007-distributed-nodes-and-postgres.md)):

### 1.1 Pure Controller `labd` + Co-located `lab-node` (No In-Process Hybrid)

A central design question is whether a single-host install should keep an in-process `LocalNode` (calling `LibvirtProvider` directly inside `labd`) or run `labd` + `lab-node` side by side on the same host over loopback WebSocket (`ws://127.0.0.1:7610/api/node/ws`).

| Dimension | Co-located `labd` + `lab-node` (**Chosen**) | In-Process Hybrid `LocalNode` (Rejected) |
|---|---|---|
| **Codepath parity / bit-rot** | **One execution path.** Solo devs & CI exercise `RemoteProvider`, `TcpBridge`, `SeedSpec`, and artifact cache on every action. | Dual codepaths (`LocalNode` vs `RemoteProvider`). Remote KVM regressions go unnoticed on single-host setups. |
| **Controller blast radius & deps** | `labd` drops `virt` C bindings, `libvirt` group (root-equivalent), `CAP_NET_ADMIN`, `qemu-img`, and `xorriso`. With first-class Cloudflare R2 object storage (Phase 3; §6.1), `labd` runs in a minimal container or small VPS (**~1–5 GiB** local disk for Postgres/logs/recordings, zero WAN artifact hairpinning). Optional `LocalFS` fallback requires ~100–500+ GiB central storage for air-gapped/single-host installs. | `labd` still links `libvirt.so`, needs `libvirt` group + `CAP_NET_ADMIN` + `ReadWritePaths` systemd plumbing. |
| **`guacd` networking** | Runs with `network_mode: service:labd` (`127.0.0.1:4822` sharing container loopback with `TcpBridge` on `127.0.0.1:<ephemeral>`) — **zero `network_mode: host`** and zero `DOCKER-USER` firewall workarounds. | Requires `network_mode: host` on `guacd` to reach host-loopback QEMU VNC and `virbr0` guest IPs directly. |
| **Single-host setup UX** | Mitigated via `labd init --all-in-one` (or Compose + host `install-node.sh`) which auto-mints a loopback join token and enrolls `lab-node` in one step. | Slightly fewer OS services (1 vs 2), but keeps heavy host build/privilege plumbing in `labd`. |
| **Same-host golden disk duplication** | Under the optional `LocalFS` fallback, mitigated via read-only `local_artifact_dir` on `lab-node`: verifies SHA-256 and reflinks (`rustix::fs::ioctl_ficlone`, btrfs/XFS) or hardlinks (same UID + same mount under `fs.protected_hardlinks=1`; falls back to `copy_sparse` on ext4 across UIDs/mounts; symlinks forbidden). | Native direct file access, but couples `CreateSpec` to raw host paths. |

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
  - *Bulk artifacts (golden `.qcow2`, ISOs, `MakeImage`, archives):* First-class **Cloudflare R2** (S3-compatible) object storage in Phase 3 behind a unified `ArtifactStore` trait on `labd`. `labd` acts as metadata/presigning control plane (`GET /api/node/artifacts/{sha256}` → `302` short-lived presigned `GET` with HTTP `Range` resume; multipart uploads → 15-min presigned `UploadPart` URLs in fixed `64 MiB` parts) so multi-GiB transfers flow **directly** between `lab-node`/browsers/`labctl` and R2 with zero controller disk/bandwidth bottleneck or WAN hairpinning. An optional `LocalFS` fallback retains authenticated `/api/node/artifacts/*` (`Range` GET) and 4-endpoint ≤ 64 MiB resumable chunked uploads (`/api/node/artifacts/uploads/*`, `/api/images/uploads/*`) for air-gapped or single-host LAN installs (also staying safely under optional Cloudflare Free's 100 MiB body limit) without head-of-line blocking interactive VNC/RPC traffic on the WebSocket.

---

## 2. System Topology & Crate Architecture

![Testlab Distributed Topology](./diagrams/distributed-topology.svg)

In the primary deployment, bundled **Caddy** terminates TLS on ports 80/443 and reverse-proxies to `labd` on `127.0.0.1:7610` (with optional BYO-proxy, Tailscale/LAN, or `--profile cloudflared` profiles). All worker nodes connect strictly outbound over WSS + HTTPS.

### 2.1 Workspace Crate Map

The existing `crates/lab-tart` transport (`protocol.rs`, `hub/{mod,session}.rs`, `bridge.rs`, `provider.rs`, `node/client/`) already implements ~80% of a generic worker transport. We extract it into a shared `lab-node` crate and ship **one user-facing worker binary (`lab-node`)** per platform:

```text
                        lab-core (domain models, Provider trait, API/OpenAPI/TS schemas,
                                  doctor report types, feature-gated PNG, CPU-pct/XML/AGENT_HINT)
                     ╱      │        │         │          ╲
                    ╱       │        │         │           ╲
             lab-guac   lab-mcp   lab-node  lab-libvirt   lab-tart
               │         │       ╱    │    ╲    │            │
               │         │      ╱     │     ╲   │            │
               └────┬────┴─────┘      │      └──┴───┐    ┌───┘
                    ▼                 │             ▼    ▼
              labd (pure controller)  │      lab-node-bin (binary `lab-node`:
              labctl (CLI + ctrl doc) │       linux-* -> KVM/libvirt,
                                      │       darwin-arm64 -> Tart)
```

| Crate | Role | Key Dependencies |
|---|---|---|
| `lab-core` | Leaf contract crate: `Machine`, `NodeInfo`, `NodeCapabilities`, `Provider` trait, `ImageRef`, `SeedSpec`, `ApiError`, OpenAPI/TS exports, shared `doctor` report/parse types (`lab-core::doctor`), plus extracted pure helpers (`stats::cpu_pct`, `AGENT_HINT`, `xml::esc`, and `encode_rgb8_png` gated behind `features = ["png"]` so `labctl`/`lab-mcp`/`lab-guac` skip `flate2`/`crc32fast`) | `serde`, `uuid`, `time`, `utoipa`, `ts-rs`, `thiserror`; optional `flate2`, `crc32fast` (`png` feature) |
| `lab-node` *(new lib)* | Shared Protocol v2 wire types (`NodeMessage`, `NodeRpcOp`, `StreamTarget`), server-side `NodeSession`, `RemoteProvider` (`impl Provider`), `TcpBridge` (lazy loopback tunnel), shared `SafeDnsResolver`, and generic worker `NodeClient` wrapping any `Arc<dyn Provider>` + `NodeMetricsProbe` + `ConsoleDialer`. **Kept strictly separate from `lab-node-bin`** so Cargo workspace feature unification can never leak `lab-libvirt`/`virt` into `labd`. **Zero S3/R2 crates.** | `lab-core`, `tokio`, `tokio-tungstenite`, `futures-util`, `bytes`, `backon`, `reqwest`, `rustls-pki-types`, `tar >= 0.4.45` |
| `lab-libvirt` | Local KVM/libvirt `Provider` implementation, XML generation, qcow2 overlays/clones, UEFI NVRAM, snapshots, `managedSave`, QGA, `nwfilter`/`tc`, ADR-0003 ownership guards (`guard.rs`), plus Linux node metrics probe. **No longer a dependency of `labd`.** | `lab-core` (`png`), `virt`, `tokio`, `roxmltree`, `rustix` |
| `lab-tart` | Local Apple Silicon Tart `Provider` implementation (replacing custom `TartRunner`) + macOS metrics probe (`vm_stat`, APFS free space via `rustix::fs::statvfs`, replacing `df -k`). Transport/hub/bridge code moves into `lab-node`; legacy `[[bin]] name = "lab-tart-node"` is dropped once `lab-node-bin` lands. | `lab-core`, `tokio`, `rustix` |
| `lab-node-bin` *(binary `lab-node`)* | Thin platform-conditional binary crate (`[target.'cfg(target_os = "linux")'.dependencies] lab-libvirt` / `macos -> lab-tart`). Subcommands: `join`, `run`, `doctor` (KVM/Tart node checks sharing `lab-core::doctor`; **never depends on `labctl`**), `status`, `service`, `leave`, `upgrade`. **Zero S3/R2 crates.** | `lab-node`, `lab-libvirt` *(linux)* / `lab-tart` *(macos)*, `clap`, `semver`, `minisign-verify`, `rustix` |
| `labd` | Pure central controller: Axum REST/SSE/WS/MCP, Postgres (`sqlx 0.9`), `NodeRegistry`, scheduler, `JobManager`, unified `ArtifactStore` (Cloudflare R2 primary via `object_store >= 0.14.2` + `LocalFS` fallback via `tower-http/fs`), `guacd` tunnel orchestration, embedded SPA & docs. **Zero `virt` C-library or local hypervisor deps.** | `lab-core` (`png`), `lab-node`, `lab-guac`, `lab-mcp`, `axum`, `tower-http` (`fs`), `sqlx 0.9` (`postgres`, `tls-rustls-aws-lc-rs`), `object_store >= 0.14.2` (`aws`), `aws-lc-rs`, `argon2`, `cookie`, `ipnet`, `semver`, `data-encoding`, `bytes`, `backon`, `tokio-util` |
| `labctl` | HTTP CLI client (`login`, `nodes`, `machines`, chunked/R2 ISO uploads), stdio MCP wrapper, and controller `doctor` checks (sharing pure report/parse types in `lab-core::doctor`). **Zero S3/R2 crates.** | `lab-core`, `lab-mcp`, `clap`, `reqwest`, `rpassword` *(or `dialoguer` + `indicatif`)* |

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
| `crates/labd/src/{screenshot.rs:86, lifecycle/state.rs:146, guest.rs:456}` | Imports `encode_rgb8_png`, `stats::cpu_pct`, `agent::AGENT_HINT` from `lab_libvirt` | Move pure helpers into `lab-core` (with `encode_rgb8_png` gated behind `features = ["png"]`) so `labd` drops `lab-libvirt` without bloating `labctl`/`lab-mcp`/`lab-guac` |
| `crates/labd/src/ssrf.rs` | `SafeDnsResolver` lives inside `labd` only | Move `SafeDnsResolver` into `lab-node` (or shared module) so both `labd` user URLs and `lab-node`'s `object_client` enforce identical SSRF protection |
| `crates/lab-tart/src/node/metrics.rs` | Shells out to `df -k` for macOS APFS free space | Replace `df -k` with workspace `rustix::fs::statvfs` |
| `crates/labd/src/reconciler.rs:103,116,148` & `lifecycle/sweep.rs:24,55,70` | Keys machines/stats/ownership by `(ProviderKind, backend_ref)` | Key by `(NodeId, backend_ref)`; skip offline nodes without marking machines `Unknown` |
| `crates/labd/src/services/machines/admission.rs:110,278-414,587` | Hardcodes `admit_local_host` vs `admit_tart` and local `st.storage.require_space_as(Data)` | Unified per-node scheduler + admission checking target node RAM, disk, and optional `max_vms` |
| `crates/labd/src/netcond.rs:78,95,139,168` | Probes `labd`'s `/proc/self/status` `CAP_NET_ADMIN`; `peers()` filters by `ProviderKind` | Check target node's `NodeCapabilities.net_slow_tc`; scope `isolated` peers to `m.node_id` |
| `crates/labd/src/api/nodes.rs:73,128` | Single-node `st.tart_hub` + single `st.tart_token_sha256` from TOML | DB-backed multi-node auth on `/api/node/ws` + `POST /api/node/join` + full `/api/nodes` CRUD |
| `crates/lab-tart/src/hub/mod.rs:53,178,208` | Hardcodes `ProviderKind::Tart`, `clamp(1, 2)` `max_vms`, Mac error messages | Generalized in `lab-node` (`max_vms: Option<u32>`, provider-agnostic messages) |
| `crates/labd/src/api/console/mod.rs:141` & `lab-tart/src/provider.rs:279` | Eagerly binds `VncBridge` inside `consoles()` before `pick_endpoint()` | Return logical endpoints in `consoles()`; bind `TcpBridge` lazily in `connect_guacd()` for picked endpoint only |
| `crates/labd/src/storage/migrate.rs` | Coupled to SQLite `wal_checkpoint` + `lab_libvirt::storage::Host` | Split into controller artifact-store migration vs `lab-node` local VM storage tooling |

### 2.3 Verified Crate Selection & Reuse Strategy

All crate selections below are verified against the workspace baseline (Rust edition 2024, MSRV 1.94, `axum 0.8`, `reqwest 0.13`, `rustls 0.23` + `aws-lc-rs`, `sqlx 0.9`, `rustix 1`, `deny.toml` banning yanked/unmaintained crates).

#### Zero-New-Dep Promotions (Already in `Cargo.lock` / Workspace)

| Crate | Where Used | Concrete Role |
|---|---|---|
| `bytes` | `lab-node`, `labd` | Switch `WsFrame::Binary(Bytes)` / `StreamEvent::Data(Bytes)` and slice `Bytes::slice(4..)` in stream decoding to eliminate 2–3× copies on 64 KiB VNC/RDP/SSH & `PushFile`/`PullFile` chunks. |
| `tower-http` (`features = ["fs"]`) | `labd` | `ServeFile::try_call` for authenticated `LocalFS` HTTP `Range` downloads (`GET /api/node/artifacts/{sha256}`); also activates `tokio-util/io` (`ReaderStream` / `StreamReader`) for bounded-memory 5–25 GiB streaming. |
| `rustix` (`features = ["fs"]`) | `lab-node-bin`, `lab-libvirt`, `lab-tart` | Safe `rustix::fs::ioctl_ficlone` for Linux `local_artifact_dir` reflinks (paired with `copy_sparse`, avoiding `reflink-copy`), plus `rustix::fs::statvfs` replacing `df -k` in `lab-tart` macOS metrics. |
| `ipnet` | `labd` | `trusted_proxies` IPv4/IPv6 CIDR matching paired with a ~35-LOC rightmost-untrusted `X-Forwarded-For` parser. |
| `semver` | `labd`, `lab-node-bin` | `GET /api/nodes` `version_status` skew checks and `lab-node upgrade` monotonicity (`target >= current`). |
| `data-encoding` | `labd` | RFC 4648 `BASE32_NOPAD` encoding/decoding for TOTP secrets. |
| `rustls-pki-types` | `lab-node` | `CertificateDer::pem_file_iter` for `--ca-cert` custom TLS roots on `tokio-tungstenite` (avoiding deprecated `rustls-pemfile`; HTTPS uses `reqwest::Certificate::from_pem`). |
| `sqlx 0.9` (`postgres`, `tls-rustls-aws-lc-rs`) | `labd` | PostgreSQL pool (`PgPool`), `PgAdvisoryLock` startup leader lock, and `#[sqlx::test]` per-test isolated DBs against `just test-db` (zero OpenSSL/`ring` pull-in). |
| `tokio-util` (`rt`, `io`) | `labd`, `lab-node`, `labctl` | `tokio_util::task::TaskTracker` for structured graceful drain of reconciler, PG lock keepalive, and node sessions; `ReaderStream`/`StreamReader` for streaming transfers. |

#### Adopted Lean Crates (New Direct Dependencies)

| Crate & Config | Phase / Owner | Concrete Role |
|---|---|---|
| `backon` (`default-features = false, features = ["tokio-sleep", "fastrand"]`) | Ph 0 / `lab-node`, `labd`, `labctl` | Jittered exponential backoff for WS reconnects and Phase 3 artifact download/upload retries. |
| `object_store >= 0.14.2` (`default-features = false, features = ["aws"]`) | Ph 3 / `labd` **only** | First-class Cloudflare R2 / S3 `MultipartStore` + `Signer::signed_url` / `signed_url_opts` (`reqwest 0.13` + `rustls` + `aws-lc-rs`; zero S3 crates on `lab-node`/`labctl`). |
| `tar >= 0.4.45` (`spawn_blocking`) | Ph 3 / `lab-node` | Pinned past `RUSTSEC-2026-0067` (avoiding unmaintained `tokio-tar`); packs uncompressed `.tar` over `qemu-img convert -c` `disk*.qcow2` + NVRAM + `swtpm/` + XML into a single content-verifiable archive object. |
| `argon2 0.6` | Ph 4 / `labd` | Argon2id password hashing for built-in invite-only `local` auth (aligns with workspace `digest 0.11` / `rand_core 0.10`). |
| `cookie 0.18` *(no `signed`/`private`)* | Ph 4 / `labd` | RFC 6265 parsing/formatting for `__Host-lab_session` (`HttpOnly`, `Secure`, `SameSite=Lax`; reuses workspace `time`). |
| `minisign-verify 0.3` | Ph 4 / `lab-node-bin` | Zero-dep pure-Rust `.minisig` verification + signed trusted comments (binding version/triple/filename) for `lab-node upgrade`. |
| `rpassword` **or** `dialoguer` + `indicatif` *(pick one, gated on `IsTerminal`)* | Ph 4 / `labd`, `labctl`, `lab-node-bin` | Non-echoing secret prompts (`labctl login`, `lab-node join`, `labd init`) and optional interactive wizards / ISO upload progress bars; treat `rpassword` and `dialoguer` as mutually exclusive. |
| `openidconnect` (`default-features = false` + custom `reqwest 0.13` adapter) | Ph 5 / `labd` | Standards-compliant OIDC + PKCE + multi-alg JWKS behind `IdentityResolver` without pulling duplicate `reqwest 0.12`. |

#### Targeted Spikes & Optional Choices

- **Phase 3 `SeedSpec` ISO writer (`hadris-iso` spike):** Time-boxed Phase 3 spike testing pure-Rust `hadris-iso` (Joliet + RRIP `IsoImageWriter`) against real **Windows 11/Server PE boot** and **Ubuntu cloud-init boot** before dropping the `xorriso` OS dependency from Linux KVM `lab-node`. Keep the existing 30-line `xorriso` wrapper on KVM `lab-node` if any guest quirk surfaces.
- **Phase 4 TOTP enrollment QR:** Prefer rendering the QR SVG **client-side in SvelteKit** from the `otpauth://` URI (zero Rust deps); if server-rendered SVG is ever needed, use `qrcode` (`default-features = false, features = ["std"]`) so `image` is not pulled in.
- **Phase 4 binary self-replacement:** Either ~25-LOC Unix same-directory `NamedTempFile` + `chmod 0755` + `fsync` + `rename`, or `self-replace` (tiny helper covering `ETXTBSY`/symlinks).

#### Deliberately Keep Custom (Do-Not-Regress Rationale)

| Component | Skipped Crates | Why Custom Wins |
|---|---|---|
| Wire Protocol v2 + dual priority lanes + `NodeRpcOp` | `tonic`, `tarpc`, `jsonrpsee`, `yamux`, `quinn`, `wtransport`, `iroh` | Server-initiated reverse RPCs over outbound WSS behind Caddy/Cloudflare/corporate NAT require strict priority control lanes (`tokio::select! { biased; }`), streaming `RpcProgress`/`RpcLog`/`RpcCancel`, and lossless `RpcError <-> LabError`; UDP/QUIC breaks Caddy & Cloudflare Tunnel. |
| Lazy SSRF-safe `TcpBridge` | Generic TCP-over-WS tunnels | Enforces zero-SSRF invariant (§3.3): `labd` never sends `(host, port)`; worker verifies `DomainClass::Ours` and resolves local graphics/guest ports directly. |
| Relational Postgres `user_sessions` | `tower-sessions-sqlx-store`, `axum-login` | `tower-sessions-sqlx-store` pins `sqlx ^0.8` (incompatible with workspace `sqlx 0.9`) and stores opaque blobs without `user_id` FK or instant per-user revocation/console teardown. |
| RFC 6238 TOTP (~35 LOC) | `totp-rs`, `totp-lite` | Workspace `aws-lc-rs::hmac` + `subtle` + `data-encoding` + `percent-encoding` cover TOTP + replay protection (`totp_last_step`) with zero extra crypto deps. |
| `ratelimit.rs` + rightmost-untrusted XFF | `governor`, `tower_governor`, `axum-client-ip` | `axum-client-ip 1.x` removed CIDR `trusted_proxies` walking; existing 163-LOC `ratelimit.rs` already integrates IP + body-parsed account buckets + `ApiError`/`Retry-After`. |
| Single-flight `Weak<Mutex>` cache & LocalFS chunked upload | `moka`, `async_singleflight`, `tus-axum`, `object_store::local` | Shared per-`sha256` lock must coordinate pulls with `qemu-img info` eviction safety; `LocalFS` needs `/proc/self/mountinfo` guards, upfront byte reservations, and per-mount `.staging/`. |
| Hardened systemd / LaunchAgent templates | `service-manager` | Does not model `CAP_NET_ADMIN`, `ReadWritePaths`, `ProtectSystem=strict`, `SupplementaryGroups=libvirt`, or Homebrew `PATH` LaunchAgents. |
| Linux `tc` CLI (`netcond.rs`) | `rtnetlink` | High semver churn + manual kernel `tc_ratespec`/`psched` math for a cold-path 175-LOC `iproute2` wrapper. |
| `encode_rgb8_png` & `xml::esc` | `png`, `quick-xml` | 55-LOC PNG encoder on existing `flate2`/`crc32fast`; 16-LOC `xml::esc` strips illegal XML 1.0 control chars (`< 0x20`) that `quick-xml` does not strip. |
| `just test-db` + `#[sqlx::test]` | `testcontainers` | Avoids `bollard`/Docker-daemon coupling and per-container startup overhead while keeping local `initdb` and CI fast. |

---

## 3. Unified Node Wire Protocol v2 (`lab-node`)

Protocol v2 evolves `crates/lab-tart/src/protocol.rs` (v1) into a provider-agnostic protocol shared by KVM and Tart workers. JSON control messages travel on WebSocket text frames (`NodeMessage`), and high-throughput byte streams travel on zero-copy binary frames (`WsFrame::Binary(bytes::Bytes)` / `StreamEvent::Data(bytes::Bytes)`) prefixed with `[stream_id: u32 BE][payload]` (max chunk `64 KiB`). Reconnects use `backon` jittered exponential backoff; custom TLS roots (`--ca-cert`) load via `rustls-pki-types` (`CertificateDer::pem_file_iter`).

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
         labd_instance_id: String,               // ADR-0003 ownership UUID from labd DB
         effective_max_vms: Option<u32>,         // e.g. Some(1..=2) on macOS, None on KVM
         memory_reserve_mib: u64,                // max(server_override, node_local_reserve)
         artifact_chunk_bytes: u64,              // fixed 64 MiB (R2 uniform-part & CF-Free safe)
         artifact_storage_origin: Option<String>, // pinned R2/S3 origin for object_client (None = LocalFS)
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
   - **Per-stream credit flow control:** Every binary stream (`Console`, `PushFile`, `PullFile`) starts with a bounded credit window (e.g., 2–4 MiB) replenished via `StreamCredit { stream_id, bytes }` as the consumer drains data. Bulk `PushFile` transfers (including 100 MiB–2 GiB pack artifacts/installers) and stalled console consumers backpressure only their own stream without saturating the shared WebSocket or starving VNC/RDP/SSH and RPCs.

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
  - *`Create`:* Mark DB row `Error` (keeping `node_id`, `backend_ref`, and `setup_incomplete` metadata). Reconciler must **not** silently flip a half-initialized `Error` VM to healthy `Stopped`/`Running` (skipping readiness, `clean` snapshot, auto-installed software packs, and `netcond`); surface as incomplete/error for explicit retry or delete.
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

-- Persistent resumable upload sessions (R2 multipart primary & LocalFS chunked fallback;
-- covers node artifacts, admin ISOs & pack artifacts)
CREATE TABLE upload_sessions (
    id              TEXT PRIMARY KEY,
    node_id         TEXT NULL REFERENCES nodes(id) ON DELETE SET NULL,
    user_id         TEXT NULL REFERENCES users(id) ON DELETE SET NULL,
    job_id          TEXT NULL REFERENCES jobs(id) ON DELETE SET NULL,
    purpose         TEXT NOT NULL,                     -- 'golden' | 'archive' | 'iso' | 'pack_artifact'
    target_kind     TEXT NOT NULL,                     -- 'data' | 'archive' | 'library' | 'packs'
    storage_backend TEXT NOT NULL,                     -- 'r2' | 'local_fs'
    object_key      TEXT NOT NULL,                     -- e.g. 'goldens/sha256/<hex>.qcow2', 'archives/<id>.tar', 'packs/sha256/<hex>'
    r2_upload_id    TEXT NULL,                         -- object_store MultipartId (NULL in local_fs mode)
    part_size_bytes BIGINT NOT NULL,                   -- fixed 64 MiB (satisfies R2 uniform-part rule 10048)
    expected_sha256 TEXT NULL,
    max_bytes       BIGINT NOT NULL,
    written_bytes   BIGINT NOT NULL DEFAULT 0,
    staging_path    TEXT NULL,                         -- LocalFS only: inside target_kind's .staging/ dir (same mount)
    expires_at      TEXT NOT NULL,
    created_at      TEXT NOT NULL
);

-- Generic Software Packs, Profiles, Machine Installations & Runbook Scripts (ADR-0008;
-- adopted directly in migrations/0001_initial.sql in place of legacy agent_profiles/machine_agent)
CREATE TABLE software_packs (
    id              TEXT PRIMARY KEY,
    slug            TEXT NOT NULL,                     -- ^[a-z0-9][a-z0-9-]{0,47}$
    name            TEXT NOT NULL,
    description     TEXT NOT NULL DEFAULT '',
    version         TEXT NOT NULL DEFAULT '1.0.0',
    category        TEXT NOT NULL DEFAULT 'general',
    source          TEXT NOT NULL DEFAULT 'ui',        -- 'ui' | 'imported' | 'gitops'
    manifest_json   JSONB NOT NULL,                    -- full validated PackManifest (zero secrets)
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL
);
CREATE UNIQUE INDEX software_packs_slug_lower_idx ON software_packs (LOWER(slug));

CREATE TABLE pack_profiles (
    id                  TEXT PRIMARY KEY,
    pack_id             TEXT NOT NULL REFERENCES software_packs(id) ON DELETE RESTRICT,
    name                TEXT NOT NULL,
    params_json         JSONB NOT NULL DEFAULT '{}'::jsonb,         -- non-secret bound parameter values
    help_overrides_json JSONB NOT NULL DEFAULT '{}'::jsonb,         -- per-param admin org Markdown help
    os_overrides_json   JSONB NOT NULL DEFAULT '{}'::jsonb,         -- mode, artifact_source, download_url, artifact_id, guided_steps
    created_at          TEXT NOT NULL,
    updated_at          TEXT NOT NULL
);
CREATE UNIQUE INDEX pack_profiles_name_lower_idx ON pack_profiles (LOWER(name));
CREATE INDEX pack_profiles_pack_id_idx ON pack_profiles (pack_id);

CREATE TABLE pack_artifacts (
    id              TEXT PRIMARY KEY,
    pack_id         TEXT NOT NULL REFERENCES software_packs(id) ON DELETE CASCADE,
    profile_id      TEXT NULL REFERENCES pack_profiles(id) ON DELETE CASCADE, -- NULL = pack default; set = profile override
    os              TEXT NOT NULL,                     -- 'windows' | 'linux' | 'mac_os'
    source          TEXT NOT NULL,                     -- 'download' | 'upload'
    file_name       TEXT NOT NULL,
    sha256          TEXT NOT NULL,                     -- lowercase hex SHA-256
    size_bytes      BIGINT NOT NULL,
    download_url    TEXT NULL,
    fetched_at      TEXT NOT NULL,
    created_at      TEXT NOT NULL
);
CREATE INDEX pack_artifacts_sha256_idx ON pack_artifacts (sha256);
CREATE UNIQUE INDEX pack_artifacts_pack_default_os_idx ON pack_artifacts (pack_id, os) WHERE profile_id IS NULL;
CREATE UNIQUE INDEX pack_artifacts_profile_os_idx ON pack_artifacts (profile_id, os) WHERE profile_id IS NOT NULL;

CREATE TABLE pack_profile_secrets (
    profile_id      TEXT NOT NULL REFERENCES pack_profiles(id) ON DELETE CASCADE,
    param_key       TEXT NOT NULL,
    ciphertext      TEXT NOT NULL,                     -- SecretBox v1 AEAD, AAD = "pack_secret:<profile_id>:<param_key>"
    updated_at      TEXT NOT NULL,
    PRIMARY KEY (profile_id, param_key)
);

CREATE TABLE machine_packs (
    machine_id        TEXT NOT NULL REFERENCES machines(id) ON DELETE CASCADE,
    pack_id           TEXT NOT NULL REFERENCES software_packs(id) ON DELETE RESTRICT,
    profile_id        TEXT NULL REFERENCES pack_profiles(id) ON DELETE SET NULL,
    state             TEXT NOT NULL DEFAULT 'not_installed', -- 'not_installed' | 'installing' | 'installed' | 'degraded' | 'failed'
    healthy           BOOLEAN NOT NULL DEFAULT FALSE,
    deferred_start    BOOLEAN NOT NULL DEFAULT FALSE,
    version           TEXT NULL,
    summary           TEXT NULL,
    health_json       JSONB NULL,                      -- scrubbed Tier 2 structured health payload
    options_json      JSONB NOT NULL DEFAULT '{}'::jsonb,
    installed_at      TEXT NULL,
    checked_at        TEXT NULL,
    logs_job_id       TEXT NULL,
    logs_collected_at TEXT NULL,
    logs_size_bytes   BIGINT NULL,
    updated_at        TEXT NOT NULL,
    PRIMARY KEY (machine_id, pack_id)
);
CREATE INDEX machine_packs_profile_id_idx ON machine_packs (profile_id);

CREATE TABLE machine_pack_steps (
    machine_id      TEXT NOT NULL,
    pack_id         TEXT NOT NULL,
    step_index      INTEGER NOT NULL,
    done_by         TEXT NOT NULL REFERENCES users(id) ON DELETE RESTRICT,
    done_at         TEXT NOT NULL,
    PRIMARY KEY (machine_id, pack_id, step_index),
    FOREIGN KEY (machine_id, pack_id) REFERENCES machine_packs(machine_id, pack_id) ON DELETE CASCADE
);

CREATE TABLE runbook_scripts (
    id              TEXT PRIMARY KEY,
    slug            TEXT NOT NULL,                     -- ^[a-z0-9][a-z0-9-]{0,47}$
    name            TEXT NOT NULL,
    description     TEXT NOT NULL DEFAULT '',
    category        TEXT NOT NULL DEFAULT 'general',
    source          TEXT NOT NULL DEFAULT 'ui',        -- 'ui' | 'imported' | 'gitops'
    manifest_json   JSONB NOT NULL,                    -- full validated RunbookManifest (zero secrets)
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL
);
CREATE UNIQUE INDEX runbook_scripts_slug_lower_idx ON runbook_scripts (LOWER(slug));

CREATE TABLE runbook_secrets (
    script_id       TEXT NOT NULL REFERENCES runbook_scripts(id) ON DELETE CASCADE,
    param_key       TEXT NOT NULL,
    ciphertext      TEXT NOT NULL,                     -- SecretBox v1 AEAD, AAD = "runbook_secret:<script_id>:<param_key>"
    updated_at      TEXT NOT NULL,
    PRIMARY KEY (script_id, param_key)
);

-- users table gains:
--   password_hash       TEXT NULL   (Argon2id, used in local auth mode)
--   totp_secret_sealed  TEXT NULL   (sealed via SecretBox for optional TOTP 2FA)
--   totp_last_step      BIGINT NULL (replay protection: rejects reused 30s TOTP windows)
--   disabled_at         TEXT NULL   (admin offboarding: blocks login, sessions, and API tokens)

-- Existing table updates in migrations/0001_initial.sql:
-- 1. machines: add node_id TEXT NOT NULL REFERENCES nodes(id); unique index on (node_id, backend_ref)
--    replacing (provider, backend_ref); drop legacy agent_profile_id, agent_installed, agent_state, agent_version.
-- 2. machine_guest: drop legacy seed_path (seeds are now node-local ephemeral ISOs).
-- 3. images: sha256 mandatory (NOT NULL for state = 'ready'); replace legacy agent_profile_id, agent_version,
--    agent_first_boot with baked_packs_json JSONB NOT NULL DEFAULT '[]'::jsonb.
-- 4. snapshot_meta: replace legacy scalar agent_state with packs_snapshot_json JSONB NOT NULL DEFAULT '[]'::jsonb.
-- 5. Drop legacy agent_profiles, machine_agent, and machine_agent_steps tables outright (replaced by ADR-0008).
```

### 4.2 Consolidated PostgreSQL Migration (All 10 SQLite → Postgres Conversions)

All remaining runtime `sqlx::query*` calls across `db/*.rs`, `images/store.rs`, `estimates.rs`, `api/tour.rs`, `secrets.rs`, `storage/migrate.rs`, `e2e.rs`, and integration tests migrate cleanly via a single consolidated Postgres baseline migration (`migrations/0001_initial.sql`) replacing SQLite migrations `0001`–`0020` (legacy `agent/mod.rs` queries and `0004_agent.sql` tables are replaced greenfield by ADR-0008's pack/runbook schema above):

1. **Parameter placeholders:** `?1`/`?2` (and positional `?` in `db/recordings.rs`, `storage/migrate.rs`) → `$1`/`$2`.
2. **Native booleans (incl. Rust bindings):** Replace `INTEGER` `0`/`1` columns (`machines.{gpu,shared,imported,keep_running,disk_expand_pending}`, `images.{managed,custom}`, `machine_guest.password_sealed`, `snapshot_meta.running`, `console_recordings.capped`, plus ADR-0008's `machine_packs.{healthy,deferred_start}`) with `BOOLEAN` and SQL literals `TRUE`/`FALSE`, and update `RecordingRow.capped` + bindings in `db/recordings.rs:22,37,61,85` from `i64` to `bool`.
3. **64-bit floats:** Convert `jobs.progress REAL` (`migrations/0001_init.sql:46`, bound to Rust `Option<f64>` in `db/jobs.rs:22,73,110`) to `DOUBLE PRECISION` (Postgres `REAL` is 32-bit `FLOAT4` and fails `sqlx` runtime type checks with `f64`).
4. **String aggregation:** `group_concat(..., char(10))` (`images/store.rs:74-77`) → `string_agg(..., chr(10))`.
5. **Case-insensitive uniqueness/matching:** Replace `COLLATE NOCASE` sites (`db/machines.rs:215`, `images/store.rs:217`, and ADR-0008 pack/profile/runbook identifiers) with `LOWER(col)` expressions and standalone functional unique indexes (`CREATE UNIQUE INDEX ... ON pack_profiles (LOWER(name))` — never inline `UNIQUE (LOWER(name))` inside `CREATE TABLE`, which is invalid Postgres syntax).
6. **Null-safe inequality:** `IS NOT ?2` (`db/machines.rs:283,391`) → `IS DISTINCT FROM $2`.
7. **Subquery alias:** Add `) AS sub` on `db/jobs.rs:172-174` (`SELECT at, message FROM (...) AS sub ORDER BY id`).
8. **Auto-increment keys:** `INTEGER PRIMARY KEY AUTOINCREMENT` (`audit_log`, `job_log`, `job_timings`) → `BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY`.
9. **Upsert conflict syntax:** `INSERT OR IGNORE` (`0016`, `0020`) → `INSERT ... ON CONFLICT (...) DO NOTHING`.
10. **Driver & pool types:** `pub type Db = sqlx::PgPool` (`db/mod.rs:43`, `sqlx 0.9` with `postgres` + `tls-rustls-aws-lc-rs`, zero OpenSSL); replace `&mut sqlx::SqliteConnection` in `db/jobs.rs:144` (`add_job_log_line`) with `&mut sqlx::PgConnection`; remove SQLite `PRAGMA` / `0600` `.sqlite/-wal/-shm` chmod logic.

### 4.3 Mandatory MVCC Concurrency & Error-Mapping Fixes

- **First-admin race (`db/users.rs:94-101` `upsert_user`):** Under Postgres `READ COMMITTED`, `CASE WHEN EXISTS (SELECT 1 FROM users)` allows two simultaneous first sign-ins to both become `Admin`. Fix: acquire `SELECT pg_advisory_xact_lock(hashtext('testlab:users:first_admin'))` inside the transaction before the `INSERT`.
- **Consistent pagination snapshots (`db/jobs.rs:269`, `db/audit.rs:156`):** `COUNT(*)` + `SELECT ... LIMIT/OFFSET` inside a default `READ COMMITTED` transaction can observe skewed counts. Fix: wrap the two queries in `SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY` (do **not** use `COUNT(*) OVER()`, which returns zero rows and misreports `total = 0` when `offset >= total`).
- **Single-active leader guard with self-fencing (`db/mod.rs`):** On startup, open one dedicated persistent connection (outside the query pool) and acquire `sqlx::postgres::PgAdvisoryLock::with_key(PgAdvisoryLockKey::BigInt(0x544553544C414231))` (`'TESTLAB1'`, `try_acquire`). If acquisition fails, abort startup immediately with an actionable message. Because Postgres releases session advisory locks immediately if that connection drops (PG restart, network blip, `idle_session_timeout`), run a background **keepalive + self-fence loop** on the dedicated connection (periodic `SELECT 1` + lock check), coordinated with reconciler/lifecycle/WS tasks via `tokio_util::task::TaskTracker` for structured graceful drain; if the connection drops or the lock is lost, immediately cancel `state.shutdown` and terminate the process so a second `labd` cannot cause split-brain.
- **Postgres busy/contention mapping (`error.rs:85` `is_db_busy`):** Map `PoolTimedOut` plus Postgres SQLSTATEs `55P03` (`lock_not_available`), `40P01` (`deadlock_detected`), `40001` (`serialization_failure`), and `53300` (`too_many_connections`).
- **Fast isolated testing (`#[sqlx::test]` + `just test-db`):** Use `#[sqlx::test]` against a single ephemeral `just test-db` (`postgres:17-alpine` on `tmpfs` or local `initdb`) for automatic per-test isolated DBs (and template-DB cloning for `test_app()`), avoiding `testcontainers` overhead.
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

### 6.1 Unified `ArtifactStore`, First-Class Cloudflare R2 & Mandatory Content Addressing

`labd` abstracts central artifact storage (`goldens/`, `library/`, `archives/`, `packs/`) behind an internal `ArtifactStore` trait shipping **two backends in Phase 3** (while short `.guac` recordings and per-machine diagnostic log zips remain lightweight controller-local or R2-backed files):

1. **Cloudflare R2 / S3-Compatible Object Storage (`R2ArtifactStore` — Primary default in Phase 3):**
   - **Crate & footprint:** Implemented on **`labd` ONLY** using `object_store >= 0.14.2` (`default-features = false, features = ["aws"]`), which natively uses workspace `reqwest 0.13` + `rustls` + `aws-lc-rs`. `lab-node` and `labctl` add **zero** S3 crates—they execute short-lived presigned URLs directly over plain HTTPS (`reqwest 0.13`).
   - **Control-plane operations:** `labd` uses `object_store::multipart::MultipartStore` (`create_multipart`, `complete_multipart`, `abort_multipart`), `head`/`delete`/`list`, and `Signer::signed_url` / `Signer::signed_url_opts` with `("partNumber", n)` + `("uploadId", id)` to issue short-lived (**15-minute TTL**, re-signable on resume) presigned `GET` and `UploadPart` `PUT` URLs against endpoint `https://<account_id>.r2.cloudflarestorage.com` (region `"auto"`).
   - **Immutable content-addressed keys:** `goldens/sha256/<hex>.qcow2`, `library/sha256/<hex>.iso`, `archives/<id>.tar`, `packs/sha256/<hex>`.
   - **Controller disk & WAN impact:** With R2 enabled, `labd` requires only **~1–5 GiB** of local disk (Postgres, logs, short `.guac` recordings) and eliminates 20–50 GB WAN artifact hairpinning through the controller (with zero R2 egress fees).
2. **`LocalFS` Fallback (`LocalFsArtifactStore` — Optional air-gapped / single-host LAN mode):**
   - Preserves canonical local directories (`library/` ISOs, `goldens/` base qcow2s, `archive/` machine archives + image backups, `recordings/`, `packs/` content-addressed pack artifacts + diagnostic log zips) and `/proc/self/mountinfo` removable-mount guards (`library_mount`, `archive_mount`) on `labd`.
   - **Sizing trade-off (LocalFS only):** Without R2, plan controller disk realistically: a minimal 2-Windows + 2-Linux lab consumes **~100–160 GiB** centrally (Windows ISOs ~5–7 GB each, Windows goldens ~14–22 GiB each, Ubuntu Desktop ~5.4 GB, custom `MakeImage` goldens 5–25 GiB, compressed archives 6–20+ GiB, up to 25 GiB in-flight `.part` staging, plus `.guac` recordings); a full 4-Windows catalog + team custom images/archives reaches **~250–500+ GiB**. Hosting a `LocalFS` controller on a remote VPS with LAN KVM nodes also incurs 20–50 GB WAN artifact hairpins.
- **Mandatory SHA-256 & R2 composite-checksum invariant:** Every `ready` image in `images` must have a non-null `sha256` (fixing `images/custom.rs:511`). Because Cloudflare R2 multipart `SHA256` is **composite-only** (not contiguous full-object SHA-256), presigned `UploadPart` requests use `UNSIGNED-PAYLOAD` (with optional per-part `Content-MD5`), `labd` verifies `HeadObject.size == expected_size` before promoting the DB row at its content-addressed key, and **every downloading `lab-node` stream-verifies full-object SHA-256 into `.part` before atomic rename into `cache/sha256/<hex>.qcow2`**.
- **Logical `ImageRef` in `RemoteCreateSpec`:** Replaces raw host paths (`CreateSpec::{base_image, install_media}`):
  ```rust
  pub enum ImageRef {
      Artifact { image_id: Uuid, sha256: String, size_bytes: u64, format: String },
      Oci { reference: String }, // Tart macOS images
  }
  ```

### 6.2 Pull-on-Demand Node Cache, Single-Flight & Safe Eviction

- **Cache layout on KVM `lab-node`:** `<node_data_dir>/cache/sha256/<hex>.qcow2` (or `.iso`), mode `0444`.
- **Single-flight pull (R2 presigned `GET` & `LocalFS` `ServeFile`):** On cache miss, `lab-node` acquires a per-`sha256` lock from a lightweight ~40-LOC `HashMap<String, Weak<tokio::sync::Mutex<()>>>` so concurrent creates never double-download:
  1. `lab-node` sends `GET /api/node/artifacts/{sha256}` on `control_client` (configured with `redirect::Policy::none()` so `Bearer labnode_...` never leaks).
  2. **R2 primary path:** `labd` validates authorization and returns `302` to a 15-min presigned R2 `GET` URL (which natively supports HTTP `Range` across multipart boundaries). `lab-node` validates the redirect target against `Welcome.artifact_storage_origin` and streams via `object_client` (`SafeDnsResolver`, zero auth headers, `backon` retries, `tokio-util/io` streaming), re-requesting a fresh presigned URL from `labd` if a long resume outlives the 15-min TTL.
  3. **`LocalFS` fallback path:** `labd` serves `200`/`206` directly via `tower-http/fs` (`ServeFile::try_call`) with full RFC 9110 `Range`/`If-Range`/`HEAD` support.
  4. In both backends, `lab-node` emits `RpcProgress`/`RpcLog` back to `labd`, **stream-verifies full-object SHA-256** into a `.part` file, sets `chmod 0444`, and atomically renames into `cache/sha256/<hex>.qcow2`.
- **Co-located same-host fast path (`local_artifact_dir`, `LocalFS` fallback only):** When `lab-node` runs on the same host as a `LocalFS`-backed `labd`, configuring `local_artifact_dir = "/var/lib/testlab/goldens"` (read-only) lets `lab-node` verify SHA-256 and clone into `cache/sha256/` without HTTP transfer while keeping 100% of control/RPC paths identical, subject to Linux filesystem constraints:
  - **Reflink (`rustix::fs::ioctl_ficlone`, preferred):** On **btrfs** or **XFS** (with reflink), safe `rustix::fs::ioctl_ficlone` (already in workspace `rustix`, zero `unsafe` and zero extra crates) succeeds on `0444` files across different UIDs (`labd`/container UID → `lab-node`) and across bind mounts on the same superblock with zero disk duplication.
  - **Hardlink (`linkat`, `fs.protected_hardlinks=1`):** Linux defaults to `fs.protected_hardlinks=1`, which returns `EPERM` when a non-root `lab-node` tries to hardlink a `0444` file owned by a different UID (`labd` or a Docker container UID), and returns `EXDEV` across any two mounts (including bind mounts and Docker named volumes). Hardlinking only works when `labd` and `lab-node` share both the **same UID** and the **same mount**.
  - **ext4 fallback:** `ioctl_ficlone` returns `EOPNOTSUPP` on ext4; if UIDs or mounts differ on ext4, `lab-node` falls back to `copy_sparse` (preserving sparse holes via `SEEK_DATA`/`SEEK_HOLE`, never non-sparse `fs::copy`).
  - **Symlinks strictly forbidden:** `lab-node` must **never** symlink `cache/sha256/<hex>.qcow2` to `local_artifact_dir`: `lab-libvirt/src/lifecycle.rs:81,154` calls `canonicalize()` on `base_image`, which would embed raw `labd` paths into QEMU backing chains—breaking cache-eviction accounting and VM isolation if `labd` moves or deletes files.
- **Safe eviction (race-free):** Before evicting LRU cache entries (when cache exceeds `max_cache_gib` or node free space dips below threshold), `lab-node` holds the per-`sha256` single-flight lock **and** scans local VM backing files (`qemu-img info`)—never evicting any image referenced by an existing VM (running, stopped, or hibernated) or an active create.
- **Optional pre-warming:** Admins can call `POST /api/nodes/{id}/cache/warm { image_id }` to pull a golden image onto a node ahead of time via `NodeRpcOp::EnsureImage`.

### 6.3 Node-Local `SeedSpec` ISO Generation

- `labd` stops running `xorriso` and stops writing `seed.iso` to `<data_dir>/seeds/`.
- Instead, `RemoteCreateSpec` carries `seed: Option<SeedSpec>` (`volume_label`, `files: Vec<(String, Vec<u8>)>` — ~350 KiB–1 MiB of cloud-init YAML or Windows unattend XML) over the encrypted WSS channel.
- `lab-node` generates `<node_data_dir>/machines/<vm>/seed.iso` locally, sets restrictive permissions (`0640`, owner `lab-node`, group `libvirt-qemu`/`kvm`), and deletes it automatically when `provider.delete()` removes the machine directory. Plaintext guest passwords never touch `labd`'s disk.
- **Phase 3 `hadris-iso` spike:** Run a time-boxed spike testing pure-Rust `hadris-iso` (Joliet + RRIP `IsoImageWriter`) against real **Windows PE (`autounattend.xml`)** and **Ubuntu cloud-init (`cidata`)** boots before dropping the `xorriso` OS dependency on Linux KVM `lab-node` (keeping the 30-line `xorriso` wrapper as fallback if any guest quirk surfaces).

### 6.4 Resumable Multipart & Chunked Uploads (`MakeImage`, Catalog Builds, Archives & Admin ISOs)

Transferring 5–25 GiB Windows goldens, archives, or ISOs over WAN/Wi-Fi in a single monolithic `PUT` risks losing hours of progress on a transient disconnect (and breaks Cloudflare R2's 5 GiB single-PUT cap and Cloudflare Free's 100 MiB proxy limit). Both backends share one persistent `upload_sessions` lifecycle with a **fixed `part_size_bytes = 64 MiB`** part size:

#### Primary Path: Direct Cloudflare R2 Multipart Upload (`storage_backend = 'r2'`)

1. **Session start (`POST /api/node/artifacts/uploads`, or `POST /api/images/uploads` for admin Web UI/`labctl`):**
   - When dispatching `FlattenAndUpload` / `ExportAndUpload`, `labd` includes a scoped `UploadGrant { grant_id, max_bytes, expires_at }` bound to `(node_id, job_id, purpose)`.
   - After flattening/packing and hashing locally, the uploader posts `{ grant_id, size_bytes, sha256 }` (`Bearer labnode_...` or admin auth). `labd` validates the grant and `size_bytes <= max_bytes`, invokes `object_store` `create_multipart(object_key)` → `r2_upload_id`, persists `upload_sessions` (`storage_backend = 'r2'`, `object_key`, `r2_upload_id`, `part_size_bytes = 67_108_864`), and returns `{ upload_id, part_size_bytes, mode: "presigned_multipart" }`.
2. **R2 uniform-part rule (error `10048`):** Unlike AWS S3, Cloudflare R2 rejects multipart uploads with error `10048` if non-trailing parts have differing byte lengths. Fixing `part_size_bytes = 64 MiB` per session guarantees every part `1..N-1` is exactly `64 MiB` (only the final part `N` may be smaller), supports objects up to **640 GiB** within R2's 10,000-part limit, and matches the `LocalFS`/Cloudflare-Free chunk ceiling.
3. **Presigned `UploadPart` `PUT`s (`POST .../uploads/{upload_id}/parts`):**
   - Uploader requests short-lived (**15-minute TTL**) presigned `UploadPart` URLs for a batch of part numbers (`Signer::signed_url_opts` with `("partNumber", n)` + `("uploadId", r2_upload_id)`). Expired URLs are simply re-signed on resume without restarting completed parts.
   - `lab-node` validates each URL against `Welcome.artifact_storage_origin` and streams each 64 MiB part directly to R2 via `object_client` (`UNSIGNED-PAYLOAD`, optional per-part `Content-MD5`, `backon` retries), recording each response `ETag`.
4. **Finalize (`POST .../uploads/{upload_id}/complete { sha256, parts: [{ part_number, etag }] }`):**
   - `labd` calls `object_store` `complete_multipart(object_key, r2_upload_id, parts)`, verifies **`HeadObject.size == expected_size`**, promotes the Postgres record (`images` / `archives`), and deletes the `upload_sessions` row.
5. **Multipart abort GC & bucket lifecycle:**
   - `labd`'s periodic TTL reaper deletes expired/cancelled `upload_sessions` and calls `abort_multipart(object_key, r2_upload_id)`.
   - **Belt-and-suspenders bucket rule:** Operators configure a **1-day `AbortIncompleteMultipartUpload`** lifecycle rule on the R2 bucket (overriding R2's 7-day default) so orphaned parts are guaranteed to be cleaned up even if `labd` is down.
6. **Required R2 CORS policy (for direct Web UI browser ISO uploads only; not needed for `lab-node` or `labctl`):**
   - `AllowedOrigins`: `["https://<testlab-public-origin>"]` (never `*`)
   - `AllowedMethods`: `["PUT", "GET", "HEAD"]`
   - `AllowedHeaders`: explicit list (e.g. `["content-type", "content-md5"]`)
   - **`ExposeHeaders`: `["ETag"]`** — mandatory so browser `fetch()` can read part `ETag` headers for `complete_multipart`.

#### Fallback Path: `LocalFS` Resumable Chunked Upload (`storage_backend = 'local_fs'`)

Used for air-gapped or single-host LAN installs without R2, via the same `/api/node/artifacts/uploads/*` and `/api/images/uploads/*` routes:
- **Start (`POST .../uploads`):** Runs central free-space preflight **accounting for upfront in-flight byte reservations** (`Storage::require_space` subtracts all active reserved bytes across concurrent uploads/jobs from `statvfs` free space so concurrent 5–25 GiB transfers cannot race to `ENOSPC`) and persists `upload_sessions` (`storage_backend = 'local_fs'`, `staging_path`).
- **Chunk (`PATCH .../uploads/{upload_id}?offset=<bytes>`):** ≤ 64 MiB chunks carrying `X-Chunk-Sha256` and `Content-Length`, written into **per-target staging directories** on the same filesystem/mount as the destination (`<data_dir>/images/golden/.staging/<upload_id>.part`, `<archive_dir>/.staging/<upload_id>.part`, or `<library_dir>/.staging/<upload_id>.part`) so atomic `rename()` never fails with `EXDEV`. Resuming after disconnect queries `HEAD .../uploads/{upload_id}` for `written_bytes`.
- **Finalize (`POST .../uploads/{upload_id}/complete { sha256 }`):** Verifies full-file SHA-256, atomically `rename()`s within the target mount, deletes `upload_sessions` (releasing reservation), and updates Postgres.
- **Orphan `.part` GC & dedicated semaphores:** Startup sweep + periodic TTL reaper unlink orphaned `.staging/*.part` files and release reservations. `/api/node/artifacts/*`, `/api/images/uploads/*`, and `/api/node/ws` use dedicated bounded semaphores **outside** `hardening.rs`'s 256-permit `http_concurrency` semaphore so bulk transfers never starve interactive UI/API traffic.

### 6.5 `MakeImage`, Catalog Builds & Cross-Node Archive/Restore

- **Custom `MakeImage`:** Runs on the machine's owning `lab-node`. Preserves ADR-0004's safety invariant: takes `before-base-image` snapshot → generalizes (`sysprep`/`linux-generalize.sh`) → flattens locally (`qemu-img convert -O qcow2`) → computes SHA-256 → uploads via 64 MiB parts (direct R2 multipart or `LocalFS` chunked) → hardlinks flattened file into node's own `cache/sha256/` (immediately warm!) → reverts & deletes `before-base-image` snapshot.
- **Catalog Builds (`Autounattend` Windows & `CloudBuild` Linux Desktop):** `labd` schedules the build onto an eligible KVM node with sufficient RAM and `2× expected_golden` free disk. The node pulls the required ISOs/base qcow2, creates `tl-golden-*`, drives install via `Provider::send_key` + `exec`, flattens, computes SHA-256, and uploads back via R2 multipart (or `LocalFS` chunked).
- **Cross-node Archive & Restore (`tar >= 0.4.45`):**
  - *Archive:* Owning node compresses disks (`qemu-img convert -c`), bundles `disk*.qcow2` + domain XML + NVRAM + optional `swtpm/` state into an **uncompressed `.tar`** (`tar >= 0.4.45` inside `spawn_blocking`, pinned past `RUSTSEC-2026-0067`—avoiding double-compressing already-compressed qcow2s), computes SHA-256, and uploads `archives/<id>.tar` via R2 multipart (or `LocalFS` `archive_dir/.staging/`, preserving `archive_mount`). Note that bundling into a single `.tar` (vs today's plain local archive directories) needs temporary staging space on the node; admission/preflight accounts for up to 2× compressed archive size during pack/unpack. Once `labd` promotes the archive object and persists `manifest.json` (with sealed guest credentials), it calls `RemoveExported`. If `RemoveExported` returns `NotFound`, treat as already removed; on any other `RemoveExported` error or WS disconnect, **never delete the promoted archive**—keep the valid archive intact and report an actionable cleanup warning.
  - *Restore:* Can target **any** online, schedulable KVM node. `labd` marks the machine `Restoring` (with `target_node_id`), target node pulls `archives/<id>.tar` (stream-verifying SHA-256 and stream-extracting or unlinking the `.tar` immediately after unpack to bound peak temp disk), re-links against its local cached golden (`qemu-img convert -B` if `sha256` matches), **rewrites OVMF UEFI loader/VARS template paths** to match the target node's discovered firmware (`FirmwareSet::detect()` — handling `/usr/share/OVMF` vs `/usr/share/edk2/ovmf` distro differences), restores bundled `swtpm` state best-effort (with clear warning if incompatible/missing; BitLocker is already disabled), and defines the domain.

---

## 7. Server & Node Setup / Onboarding DX

### 7.1 Central Server Deployment Options

Both deployment models run the exact same `labd` binary, Postgres schema, and `labd.toml` bootstrap schema (shrunk to bootstrap-only keys: `listen`, `database_url`, `data_dir`, `key_file`, `public_origin`, `allowed_hosts`, `trusted_proxies`, `[auth]`, `[artifacts]` [R2 bucket/endpoint/credentials or `local_fs`], `guacd_addr`). With Cloudflare R2 enabled (Phase 3), the controller needs only **~1–5 GiB** of local disk—eliminating 100–500+ GiB central storage provisioning and WAN artifact hairpinning so `labd` runs comfortably on a small VPS or container host (while `LocalFS` remains available for air-gapped or single-host LAN setups):

1. **Docker Compose Stack (Recommended default for dedicated servers & multi-node teams):**
   - Ships `deploy/compose.yaml` with `labd` (`ghcr.io/.../labd`), `postgres:17-alpine`, `guacd` sharing `labd`'s container loopback via `network_mode: service:labd` (`127.0.0.1:4822`, **no `network_mode: host`**), and **bundled `caddy`** (automatic Let's Encrypt TLS on ports 80/443 fronting `labd`, no Nginx template needed). Optional profiles support `--profile cloudflared` (for CGNAT / no port 443) or disabling bundled Caddy for bring-your-own reverse proxy / Tailscale-only installs.
   - `SecretBox` key mounted via Docker `secrets:` (`0600` file at `/run/secrets/labd_key`).
   - Zero host Rust/Node build, zero `libvirt`/`CAP_NET_ADMIN`/polkit/`DOCKER-USER` plumbing on the controller, and tiny ~1–5 GiB controller disk when backed by R2.
   - If the same Linux machine also runs KVM VMs, run native `lab-node` on the host joining `ws://127.0.0.1:7610`.
2. **Bare-Metal Single-Binary Installer + `labd init` Wizard:**
   - Prebuilt signed release binaries (`labd`, `labctl`, `lab-node` for `linux-x86_64`, `linux-aarch64`, `darwin-arm64`) eliminate on-host compilation (`--from-source` stays an opt-in fallback).
   - Interactive `labd init [--all-in-one | --controller]` (using `rpassword`, or `dialoguer` + `indicatif` gated on `IsTerminal`): configures Postgres connection (or local Postgres), configures R2 or `LocalFS` artifact storage, picks exposure (**Caddy auto-TLS** default vs BYO-proxy / Tailscale / optional Cloudflare Tunnel), generates `0600` key + systemd units, and in `--all-in-one` mode automatically enrolls the co-located `lab-node`.

### 7.2 Human Auth Modes (Built-in Primary, Cloudflare Optional — Orthogonal Track)

Built-in invite-only `local` auth and bundled Caddy are **architecturally orthogonal** to distributed nodes and PostgreSQL (`IdentityResolver` is already abstracted at `auth.rs:95-101`, and `/api/node/*` sits outside `require_user`). They can ship independently of the multi-node phases (scheduled in Phase 4).

- **Mode 1 — Built-in Invite-Only `local` Auth (Primary Default):** Self-contained human authentication requiring zero third-party IdP or tunnel:
  - **Bootstrap & invites (no secret URL paths):** First boot prints a short-lived single-use admin bootstrap link; admins invite team members via single-use expiring invite links (`user_invites`, SHA-256 hashed); **zero open signup** exists anywhere. One-time bootstrap/invite/reset tokens are delivered via URL fragment (`#token=...`) or POST form exchange—never in URL path segments (which are logged by `TraceLayer` in `lib.rs:78-83` and proxy access logs).
  - **Passwords, TOTP 2FA & recovery:** Passwords hashed with **Argon2id** (`argon2 0.6`); optional **TOTP 2FA** (~35-LOC RFC 6238 on `aws-lc-rs::hmac` + `data-encoding` `BASE32_NOPAD`; enrollment QR rendered client-side in SvelteKit from `otpauth://` or optionally via `qrcode` with `default-features = false, features = ["std"]`; secret sealed via `SecretBox` in `users.totp_secret_sealed`) with **single-use recovery codes** (`user_totp_recovery_codes`), replay protection (`users.totp_last_step`), per-account TOTP brute-force lockout, and a separate pre-2FA challenge token that cannot satisfy `require_user`. Admins (and host CLI `labd user reset-password` / `labd user reset-totp`) can issue single-use password-reset links or clear lost TOTP without direct SQL.
  - **User offboarding & session revocation:** Admins can disable accounts (`users.disabled_at`), immediately blocking login, revoking all `user_sessions`, and invalidating the user's `api_tokens`. Password changes, TOTP changes, and admin role demotions revoke all other `user_sessions` and actively close open `/api/console/ws` tunnels and `/api/events` SSE streams for revoked sessions.
  - **Session cookies (HTTPS vs plain-HTTP LAN):** Parsed/formatted with `cookie 0.18` (no `signed`/`private` features; opaque 256-bit tokens SHA-256 hashed in Postgres `user_sessions`). On HTTPS origins (bundled Caddy / BYO-proxy / Tailscale HTTPS / Cloudflare), sessions use DB-revocable `__Host-lab_session` (`HttpOnly`, `Secure`, `Path=/`, `SameSite=Lax`). Because browsers reject `__Host-` + `Secure` cookies over plain `http://` (other than `localhost`), plain-HTTP LAN installs must either enable Caddy internal TLS / Tailscale HTTPS or explicitly opt into an insecure-LAN cookie name (`lab_session` without `__Host-`/`Secure`, loudly warned at startup).
  - **Trusted proxies, rate limiting & strict boundaries:** Protected by per-IP and per-account login rate limiting (extending `crates/labd/src/ratelimit.rs`). `labd` configures `trusted_proxies` (matched via `ipnet`, covering loopback **and** Docker Compose's Caddy bridge CIDR) and extracts client IP via a custom **rightmost untrusted `X-Forwarded-For` hop** parser (never leftmost); `CF-Connecting-IP` is honored **only** when Cloudflare mode is enabled, and Caddy strips client-supplied `CF-Connecting-IP` (`header_up -CF-Connecting-IP` in `deploy/labd.Caddyfile`). Preserves strict Bearer-over-cookie precedence (`CompositeAuth` never falls back to a cookie on an invalid Bearer token) and rejects `AuthMethod::LocalSession` on `POST /mcp` (matching `api/mcp.rs:164-177`).
- **Mode 2 — `cloudflare_access` (Optional Adapter):** Existing RS256 JWKS verification + `allowed_emails`, enabled when deploying behind `--profile cloudflared` + Cloudflare Access.
- **Mode 3 — `oidc` (Phase 5, deferred):** Standard OIDC + PKCE (`openidconnect` with `default-features = false` + custom `reqwest 0.13` adapter; Authentik, Keycloak, Entra ID, Okta, Google) plugs cleanly into the same `IdentityResolver` abstraction.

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
   - **Role-scoped preflight (`lab-node doctor`):** Shares pure report/parse types in `lab-core::doctor` (controller checks live in `labctl`; KVM/Tart node checks live in `lab-node-bin`—`lab-node-bin` **never** depends on `labctl`). Verifies KVM/libvirt/swtpm/OVMF/virbr0/`DOCKER-USER`/save-space on Linux, or Apple Silicon/Tart/APFS/sleep settings on macOS; fails fast with exact `Fix:` commands (`--skip-doctor` escape hatch).
   - **Atomic token exchange (`POST /api/node/join`):** Sends `Authorization: Bearer labjoin_...` + hardware manifest directly to `https://<server>/api/node/join` (zero third-party Access policies or Service Tokens required in the default Caddy deployment). Inside a single Postgres transaction, `labd` binds RFC 3339 UTC `$now` (avoiding `TEXT > TIMESTAMPTZ` errors from `NOW()`), atomically claims the token (`UPDATE node_join_tokens SET used_at = $now WHERE token_prefix = $1 AND used_at IS NULL AND expires_at > $now`), inserts the `nodes` row with a freshly minted persistent `labnode_<8hex>_<32B>` (storing only SHA-256), then updates `node_join_tokens.used_by_node_id = $node_id` (preserving FK order), returning `{ node_id, node_token, ws_url, protocol_version }`.
     > **Optional — if using `--profile cloudflared` with Cloudflare Access:** Add a Cloudflare Access **Bypass** policy on `/api/node/*` (safe because every `/api/node/*` route enforces 256-bit constant-time bearer tokens, rejects `Origin`, never resolves human users, and rate-limits by IP), or pass `--cf-client-id` + `--cf-client-secret-file` if your org mandates edge Service Tokens.
   - **Self-managed OS service (`lab-node service install`):**
     - *Linux:* Creates `lab-node` user in `libvirt` group, writes `0600` token + `/etc/lab-node/config.toml`, installs hardened `/etc/systemd/system/lab-node.service` (with `CAP_NET_ADMIN` + `ReadWritePaths=`) and `testlab-docker-user.service` if Docker is present, runs `systemctl enable --now lab-node`.
     - *macOS:* Writes `0600` token + `~/.config/lab-node/config.toml`, generates `~/Library/LaunchAgents/io.testlab.node.plist` with resolved `$HOME` and Homebrew `PATH`, loads via `launchctl bootstrap` + `kickstart`.
   - **Live confirmation:** Waits up to 15s for the WebSocket `Hello`/`Welcome` handshake and prints online status + detected capacity.

### 7.4 Day-2 Lifecycle & `labctl login`

- **Day-2 server controls (Web UI + `labctl node`):** `list`, `inspect`, `drain`/`undrain`, `update` (`memory_reserve_mib`, `max_vms`, `labels`, `name`), `revoke` (immediately drops active WS + invalidates `token_hash`, zero restart), `remove` (refuses while VMs exist unless `--force`).
- **Day-2 node controls (`lab-node`):** `status`, `doctor`, `logs`, `leave` (deregisters + removes service, never touches VMs), `service install|uninstall|restart`, `upgrade` (fetches the server-matched version from the **pinned official release origin**, verifies a **cryptographic `.minisig` signature + signed trusted comments via `minisign-verify 0.3` against a public key embedded in `lab-node`**, enforces **anti-downgrade** `target_version >= current_version` via `semver` unless `--allow-downgrade`, then atomically swaps via same-dir rename or `self-replace` and restarts; running QEMU/Tart VMs survive daemon restart and re-sync on reconnect).
- **Version skew visibility:** `GET /api/nodes` surfaces `version_status: up_to_date | update_available | incompatible` comparing `Hello.node_version` / `protocol_version` against `labd` using `semver`.
- **Clean DB-only node registry (no `[tart]` TOML shim):** Remove `[tart]` and `LABD_TART_*` config keys completely from `labd.toml`—all KVM and Tart nodes live exclusively in the PostgreSQL `nodes` table via `lab-node join`.
- **CLI DX:** Add `labctl login <url>` to interactively configure `~/.config/labctl/config.toml` (`0600`) and verify `/api/me`.

---

## 8. Security Boundaries & API / MCP Contract

### 8.1 Strict 3-Way Credential Isolation

| Credential | Prefix / Mechanism | Allowed Surface | Hard Invariants |
|---|---|---|---|
| **Human Session** | Built-in invite-only `__Host-lab_session` cookie (Argon2id + optional TOTP 2FA) or optional CF Access RS256 JWT | Full SPA, consoles, token/user/invite/node admin, images, archives | Zero open signup; per-IP & per-account login/TOTP throttling; `Origin` & `Sec-Fetch-Site` enforced on mutations & `/api/console/ws` (even when `public_origin` is unset); rejected on `POST /mcp`; CF Service Tokens cannot impersonate humans. |
| **User API Token** | `Authorization: Bearer lab_<8hex>_<secret>` | Scoped REST + `POST /mcp` (`lab:read`, `lab:vm`, `lab:packs`, `lab:guest`) | `check_api_token_route` hard-blocks all node admin/join/drain/revoke/cache-warm routes and all pack/profile/runbook authoring, TOML import, `packs_dir` sync, artifact upload/download, and secret-reveal routes (`403`). Allows `GET /api/nodes` and `GET /api/nodes/{id}` under `lab:read`, and curated pack/runbook invocation under `lab:packs` without `lab:guest` arbitrary exec (§9.7). Enforces `machine_prefix` + imported-VM blocks. |
| **Node Credentials** | `labjoin_...` (one-time) & `labnode_...` (persistent) | Mounted **outside** `require_user`: `/api/node/join`, `/api/node/ws`, `/api/node/artifacts/*` | Rejects any `Origin` header (`403`); never resolves a human `User`; tight IP rate limiting (`5 fails / 5 min` on `/api/node/join`); per-node DB identity prevents cross-node spoofing or artifact tampering. |

### 8.2 Direct-Exposure Perimeter & Worker Node Security Rules

- **Direct-exposure perimeter (`labd` behind bundled Caddy):** With Testlab exposed directly on ports 80/443 (no mandatory Cloudflare edge WAF), `labd` enforces strict perimeter defenses in-process: `Host` allowlist (`allowed_hosts`), exact `Origin` validation on `/api/*`, `/mcp`, and mandatory on `/api/console/ws` (**still enforced when `public_origin` is unset** by deriving the expected origin from the validated `Host` header + request scheme), rejecting missing `Origin` or `Sec-Fetch-Site: cross-site|same-site` on cookie-backed mutations, SHA-256 hashed SPA CSP, per-IP and per-account login/TOTP rate limits, and `trusted_proxies` rightmost-untrusted `X-Forwarded-For` extraction (`CF-Connecting-IP` is stripped by `deploy/labd.Caddyfile` and ignored outside Cloudflare mode).
- **Zero inbound ports on worker nodes:** All compute nodes connect outbound-only over WSS + HTTPS.
- **Supply-chain hardening on `lab-node upgrade`:** Because `lab-node` holds root-equivalent `libvirt` group membership + `CAP_NET_ADMIN` on Linux (and runs in the user's interactive session on macOS), SHA-256 checksums alone are insufficient—a compromised `labd` controller or release mirror must never be able to push trojanized worker binaries. `lab-node upgrade` pins the official release origin, verifies an **Ed25519/minisign signature** using an embedded release signing public key, and enforces version monotonicity (`target >= current` unless `--allow-downgrade`).
- **Secret scrubbing on `lab-node`:** Worker nodes transiently receive decrypted guest passwords (`SeedSpec`) and pack/runbook secrets (`Provider::push_file` / `Provider::exec`). `lab-node` **must never log** `exec` command arguments, env vars, stdin/stdout payloads, `PushFile`/`PullFile` payloads, or `SeedSpec` file contents—only operation name, machine ref, duration, and exit code—and **never caches** decrypted `params.json`/`env.*` files. `seed.iso` is written `0640` and deleted with the VM directory.
- **Dual-client SSRF boundary on `lab-node` (shared `SafeDnsResolver`):** Never relax `SafeDnsResolver` (shared between `labd` and `lab-node`) for RFC1918/loopback/metadata (`169.254.169.254`)/CGNAT (`100.64.0.0/10`)/ULA/DNS-rebinding. `lab-node` uses **two distinct `reqwest::Client` instances** so a `302` redirect or compromised controller can never leak node credentials or pivot a worker into LAN/metadata SSRF:
  1. **`control_client`:** Pinned strictly to `server_url` (requiring `https://` + optional `--ca-cert` via `rustls-pki-types`; plaintext `http://` allowed only for loopback `127.0.0.1`/`::1` or explicit `--insecure-http`), sends `Authorization: Bearer labnode_...`, and sets **`redirect::Policy::none()`** so `302` presigned redirects never leak `Bearer labnode_...` or optional CF Service Token headers to R2.
  2. **`object_client`:** Sends **zero auth headers**, sets **`redirect::Policy::none()`** (R2 presigned URLs return `200`/`206` directly), requires **HTTPS-only**, wires **`SafeDnsResolver`**, and validates every presigned `GET` / `UploadPart` URL against the exact `(scheme, host, port)` of **`Welcome.artifact_storage_origin`**. Self-hosted LAN MinIO/Garage on RFC1918 requires explicit local opt-in (`--allow-storage-origin <origin>` in `lab-node` config).
- **Scoped artifact access:** `GET /api/node/artifacts/{sha256}` serves only `ready` catalog/golden images or an active restore assigned to *that* authenticated `node_id`. Upload sessions enforce `(upload_id, node_id, job_id, max_bytes)` and full SHA-256 verification before promotion.
- **Isolated semaphores:** `/api/node/ws` and `/api/node/artifacts/*` use dedicated semaphores outside `hardening.rs`'s 256-permit `http_concurrency` cap while preserving `Host` allowlist, `Origin` rejection, and defensive headers.

### 8.3 Clean REST API & MCP Contract (`lab-core`, `lab-mcp`)

No backwards-compatibility shims are required across Protocol v2, REST/MCP schemas, or `labd.toml`—prefer the cleanest multi-node target contract directly:
- **REST endpoints & schemas:**
  - `GET /api/nodes`, `GET /api/nodes/{id}` (`CurrentUser`, allowed for `lab:read` tokens)
  - `PATCH /api/nodes/{id}`, `DELETE /api/nodes/{id}`, `POST /api/nodes/{id}/revoke`, `POST /api/nodes/{id}/cache/warm` (human admin only)
  - `POST /api/nodes/join-tokens`, `GET /api/nodes/join-tokens`, `DELETE /api/nodes/join-tokens/{id}` (human admin only)
  - `POST /api/node/join`, `GET /api/node/ws`, `GET /api/node/artifacts/{sha256}`, `POST|POST(parts)|PATCH|HEAD|POST(complete) /api/node/artifacts/uploads/*` (node-auth only; R2 presigned multipart primary + `LocalFS` chunked fallback)
  - `POST|POST(parts)|PATCH|HEAD|POST(complete) /api/images/uploads/*` (human admin / `labctl` direct R2 multipart or `LocalFS` chunked ISO upload)
  - Generic Software Pack, Profile, Runbook & Machine Pack routes (`/api/packs*`, `/api/packs/uploads/*`, `/api/pack-profiles*`, `/api/runbooks*`, `/api/machines/{id}/packs*`, `/api/machines/{id}/runbooks*`; full contract in §9.8)
  - `Machine`: carries `node_id: String` (and `node_name`), and `packs: Vec<MachinePackSummary>` (replacing legacy single-agent fields).
  - `CreateMachineRequest`: adds optional `node_id: Option<String>` and `packs: Vec<MachinePackInstallSpec>` (replacing `agent_profile_id`).
  - `ClusterCapacity` (replacing legacy single-host `HostCapacity` fields): returns `nodes: Vec<NodeInfo>` as the authoritative per-node capacity, `draining`, `capabilities`, and `cached_images`, plus controller storage locations (`storage`).
- **MCP (`crates/lab-mcp`, strict `deny_unknown_fields`):**
  - New tool `list_nodes` (`lab:read`).
  - Optional `node_id` parameter on `list_machines` (filter), `create_machine`, and `create_machines` (placement pin), plus `packs` on `create_machine` and `create_machines`.
  - Generic pack & runbook tools replacing the 5 legacy ControlUp agent tools (`list_packs`, `list_pack_profiles`, `list_runbooks` under `lab:read`; `install_pack`, `uninstall_pack`, `check_pack_health`, `collect_pack_logs`, `run_pack_action`, `run_runbook` under `lab:packs`; see §9.8).
  - `cluster_capacity` (or updated `host_capacity`) returns per-node capacity + controller storage cleanly without legacy single-host shim fields; `get_network_options` returns per-node capability availability.
  - Long-running cold pulls and pack/runbook jobs stream `RpcLog`/`RpcProgress` into MCP SSE `notifications/progress` frames automatically.

---

## 9. Generic Software Packs, Runbook Scripts, Health Checks & Log Collection

> **Binding ADR:** [ADR-0008: Generic Software Packs & Runbooks](./adr/0008-generic-software-packs.md) · **Reference Pack:** [`docs/examples/controlup-edge-dx.pack.toml`](./examples/controlup-edge-dx.pack.toml)

Testlab removes all ControlUp-specific schemas, URLs, and scripts from core Rust and replaces them with a **vendor-neutral Software Pack and Runbook subsystem** layered strictly above `Arc<dyn Provider>`. Any endpoint agent (ControlUp Edge DX, CrowdStrike, Datadog, Wazuh, Tailscale), diagnostic utility (Sysmon, Wireshark), or internal test harness achieves full first-class lifecycle management—with zero vendor code in `lab-core`, `labd`, `lab-node`, `lab-mcp`, or `labctl`.

### 9.1 Core Domain Model (Four Primitives + Shared `GuestScriptRunner`)

1. **Software Pack (`software_packs`) — Reusable Blueprint (zero secrets):**
   - Identified by `id`, `slug` (`^[a-z0-9][a-z0-9-]{0,47}$`, unique `LOWER(slug)`), `name`, `description`, `version`, `category`, and `source` (`ui` | `imported` | `gitops`).
   - **Typed parameter schema (`params[]`):** `key` (`^[a-z][a-z0-9_]{0,47}$`), `label`, `help_md`, `kind` (`string` | `secret` | `bool` | `int` | `enum` with `values[]`), `required`, `default`, `pattern` (regex validated on save/install, replacing hardcoded Rust validators), `os_only` (e.g., `["linux"]`), `requires_param` (e.g., `proxy_test_ip` requires `proxy`), `scrub: bool` (defaults `true` for `secret`; opt-in `true` for sensitive non-secrets such as `tenant` so they scrub from logs/errors while staying readable to admins), and `member_visible: bool` (defaults `false`, hiding tenant/proxy/URL details from non-admin members).
   - **Install-time options (`install_options[]`):** Per-OS booleans/enums passed at install time (e.g., Windows `start_on_first_boot`). Supports the semantic flag `defer_start: bool`: enabling a `defer_start` option sets `machine_packs.deferred_start = true`, so a stopped or unregistered service displays *"Installed · starts on next boot"* instead of unhealthy until the machine restarts or a health check reports `deferred_cleared = true`.
   - **Per-OS implementation (`os.{windows,linux,mac_os}`):**
     - `mode`: `automatic` | `guided` | `off`
     - `shell`: `powershell` | `sh` | `bash` | `pwsh`
     - Optional `artifact`: `default_source` (`none` | `download` | `upload`), `default_url`, `fallback_filename`, `cache_ttl_hours` (default `24`, with stale-cache fallback on refresh failure), `magic_check` (`auto` | `msi` | `pkg_xar` | `elf_or_script` | `zip` | `tar_gz` | `any_non_html` | `none` — every mode except `none` explicitly rejects HTML/`<!doctype` error pages), `max_bytes` (up to `2 GiB`), optional `sha256_pin`, and `guest_cleanup` (default `true`).
     - Lifecycle hooks: `install` (`timeout_secs` default `1200`, `post_check_wait_secs` default `90`, `needs_artifact`), `uninstall`, `health_check`, and optional **`pre_image_generalize`** (run by `MakeImage` inside `before-base-image` before OS generalization—eliminating vendor logic from `images/custom.rs`).
     - Hybrid `logs` collector spec (§9.5), optional `guided.steps` (≤ 50 Markdown steps, ≤ 4,000 chars each), and Day-2 **`actions[]`** (`slug`, `label`, `description`, `confirm`, `requires_installed`, optional non-secret `params[]`, `recheck_health`, and per-OS scripts).
2. **Pack Profile (`pack_profiles` + `pack_profile_secrets`) — Environment/Tenant Binding:**
   - Bound to one `pack_id` (`ON DELETE RESTRICT`) with globally unique `LOWER(name)` for unambiguous CLI/wizard selection.
   - Stores non-secret `params_json`, per-parameter admin-editable org Markdown help (`help_overrides_json`, generalizing `agent_code_help` without editing upstream pack manifests), per-OS overrides (`os_overrides_json`: `mode`, `artifact_source`, `download_url`, `artifact_id`, `guided_steps`), and individually AEAD-sealed secrets (`SecretBox`, ChaCha20-Poly1305, `AAD = "pack_secret:<profile_id>:<param_key>"`).
   - **Stateless packs:** Packs with zero required parameters (or all defaulted) install directly with `profile_id = NULL` (e.g., Wireshark, Sysmon), avoiding unnecessary profile setup while keeping multi-tenant agents cleanly parameterized by profile.
3. **Machine Pack Installation (`machine_packs` + `machine_pack_steps`) — 1:N Multi-Pack per Machine:**
   - **Why 1:N (`PRIMARY KEY (machine_id, pack_id)`) over 1:1:** Real lab workflows combine multiple managed packages on one VM (for example, an endpoint agent under test + Sysmon + Tailscale, or two EDR agents for conflict testing). A 1:1 model recreates the single-agent bottleneck.
   - **Progressive UI disclosure:** Machines with 0–1 packs render the same clean single status badge as today; machines with 2+ packs show a compact aggregate pill on `MachineCard` (`2 packs · Healthy` or `1 unhealthy`) and expandable per-pack rows on the Machine **Software** tab.
   - **Snapshot & custom-image state:** `snapshot_meta.packs_snapshot_json JSONB` records every pack's `(pack_id, profile_id, state, healthy, deferred_start, version)` at snapshot time. Reverting restores every pack's state, normalizes `installing` → `not_installed`, clears guided ticks for absent packs, treats legacy/untagged `clean` and `before-<slug>` snapshots cleanly, and computes `clean_packs` to drive `RevertDialog`'s *"Reinstall removed packs afterwards"* option. `images.baked_packs_json JSONB` records `[{ pack_id, pack_slug, profile_id, version, ready_for_clones }]` during `MakeImage` and propagates it on clone-from-custom-image and `POST /api/machines/{id}/clone` (fork).
4. **Standalone Runbook Scripts (`runbook_scripts` + `runbook_secrets`):**
   - Admin-authored reusable scripts not tied to install/uninstall lifecycles (network diagnostics, fault injection, service resets, log scraping).
   - Execute on the **exact same `GuestScriptRunner`** with typed `params[]`, sealed `runbook_secrets` (`AAD = "runbook_secret:<script_id>:<param_key>"`), `Scrub`, optional automatic safety snapshot (`before-run-<slug>`), optional structured JSON output via `$LAB_RESULT_FILE`, and optional `$LAB_BUNDLE_DIR` diagnostic zip download.

### 9.2 Authoring & Portability (TOML + Admin UI + Optional `packs_dir` GitOps)

- **Canonical interchange format — TOML (`.pack.toml`, `.runbook.toml`, `schema_version = 1`):** Matches `labd.toml` and `catalog.toml`, avoids YAML implicit type coercion and indentation errors, and TOML literal multi-line strings (`'''...'''`) embed Windows PowerShell backslashes/quotes and POSIX shell scripts verbatim with zero escaping.
- **Three authoring paths:**
  1. **Admin Web UI:** Visual editor for packs, profiles, scripts, health checks, log rules, and guided checklists, with one-click TOML import and export.
  2. **REST & CLI (`labctl pack import|export`, `/api/packs/{import,export}`):** Scriptable authoring and CI validation without host filesystem access.
  3. **Optional `packs_dir` GitOps:** When `packs_dir` is configured in `labd.toml`, `labd` loads `*.pack.toml` and `*.runbook.toml` on startup and on `POST /api/packs/sync` (human admin only), marking rows `source = 'gitops'` (read-only in the UI). Secrets never appear in TOML or Git—they live solely in PostgreSQL `pack_profile_secrets` and `runbook_secrets`.

### 9.3 `GuestScriptRunner`, Secret Safety & Distributed `lab-node` Execution

- **Crate boundary invariant:** `GuestScriptRunner` lives in `labd` and depends **strictly** on `Arc<dyn Provider>` (`exec`, `push_file`, `pull_file`, `snapshot`, `snapshots`). It has zero coupling to `lab-libvirt` or `lab-tart`, operates transparently over ADR-0007's `RemoteProvider` (`lab-node` WS v2), and remains isolated from concurrent internal crate refactoring.
- **Ephemeral `0600` parameter delivery & auto-cleanup trap:**
  1. Pre-creates `$LAB_LOG_DIR` with locked permissions (`0700` owned by the executing guest-agent user on Linux/macOS; `icacls` locked to `SYSTEM` + `Administrators` on Windows) and creates a per-run guest directory: `/var/tmp/testlab-run-<uuid>/` (mode `0700`, owned by the **executing guest-agent user** — `root` via QGA on Linux, or the Tart guest user with passwordless `sudo` on macOS), or `C:\Windows\Temp\testlab-run-<uuid>\` locked via `icacls /inheritance:r /grant:r SYSTEM:(OI)(CI)F Administrators:(OI)(CI)F` **before** pushing any parameter or secret file on Windows.
  2. Pushes `params.json` (`0600`, owned by the executing guest-agent user), `env.sh` or `env.ps1` (`0600`), `script.<sh|ps1>`, and (when `needs_artifact = true`) the staged artifact file into the run directory via credit-controlled `StreamTarget::PushFile`.
  3. Exports a uniform environment contract to every hook, action, and runbook:

     | Variable | Meaning |
     |---|---|
     | `LAB_PARAM_<KEY>` | Bound parameter value (uppercased `key`; secrets delivered only via `0600` env/JSON, never in runner `guest-exec` argv) |
     | `LAB_OPT_<KEY>` | Install-time option value (`true`/`false` or enum string) |
     | `LAB_PARAMS_JSON` | Path to ephemeral `0600` `params.json` |
     | `LAB_ARTIFACT` | Path to staged artifact inside the run directory (when `needs_artifact = true`) |
     | `LAB_LOG_DIR` | Persistent per-pack log dir (`/var/tmp/testlab-packs/<slug>/` or `C:\Windows\Temp\testlab-packs\<slug>\`) |
     | `LAB_RESULT_FILE` | Path where `health_check`, `pre_image_generalize`, or runbooks write structured JSON |
     | `LAB_BUNDLE_DIR` | Ephemeral staging dir where custom `logs.script` or runbooks write files for zip capture |

  4. Wraps script execution in `trap 'rm -rf "$RUN_DIR"' EXIT INT TERM` (POSIX) or `try { ... } finally { Remove-Item -Recurse -Force $RunDir }` (PowerShell), plus a host-issued best-effort cleanup exec if the job times out or is cancelled.
  5. Tees ANSI-stripped, scrubbed hook stdout/stderr into `$LAB_LOG_DIR/<hook>-output.log` (`install-output.log`, `uninstall-output.log`, `action-<slug>-output.log`)—never colliding with vendor installer logs such as `msiexec`'s `install.log`/`uninstall.log`—and streams scrubbed output to the job log.
  6. **Secrecy boundary:** `GuestScriptRunner` eliminates secret exposure at the **runner / `guest-exec` boundary** and avoids shell/MSI quoting injection across all three OSes. End-to-end `ps` / Windows Event 4688 secrecy holds whenever the underlying installer reads secrets from env vars or files (e.g., macOS `ControlUpEdgeDX.json`); vendor CLIs that mandate flag-based secrets (`msiexec DEVREGCODE=...`, `sip-install-v2.sh -d ...`) still receive them in child argv during execution and remain bounded by ephemeral guest execution plus UTF-8/UTF-16LE `Scrub`.
- **Defense-in-depth scrubbing & crypto:**
  - `SecretBox` (ChaCha20-Poly1305, external `0600` 32-byte key file) seals every `kind = "secret"` value individually with purpose-bound AAD (`pack_secret:<profile_id>:<param_key>`, `runbook_secret:<script_id>:<param_key>`).
  - Profile/runbook create and update endpoints reuse the no-echo JSON parser (`parse_body`) so malformed JSON never echoes secret fields in `400` errors.
  - `Scrub` collects all `kind = "secret"` and `scrub = true` values across all profiles on the server, all runbook secrets, and the machine's `guest_password` (minimum length guard `trim().len() >= 3`), redacting job logs, `LabError` messages and hints, structured health JSON strings, `MANIFEST.txt`, and collected log bundle bytes in **both UTF-8 and UTF-16LE**.
  - On `lab-node`, decrypted `params.json` and `env.*` are streamed straight to the guest and **never cached** on the worker node or written to node logs.
- **Safety snapshots:** Before running a pack's `install` hook, `labd` takes `before-<pack_slug>` unless that snapshot already exists (preserving the original pre-install baseline across retries). On providers without live snapshots (e.g., running macOS Tart VMs), `LabError::Unsupported` is logged and skipped cleanly. Audited as `snapshot.create { automatic: true, pack_slug }`.
- **Distributed artifact storage, validation & node delivery:**
  - Pack artifacts live in §6.1's unified `ArtifactStore`: `packs/sha256/<hex>` in **`R2ArtifactStore`** (Phase 3 primary, keeping controller disk at ~1–5 GiB) or `<data_dir>/packs/artifacts/sha256/<hex>` in **`LocalFsArtifactStore`** (air-gapped / single-host LAN fallback), replacing `agent/`, with **ref-counted GC** (deleting/unlinking a content-addressed blob only when zero `pack_artifacts` rows still reference that `sha256`).
  - Downloads reuse shared `SafeDnsResolver` (`ssrf::validate_url_syntax`) untouched, stream to a temporary file, validate magic bytes (`msi`, `pkg_xar`, `elf_or_script`, `zip`, `tar_gz`, `any_non_html` — rejecting HTML/`<!doctype` pages), compute SHA-256, verify optional `sha256_pin`, and promote into `ArtifactStore`. Cached downloads honor `cache_ttl_hours` (default `24`) and fall back to the cached copy with a warning if refresh fails.
  - Admin uploads support direct `PUT` (< 64 MiB) and §6.4's resumable `64 MiB` multipart/chunked upload protocol (`POST|POST(parts)|PATCH|HEAD|POST(complete) /api/packs/uploads/*`, accepting optional `profile_id` for profile artifact overrides, persisted in `upload_sessions` with `purpose = 'pack_artifact'`, `target_kind = 'packs'`, `storage_backend = 'r2' | 'local_fs'`, `part_size_bytes = 64 MiB`, direct R2 presigned multipart primary or `LocalFS` `packs/.staging/` fallback with upfront free-space reservation, dedicated semaphore, up to `2 GiB`).
  - Delivery to guests defaults to credit-controlled `StreamTarget::PushFile` over WS v2 (zero HoL blocking of VNC/RPCs). In Phase 3+, `lab-node` may optionally cache immutable content-addressed pack artifacts (`GET /api/node/artifacts/pack/{sha256}`) in an LRU cache for repeated WAN installs—reusing §8.2's **dual-client SSRF boundary** (`control_client` `302` → `object_client` pinned to `Welcome.artifact_storage_origin` on R2, or `ServeFile` `206` on `LocalFS`, with full-object SHA-256 verification). Decrypted `params.json`/`env.*` are **never** stored in R2 or cached on `lab-node`.
  - **Offline, disconnect & startup recovery:** Actions targeting a machine on an offline node fail fast with `503`. If the node WebSocket drops mid-install, `machine_packs.state` transitions to `failed`, leaving `before-<pack_slug>` intact for one-click revert or retry. On controller startup, `labd` transitions any orphaned `machine_packs.state = 'installing'` rows to `'failed'` (parity with legacy `fail_interrupted_installs`).

### 9.4 Structured Health-Check Contract

Health checks combine a universal exit-code baseline with an optional structured JSON payload:

- **Tier 1 — Exit-code baseline (zero JSON required for simple packs):**
  - `0` → `state = "installed"`, `healthy = true`
  - `1` → `state = "installed"`, `healthy = false` (installed, service stopped or unhealthy)
  - `2` → `state = "degraded"`, `healthy = false` (partial functionality / warning)
  - `3` → `state = "not_installed"`, `healthy = false` (LSB status convention)
  - Any other non-zero exit → check execution error (preserves previous install state, records error detail)
- **Tier 2 — Optional structured JSON (written to `$LAB_RESULT_FILE` preferred; stdout JSON fallback):**
  Writing to `$LAB_RESULT_FILE` avoids PowerShell `#< CLIXML` progress streams and login banners corrupting stdout. Payload is capped at `64 KiB` and `32` check items, and every string field is scrubbed by `Scrub` before persistence:
  ```json
  {
    "state": "installed",
    "healthy": true,
    "version": "2.18.1.411",
    "summary": "ControlUp Edge DX agent and Agent Manager are running.",
    "deferred_cleared": true,
    "details": { "products": [], "services": [] },
    "checks": [
      { "name": "ControlUp Edge DX - SIP Agent", "status": "ok", "detail": "Version 2.18.1.411" },
      { "name": "Service: ControlUp Agent Manager", "status": "ok", "detail": "Running" }
    ]
  }
  ```
- **Settling, `deferred_start` & triggers:**
  - Post-install polls `health_check` every `5s` up to `post_check_wait_secs` (default `90s`) until `state == "installed" && (healthy || deferred_start)`.
  - While `deferred_start == true`, `state == "installed"` with `healthy == false` (or `deferred_cleared == false`) renders as *"Installed · starts on next boot"* rather than unhealthy. Machine `start`/`reboot` or a health check reporting `deferred_cleared = true` clears `deferred_start = false`.
  - Post-uninstall runs `health_check` and requires `state == "not_installed"`.
  - Pack triggers: `health.on_revert` (default `true`, runs after snapshot revert when guest is running) and `health.on_boot` (default `false`, opt-in per pack, throttled 30s after boot). Manual health checks are allowed even when `not_installed` so users can detect manually installed software.

### 9.5 Hybrid Diagnostic & Log Collector

Diagnostic collection composes three optional layers into one hardened Rust staging, transfer, redaction, and zipping pipeline (`3` job steps: *Finding log files* → *Copying logs from the machine* → *Packing the zip*):

1. **Declarative paths/globs (`logs.paths[]`):** Always includes `$LAB_LOG_DIR` automatically. Each entry specifies `root`, `extensions`, `include_rotated` (`*.log.*`), optional `max_depth`, and optional `path_regex`.
   - *Windows:* Opens files with `FileShare::ReadWrite | Delete` so actively locked agent logs are captured cleanly.
   - *Linux:* Walks with `find -xdev` (never crosses filesystems).
   - *macOS:* Enumerates metadata with BSD-safe `stat -f '%m\t%z\t%N'` (never GNU `find -printf`).
2. **Declarative OS-native collectors (`logs.native`):**
   - *Windows Event Log (`windows_event_log`):* Runs `Get-WinEvent` for `providers[]`, `log_name_globs[]`, and `Application`/`MsiInstaller` events matching `msi_match_regex` (`max_events_per_source`, default `2500`), writing UTF-8 text to `output_file`.
   - *Linux systemd (`journald`):* Runs `journalctl -u <unit> --no-pager -o short-iso -n <max_lines_per_unit>` (default `50000`) for each unit matching `unit_patterns[]`.
   - *macOS unified log (`macos_unified_log`):* Runs `/usr/bin/log show --predicate ... --last <window>` capped to `max_bytes`.
3. **Optional custom `collect` script (`logs.script`):** Runs via `GuestScriptRunner` and writes extra diagnostic outputs into `$LAB_BUNDLE_DIR/custom/`.

- **Uniform caps & traversal defenses:**
  - Defaults: `MAX_FILES = 200` (newest by mtime), `TAIL_BYTES = 20 MiB` (tail of oversized files), `MAX_TOTAL = 300 MiB`, `STAGE_TIMEOUT = 10m`.
  - Guest staging refuses symlinks that resolve outside declared `root` directories or anywhere inside `$LAB_BUNDLE_DIR`.
  - `labd` pulls staged files over WS v2 using `StreamTarget::PullFile { max_bytes: TAIL_BYTES }`, normalizes every zip entry path (`zip_name`, rejecting `..` and absolute prefixes, deduplicating collisions), writes `MANIFEST.txt` (machine, pack status, truncated/skipped/failed file counts), scrubs raw bytes in **both UTF-8 and UTF-16LE**, atomically promotes `.zip.part` → `<data_dir>/packs/logs/<machine_id>/<pack_id>/<job_id>.zip` (replacing the previous zip for that `(machine_id, pack_id)`), and removes the guest staging directory in a guaranteed `finally` path.
  - **MCP extraction:** `collect_pack_logs` reuses bounded streaming `extract_logs_zip` (`64 KiB/file`, `256 KiB` total, flagging binary/truncated entries) so AI agents inspect diagnostics without exhausting context windows.

### 9.6 Guided Checklists, Machine Create/Clone & `MakeImage` Integration

- **Guided Markdown checklists:** Setting an OS to `mode = "guided"` (either in the pack or overridden on a profile) displays up to 50 ordered Markdown steps (≤ 4,000 chars each) on the Machine **Software** tab. Ticks persist in `machine_pack_steps (machine_id, pack_id, step_index, done_by, done_at)`. Completing all steps (or clicking *Mark all done*) transitions `machine_packs.state` → `installed` (`healthy = true`) and logs `pack.guided_complete`; unticking transitions back to `not_installed`; switching profiles clears prior ticks.
- **Create & Batch Create (`CreateMachineRequest.packs`):**
  - Accepts an ordered list `packs: Vec<{ pack_id, profile_id?, options? }>`.
  - Validated upfront (pack exists, OS enabled, required params satisfied, artifact available) before queueing.
  - Installs run automatically **after** the `clean` snapshot (keeping `clean` free of post-boot installs) and **before** `netcond::after_boot` (so `offline` or `isolated` VMs still receive their packs first). Install failure logs a warning without failing machine creation.
  - Wizard auto-selects a sole available profile for a chosen pack and detects `base_image.baked_packs` to avoid redundant re-installs.
- **Base image capture (`MakeImage`, ADR-0004) & machine forks:**
  - Inside `before-base-image` (before Windows sysprep or Linux `cloud-init clean`), `MakeImage` runs each installed pack's optional `pre_image_generalize` hook (if defined for the OS). The hook may report `{"ready_for_clones": true}` in `$LAB_RESULT_FILE`.
  - For Windows packs with `deferred_start = true`, `MakeImage` records `ready_for_clones = was_running && deferred_start` and the UI warns if the VM is stopped (booting it for sysprep would start the deferred service).
  - `images.baked_packs_json` persists the captured packs; clones of the custom image inherit those `machine_packs` rows (with a warning if `ready_for_clones == false`), mark them in `clean` snapshot's `packs_snapshot_json` (`clean_packs`), and `POST /api/machines/{id}/clone` copies `machine_packs` metadata (normalizing `installing` → `not_installed`).

### 9.7 RBAC, Token Scopes & Privilege Boundaries

| Actor / Credential | Packs, Profiles & Runbooks (Authoring, TOML Import, Sync, Artifacts, Secret Reveal) | Sanitized Discovery (`GET /api/packs`, `/pack-profiles`, `/runbooks`, `/machines/{id}/packs`) | Curated Execution (Install, Uninstall, Health Check, Logs, Actions, Guided Steps, Runbooks) | Arbitrary Guest Root/SYSTEM Exec (`/guest/exec`) |
|---|---|---|---|---|
| **Admin Human Session** | **Full access** (secret reveal audit-logged as `pack_profile.reveal_secret`) | Full access (sees non-secret params + script bodies) | Full access on any machine | Full access |
| **Member Human Session** | Denied (`403`) | **Sanitized view** (secrets, script bodies & non-`member_visible` params stripped) | Usable machines only (owned or shared; not imported) | Usable machines only |
| **API Token (`lab:read`)** | **Hard-blocked (`403`)** | **Sanitized view** | Denied (`403`) | Denied (`403`) |
| **API Token (`lab:packs`)** | **Hard-blocked (`403`)** | **Sanitized view** | Usable machines matching `machine_prefix` (non-imported) | **Denied (`403`)** |
| **API Token (`lab:guest`)** | **Hard-blocked (`403`)** | Requires `lab:read` | Requires `lab:packs` | Usable machines matching `machine_prefix` |

**Security invariant:** Because all pack/runbook script authoring, TOML import, and `packs_dir` sync are hard-blocked for every Bearer API token, a compromised `lab:packs` automation or MCP token can invoke only admin-approved operations and can never inject arbitrary code or read sealed secrets.

### 9.8 REST API, `labctl` CLI, MCP Tools & Web UI Surface

- **REST API (OpenAPI + `ts-rs`):**
  - *Packs (admin human write, sanitized `lab:read` read):* `GET/POST /api/packs`, `GET/PATCH/DELETE /api/packs/{id}`, `POST /api/packs/import` (TOML), `GET /api/packs/{id}/export` (TOML), `POST /api/packs/sync` (`packs_dir`), `PUT /api/packs/{id}/artifacts/{os}` (< 64 MiB), `POST|POST(parts)|PATCH|HEAD|POST(complete) /api/packs/uploads/*` (resumable fixed `64 MiB` R2 presigned multipart primary or `LocalFS` chunked fallback up to `2 GiB`; accepts optional `profile_id` for profile artifact overrides), `POST /api/packs/{id}/artifacts/{os}/download`.
  - *Profiles (admin human write, sanitized `lab:read` read):* `GET/POST /api/pack-profiles`, `GET/PATCH/DELETE /api/pack-profiles/{id}`, `POST /api/pack-profiles/{id}/secrets/{key}/reveal` (admin human only, audited), `PUT /api/pack-profiles/{id}/artifacts/{os}`, `POST /api/pack-profiles/{id}/artifacts/{os}/download`.
  - *Machine Packs (`lab:read` GET, `lab:packs` POST):* `GET /api/machines/{id}/packs`, `POST /api/machines/{id}/packs/{pack_id}/{install,uninstall,check,logs,guided-step,guided-complete}`, `GET /api/machines/{id}/packs/{pack_id}/logs/{job_id}`, `POST /api/machines/{id}/packs/{pack_id}/actions/{action_slug}`.
  - *Runbooks (admin human write, sanitized `lab:read` read, `lab:packs` run):* `GET/POST /api/runbooks`, `GET/PATCH/DELETE /api/runbooks/{id}`, `POST /api/runbooks/import`, `GET /api/runbooks/{id}/export`, `POST /api/machines/{id}/runbooks/{slug}/run`, `GET /api/machines/{id}/runbooks/bundles/{job_id}`.
- **`labctl` CLI:** `labctl pack {list, inspect, import, export, sync}`, `labctl pack-profile {list, inspect}`, `labctl software {list, install [--profile] [--opt k=v], uninstall, check [--cached], logs [-o], action <pack> <action>}`, `labctl runbook {list, run <machine> <slug> [--param k=v] [-o]}`, and `labctl create --pack <slug[:profile]>`.
- **MCP (`crates/lab-mcp`, `deny_unknown_fields`):**
  - `lab:read`: `list_packs`, `list_pack_profiles`, `list_runbooks`
  - `lab:packs` (all support `wait`, `timeout_secs`, SSE `notifications/progress`, `machine_prefix` enforcement): `install_pack`, `uninstall_pack`, `check_pack_health`, `collect_pack_logs` (bounded zip extraction), `run_pack_action`, `run_runbook`, plus `packs` parameter on `create_machine` and `create_machines`.
- **Web UI (following [`docs/voice.md`](./voice.md)):**
  - *Admin → Software:* Tabs for **Packs** (visual editor + TOML import/export + GitOps badge), **Profiles** (masked secret inputs with audited Reveal/Copy, org help Markdown overrides, artifact download/chunked upload), and **Runbooks**.
  - *Machine → Software tab:* Installed packs with health badges, expandable structured `checks[]`, Day-2 action buttons, Reinstall/Check/Uninstall/Collect logs, Guided checklists, and Runbooks drawer.
  - *Machine Card, Overview, Wizard & RevertDialog:* Progressive 0–1 vs 2+ pack badge, multi-pack selector step in the New Machine wizard, `before-<pack_slug>` quick-revert callout on Snapshots tab, and *"Reinstall removed packs afterwards"* in `RevertDialog`.

### 9.9 ControlUp 100% Feature Parity Mapping

[`docs/examples/controlup-edge-dx.pack.toml`](./examples/controlup-edge-dx.pack.toml) demonstrates complete feature parity with the legacy built-in ControlUp integration using zero vendor Rust code:

| Legacy ControlUp Capability | Generic Replacement in ADR-0008 + Reference Pack |
|---|---|
| `tenant`, `code`, `group`, `proxy`, `proxy_test_ip` + validators | Pack `params[]` with regex `pattern`, `os_only = ["linux"]`, `requires_param = "proxy"`, `kind = "secret"`, `scrub = true`, `member_visible = false` |
| Admin-only audited reveal + `agent_code_help` Markdown | `POST /api/pack-profiles/{id}/secrets/{key}/reveal` + `pack_profiles.help_overrides_json` |
| Windows MSI + `ONLYSTARTONBOOT=1` + exact `PROP="val"` quoting + 90s hang detector (exit `1639`) + MSI exit hints | `os.windows.artifact` (`magic_check = "msi"`, 24h TTL) + `install_options` (`defer_start = true`) + PowerShell `ProcessStartInfo` script |
| Windows Uninstall (Agent Manager first, `1605` ok) + HKLM/service status + Event Logs + Smart-X paths | `os.windows.{uninstall,health_check}` (PS5 `@(...)` safe, `deferred_cleared`, `$LAB_RESULT_FILE`) + `os.windows.logs.{paths,native.windows_event_log}` |
| Linux `sip-install-v2.sh` (`-t/-d/-g/-p/-x`, exit `2`/`3` hints) + systemd/dpkg/rpm + `journalctl` + `images/custom.rs` `device_id` scrubbing | `os.linux.{artifact,install,health_check,uninstall,logs}` + **`os.linux.pre_image_generalize`** (strips `device_id` & caches inside `before-base-image`) |
| macOS `.pkg` (`xar!`) + `0600` `/tmp/ControlUpEdgeDX.json` + `trap` cleanup + BSD `stat` + `pkgutil`/`launchctl` | `os.mac_os.artifact` (`pkg_xar`) + `osascript -l JavaScript` (`NSProcessInfo.environment`, zero `ps` leak) + `trap EXIT` + runner BSD `stat` + `os.mac_os.{health_check,uninstall,logs}` |
| `before-agent` snapshot + `clean_has_agent` + Guided checklists + `lab:agent` MCP tools | Automatic `before-controlup-edge-dx` snapshot + `snapshot_meta.packs_snapshot_json` (`clean_packs`) + `guided.steps` + `lab:packs` MCP tools + bonus `restart` & `toggle-debug-logging` actions |

---

## 10. Phased Implementation Roadmap & CI Strategy

Each phase lands cleanly with green tests and zero big-bang breakage:

### Phase 0 — Core Decoupling & Pure-Utility Extraction
- Move `stats::cpu_pct`, `agent::AGENT_HINT`, `xml::esc`, and `encode_rgb8_png` (gated behind `lab-core` `features = ["png"]` so `labctl`/`lab-mcp`/`lab-guac` skip `flate2`/`crc32fast`) from `lab-libvirt` into `lab-core`; extract pure doctor report/parse types into `lab-core::doctor`.
- Move `SafeDnsResolver` (`crates/labd/src/ssrf.rs`) into `lab-node` (or a shared helper module) so both `labd` and `lab-node`'s `object_client` use it.
- Replace `df -k` in `crates/lab-tart/src/node/metrics.rs` with workspace `rustix::fs::statvfs`.
- Delete `KeySender` (`crates/labd/src/images/golden.rs:130-139`) and switch golden builds to `Provider::send_key`.
- Make `images.sha256` mandatory (fix `crates/labd/src/images/custom.rs:511`).
- Extract `crates/lab-node` from `crates/lab-tart` with Protocol v2 (`Hello`/`Welcome` including `artifact_storage_origin`, `NodeCapabilities`, `RpcProgress`/`RpcLog`/`RpcCancel`, zero-copy `bytes::Bytes` binary frames, `backon` reconnect backoff, `rustls-pki-types` `--ca-cert` loading, priority control lane + per-stream credits, decoupled `sample_capacity()`, node-side `LIVENESS_TIMEOUT` watchdog, `PullFile { max_bytes }`, SSRF-safe `StreamTarget::Console`, `TcpBridge`, generic `RemoteProvider` + `NodeClient`).

### Phase 1 — PostgreSQL Migration, `NodeRegistry` & Generic Pack Engine (`ADR-0008` Core)
- Migrate `crates/labd/src/db/` + remaining query/test files and consolidated `migrations/0001_initial.sql` to PostgreSQL (`sqlx 0.9` `PgPool` with `postgres` + `tls-rustls-aws-lc-rs`), adopting ADR-0008's generic pack/runbook schema (`software_packs`, `pack_profiles`, `pack_artifacts`, `pack_profile_secrets`, `machine_packs`, `machine_pack_steps`, `runbook_scripts`, `runbook_secrets`, `images.baked_packs_json`, `snapshot_meta.packs_snapshot_json`) directly alongside `nodes`, `node_join_tokens`, `upload_sessions` (with `storage_backend`, `object_key`, `r2_upload_id`, `part_size_bytes`), `user_sessions`, `user_invites`, `user_totp_recovery_codes`, `users.{password_hash, totp_secret_sealed, totp_last_step, disabled_at}`, `machines.node_id`, `jobs.progress DOUBLE PRECISION`, `RecordingRow.capped` → `bool`, standalone `CREATE UNIQUE INDEX ... (LOWER(...))`, startup `PgAdvisoryLock` + keepalive self-fence loop + `tokio_util::task::TaskTracker` graceful drain, `upsert_user` advisory xact lock, pagination `REPEATABLE READ READ ONLY`, and PG SQLSTATEs in `is_db_busy`.
- Implement `just test-db` ephemeral Postgres test harness + `#[sqlx::test]` per-test DBs (greenfield Postgres cutover; no SQLite import shim).
- Replace `crates/labd/src/agent/*` and hardcoded ControlUp logic in `images/custom.rs` with `GuestScriptRunner` (ephemeral `0600`/`icacls` param delivery, `trap`/`try..finally` cleanup, two-tier structured health checks, hybrid 3-layer log collector, `pre_image_generalize` hook, UTF-8/UTF-16LE `Scrub`, `before-<pack_slug>` snapshots, startup `installing -> failed` recovery) strictly above `Arc<dyn Provider>`.
- Replace `Registry` + `tart_hub` + `provider_for` (~25 call sites) with `NodeRegistry` + `node_for`.
- Update `reconciler.rs`, `lifecycle/sweep.rs`, and mutating job error paths (`Create`, `Delete`, `Clone`, `MakeImage`, `Archive`, `Restore`, `BuildGolden`) to key by `(NodeId, backend_ref)` and enforce §3.2's disconnect recovery invariants.

### Phase 2 — Unified `lab-node` (KVM + Tart), Scheduling, Consoles & Netcond
- Build separate `lab-node-bin` (binary `lab-node`) wrapping `LibvirtProvider` on Linux (gated on `Welcome.labd_instance_id`) and local `TartProvider` on macOS (dropping old `lab-tart-node` bin from `lab-tart`), keeping `lab-node` (lib) and `lab-node-bin` structurally separate so feature unification never leaks `lab-libvirt`/`virt` into `labd`.
- Drop `lab-libvirt` dependency from `labd`; ship pure-controller `labd`.
- Implement atomic `scheduler.rs` (filtering, node-pinned `isolated` groups, cached-image affinity, batch spreading, same-node clone pinning) and draining/offline semantics.
- Refactor `api/console/{mod,tunnel}.rs` to bind `TcpBridge` lazily in `connect_guacd()` for VNC/RDP/SSH; move `guacd` off `network_mode: host`.
- Move `CAP_NET_ADMIN` probe to worker nodes and scope `netcond::peers()` to `m.node_id`.

### Phase 3 — First-Class Cloudflare R2 (`ArtifactStore`), `LocalFS` Fallback, `SeedSpec` & Cross-Node Archives
- Replace raw paths in `CreateSpec` with `ImageRef` + `SeedSpec` (node-local ISO generation, `0640` perms; run time-boxed `hadris-iso` boot spike on Windows PE + Ubuntu cloud-init before dropping `xorriso` on KVM `lab-node`).
- Implement `ArtifactStore` on `labd` with **first-class Cloudflare R2 (`R2ArtifactStore`)** via `object_store >= 0.14.2` (`default-features = false, features = ["aws"]`, on `labd` ONLY): `302` 15-min presigned `GET` (with HTTP `Range`), direct R2 multipart uploads for goldens, archives, ISOs, and pack artifacts (`packs/sha256/<hex>` via `/api/packs/uploads/*`, fixed `part_size_bytes = 64 MiB` satisfying R2 `10048`, 15-min presigned `UploadPart` URLs, `UNSIGNED-PAYLOAD` + `HeadObject.size` + downloader stream SHA-256 verification, ref-counted pack artifact GC, 1-day `AbortIncompleteMultipartUpload` lifecycle + `upload_sessions` TTL reaper calling `abort_multipart()`, R2 CORS with `ExposeHeaders: ["ETag"]` for browser ISO and pack uploads).
- Wire `lab-node`'s **dual-client SSRF boundary** (`control_client` with `redirect::Policy::none()` + `object_client` with zero auth headers, `redirect::Policy::none()`, HTTPS-only, shared `SafeDnsResolver`, pinned to `Welcome.artifact_storage_origin`, plus explicit `--allow-storage-origin` for LAN MinIO/Garage) and `backon` transfer retries.
- Retain optional **`LocalFS` fallback (`LocalFsArtifactStore`)** for air-gapped / single-host LAN installs: `tower-http/fs` (`ServeFile::try_call`) for `Range` GETs, `local_artifact_dir` fast-path (`rustix::fs::ioctl_ficlone` + `copy_sparse` / same-UID-mount hardlink, symlinks forbidden), local 4-endpoint ≤ 64 MiB chunked `/api/node/artifacts/uploads/*`, `/api/images/uploads/*`, and `/api/packs/uploads/*` (`packs/.staging/`, up to `2 GiB`) on dedicated semaphores with upfront in-flight byte reservations, per-target `.staging/` dirs, `mountinfo` guards, and startup + TTL `.part` GC.
- Wire single-flight node cache (`Weak<Mutex>`) + safe eviction, optional node-side LRU pack artifact cache (`GET /api/node/artifacts/pack/{sha256}` using `object_client` / `ServeFile`), `POST /api/nodes/{id}/cache/warm`, distributed `MakeImage` (running per-pack `pre_image_generalize` inside `before-base-image`) + catalog builds, and cross-node archive/restore using `tar >= 0.4.45` (`spawn_blocking`, uncompressed `.tar` over `qemu-img -c` disks + NVRAM + `swtpm` + XML, stream-extract/temp-space preflight, `remove_exported` archive preservation, `Restoring` state, and OVMF path rewrite).

### Phase 4 — Onboarding DX, Built-in Invite Auth, Bundled Caddy & Software/MCP/UI Polish *(Orthogonal Auth/Ingress Track)*
- Implement `POST /api/node/join` (RFC 3339 `$now` + FK-safe transaction order), `lab-node join` + node-scoped `doctor` (sharing `lab-core::doctor`, zero `labctl` dep) + `service install` (systemd / `io.testlab.node.plist` LaunchAgent) + signature-verified `upgrade` (`minisign-verify 0.3` + embedded public key + `semver` anti-downgrade + same-dir atomic rename or `self-replace`), remove `[tart]` TOML config keys, and add `labctl login`, `labctl node`, `labctl pack`, `labctl software`, and `labctl runbook` (`rpassword`, or `dialoguer` + `indicatif` gated on `IsTerminal`).
- Ship built-in invite-only `local` auth (`argon2 0.6`, `cookie 0.18`, custom RFC 6238 TOTP on `aws-lc-rs` + `data-encoding` + client-side SvelteKit QR SVG, fragment/form bootstrap & invite tokens, recovery codes/replay protection/lockout, password/TOTP reset, user disable/offboarding, active console/SSE teardown on session revocation, `AuthMethod::LocalSession` rejection on `/mcp`, `ipnet` `trusted_proxies` + rightmost-untrusted XFF + `CF-Connecting-IP` stripping, `Origin` check fallback when `public_origin` is unset) as the primary default, keeping `cloudflare_access` as an optional adapter.
- Ship `deploy/compose.yaml` (`labd` + `postgres:17-alpine` + `guacd` via `network_mode: service:labd` + bundled `caddy` auto-TLS, with `--profile cloudflared` optional), `labd init` wizard, optional `packs_dir` GitOps sync, and CI-published signed release binaries + OCI image.
- Add SvelteKit Nodes, Invites, and **Software** (Packs/Profiles/Runbooks, Machine Software tab, multi-pack wizard step, `RevertDialog` pack reinstall, direct R2 browser ISO & pack artifact upload) UI and clean multi-node + `lab:packs` MCP tools (`list_nodes`, `list_packs`, `list_pack_profiles`, `list_runbooks`, `install_pack`, `uninstall_pack`, `check_pack_health`, `collect_pack_logs`, `run_pack_action`, `run_runbook`, optional `node_id` & `packs`, per-node capacity/network schemas).

### Phase 5 — Generic OIDC & Optional Multi-Region / Fleet Polish
- Add generic OIDC + PKCE human auth adapter (`openidconnect` with `default-features = false` + custom `reqwest 0.13` adapter) behind `IdentityResolver` (Authentik, Keycloak, Entra ID, Okta, Google).
- Optional multi-region R2/S3 bucket routing, per-region cache pre-warming policies, and fleet operations polish.

### CI Anti-Bit-Rot Strategy
- **Multi-node loopback-WS integration suite:** Spawn real `labd` (against ephemeral Postgres) + **2+ fake/real `lab-node` processes over loopback WebSocket** in CI covering: concurrent placement serialization, batch spread across 2 nodes, node-pinned isolated groups, lazy `TcpBridge` VNC/RDP/SSH console relay, cold image pull with single-flight dedupe (both presigned R2/S3-mock `302` + `object_client` SSRF/origin-pinning and `LocalFS` `Range` fallback), 64 MiB multipart/chunked upload resume after mid-transfer disconnect, `RpcCancel`, node offline/reconnect reconciliation, ADR-0003 `Foreign` domain refusal, and `GuestScriptRunner` pack install/health/hybrid-log-scrubbing (UTF-8 + UTF-16LE)/`pre_image_generalize`/runbook execution plus TOML validation of [`docs/examples/controlup-edge-dx.pack.toml`](./examples/controlup-edge-dx.pack.toml).
- **Dependency & zero-vendor-code boundary checks:** CI asserts `cargo tree -p labd` contains zero `lab-libvirt` or `virt` crates, `cargo tree -p lab-node-bin` contains zero `labctl` or `object_store` crates, `cargo tree -p labctl` contains zero `object_store` crates, verifies zero ControlUp vendor identifiers in `crates/` (outside test fixtures), and retains the default release no-fake-backdoor check.
