# Architecture

Testlab is a self-hosted portal for creating, snapshotting, and managing Windows and Linux test VMs on a single KVM/libvirt host, reached over Tailscale.

## System Overview

Testlab deploys as one Rust binary (`labd`) on the host alongside `libvirtd`/QEMU and a local `guacd` container for browser consoles:

```text
Tailnet browser / labctl
        │  HTTPS (Tailscale Serve / Caddy)
        ▼
┌──────────────────────────────────────────────────────────┐
│ labd (single Rust binary)                                │
│  ├─ /api/*     Axum JSON API, SSE events, WS console     │
│  ├─ /docs/*    Embedded Astro Starlight docs             │
│  ├─ /*         Embedded SvelteKit SPA                    │
│  ├─ SQLite     State, jobs, audit log (WAL mode)         │
│  └─ SecretBox  ChaCha20-Poly1305 key file (/etc/labd/key)│
└───────────┬───────────────────────┬──────────────────────┘
            │ libvirt + QGA + tc    │ Guacamole protocol
            ▼                       ▼
     libvirtd / QEMU             guacd container
     (linked-clone VMs)          (VNC / RDP / SSH)
```

There is no Node runtime in production and no separate database server. Both the SvelteKit UI (`web/build`) and the Starlight documentation site (`docs-site/dist`) are embedded into `labd` at release build time.

## Workspace Crate Map

The Rust workspace contains five crates under `crates/`:

```text
              lab-core (domain types, Provider trait, API schemas)
             ╱     │     ╲
            ╱      │      ╲
     lab-guac  lab-libvirt  labctl
            ╲      │
             ╲     │
              labd (daemon, HTTP API, DB, jobs, embedded UI/docs)
```

| Crate | Role | Key dependencies |
|---|---|---|
| `lab-core` | Leaf contract crate: domain models, API request/response types, `LabError`, `Provider` trait, `utoipa::ToSchema`, and `ts-rs` TypeScript exports | `serde`, `uuid`, `time`, `utoipa`, `ts-rs`, `thiserror` |
| `lab-guac` | Guacamole client: maps `ConsoleEndpoint` to `guacd` parameters, runs the `guacd` TCP handshake, and relays instructions to/from WebSockets | `lab-core`, `tokio` |
| `lab-libvirt` | KVM/libvirt backend implementing `Provider` over `qemu:///system`: domain XML generation, qcow2 linked clones, UEFI NVRAM, snapshots, QEMU Guest Agent exec/file transfer, ownership guards, and NIC/nwfilter control | `lab-core`, `virt`, `tokio`, `roxmltree` |
| `labd` | HTTP daemon: Axum routes, Tailscale `whois` auth, SQLite persistence (`sqlx`), durable `JobManager`, reconciler, lifecycle sweep, image catalog/builds, ControlUp agent orchestration, network shaping, SSE bus, and embedded web/docs serving. Also builds `labd-e2e` behind `--features e2e` for browser tests | `lab-core`, `lab-guac`, `lab-libvirt`, `axum`, `sqlx`, `rust-embed` |
| `labctl` | CLI client for `labd`'s HTTP API, table renderer, guided storage migration, and `labctl doctor` host readiness checks | `lab-core`, `clap`, `reqwest` |

### Boundary Rules

- **`lab-core` owns shared contracts.** Domain models, wire payloads, errors, and the `Provider` trait live in `lab-core` so `labd`, `labctl`, and backends share zero HTTP, SQLite, or hypervisor dependencies.
- **Adapters stay isolated.** `lab-libvirt` and `lab-guac` depend only on `lab-core`, never on `labd` or each other.
- **Daemon talks to backends via `Provider`.** `labd` dispatches machine, snapshot, guest-agent, and network operations through `Provider` implementations (`LibvirtProvider` in production; fake providers in tests and E2E mode).
- **Production binaries exclude test/E2E fakes.** E2E fake mode (`labd-e2e`, synthetic identities, `/__test/reset`) is gated behind `--features e2e`. CI verifies that no fake-mode markers exist in the default `labd` binary.
- **`labctl` is an HTTP client.** All portal mutations go through `labd`'s `/api/*` endpoints; only `doctor` probes and offline storage migration touch the local host directly.

## Request, Auth, and Event Walkthrough

1. **Identity (`crates/labd/src/auth.rs`).** Every `/api/*` request resolves the caller's client IP (from the TCP peer, or `X-Forwarded-For` when the peer is a configured trusted proxy such as `tailscale serve` or Caddy on loopback) and queries `tailscaled`'s LocalAPI `whois` endpoint over its Unix socket (cached briefly in memory). `Tailscale-User-*` headers are ignored so local processes cannot spoof identities.
2. **User provisioning & RBAC.** Unknown tailnet logins are upserted automatically on first request. The very first user becomes an admin; everyone else is a member. All users can view every machine; owners, admins, and (when a machine is marked `shared`) other members can operate a machine (open console, start/stop/restart, take snapshots). Destructive and ownership actions (delete, revert/delete snapshot, rename, edit notes, toggle sharing) stay restricted to the owner and admins.
3. **Admission & quotas.** Creating or starting machines checks per-user quotas (vCPU and RAM count running machines; disk counts all machines; admins are exempt) and host RAM admission control (applies to everyone).
4. **Typed API & errors.** Every non-2xx API response serializes as `lab_core::ApiError` (with `503 db_busy` handling on SQLite lock contention). The OpenAPI schema is served at `/api/openapi.json` via `utoipa`, and `ts-rs` exports matching TypeScript types into `web/src/lib/api/types/`.
5. **Live updates.** State transitions, job progress, and machine updates publish to an in-process `EventBus` (`tokio::sync::broadcast`) streamed to browsers via Server-Sent Events at `GET /api/events`.

## Machine, Snapshot, Console, and Network Lifecycles

### Machine Provisioning and Ownership

- **Single and batch creation.** `POST /api/machines` and `POST /api/machines/batch` (2–10 machines with upfront combined quota/RAM checks) persist machine rows and enqueue durable create jobs. Batch jobs acquire a per-batch semaphore (`max(1, job_workers / 2)`) before the global worker pool so one batch cannot starve other jobs.
- **Disk and firmware layout.** `LibvirtProvider::create` runs blocking libvirt calls on `tokio::task::spawn_blocking`. Each machine gets a directory under `<data_dir>/machines/<domain>/` containing `disk0.qcow2` (a qcow2 linked clone backed by its golden image, or a blank sparse disk), `VARS.qcow2` (a per-machine qcow2 copy of the host OVMF NVRAM template), and a cloud-init or Windows unattend seed ISO.
- **Multi-instance isolation.** Each `labd` generates a persistent instance UUID (`labd_instance` table) and stamps every domain it defines with `<testlab:machine instance="..."/>`. `lab_libvirt::guard` classifies host domains into four classes:
  - `Ours` — matches this instance's UUID; full read/use/destroy access.
  - `Legacy` — Testlab metadata without an instance ID; read-only until claimed by the reconciler (only if this database originally created the row).
  - `Unmanaged` — pre-existing host VMs; ignored unless `import_existing_vms = true`, and never deleted.
  - `Foreign` — stamped by another `labd` instance; hidden from listings and refused on every operation.
- **Reconciler (`crates/labd/src/reconciler.rs`).** Runs on a timer and after job completion. It is strictly read-only toward backends (apart from claiming this instance's own legacy domains), refreshing state, IP addresses, and disk usage, reaping orphaned jobs, and removing adopted rows whose underlying VM disappeared.

### Snapshots

- Testlab-created machines store UEFI NVRAM in qcow2 format (`VARS.qcow2`), enabling libvirt **internal snapshots** (`virDomainSnapshotCreateXML`) even for running Windows VMs with UEFI, Secure Boot, SMM, and TPM 2.0. Memory state and NVRAM are captured atomically in one file, and reverts work across running/stopped transitions.
- Imported VMs with raw NVRAM fall back to external overlay snapshots stored under `<machines_dir>/<domain>/snapshots/`.

### Browser Consoles

1. `POST /api/machines/{id}/console` authorizes the caller, queries the provider for a `ConsoleEndpoint`, and issues a single-use 256-bit token stored in memory (`ConsoleTickets`, 60-second TTL, capped map size).
2. The browser upgrades `GET /api/console/ws` with that token. `labd` redeems (and immediately consumes) the ticket, opens a session to `guacd` through `lab-guac`, and relays Guacamole instructions bidirectionally over the WebSocket.
3. Active console sessions mark the machine active so idle auto-stop never interrupts an open console.

### Network Conditions

Each machine has a persisted `NetworkCondition` applied after initial setup and re-applied across starts, restarts, reverts, restores, and tap changes:

| Mode | Implementation | Host requirement |
|---|---|---|
| `normal` | Default libvirt NAT network | libvirt |
| `offline` | `<link state='down'/>` on live and persistent domain XML | libvirt |
| `isolated` | libvirt Ethernet `nwfilter` (`testlab-isolated-v1`) permitting only ARP, host DHCP, and frames to/from group peer MACs | libvirt |
| `slow` | Host-side `tc` (`netem` delay/jitter/loss + `tbf` rate + ingress `police`) on the running domain's tap (`vnet*`/`tap*`) | `CAP_NET_ADMIN` on `labd` |

Console traffic flows through libvirt/host VNC rather than the guest network, so consoles remain usable while a machine is `offline` or `isolated`.

### Expiry and Idle Auto-Stop

A background sweep (`crates/labd/src/lifecycle.rs`) manages only `Ours` machines that have no active job:

- **Expiry:** Logs `machine.expiry_warning` 24 hours before `expires_at` and deletes expired machines through normal delete jobs once monotonic grace periods pass (protecting against wall-clock jumps and restarts). Admins can switch automatic deletion off globally (`expiry_enabled`). Archived machines are never auto-deleted.
- **Idle auto-stop:** Stops running machines that have seen no API mutations, open consoles, or jobs for `idle_stop_hours` (counted only after `labd` startup, skipped when `keep_running` is set).

## Image Lifecycle

1. **Catalog & downloads (`crates/labd/src/catalog.rs`, `crates/labd/src/images/`).** Available OS templates are defined in `labd`'s embedded catalog. Installer ISOs download into `library_dir` (or are registered in place without copying); ready-made cloud images download into `data_dir`.
2. **Catalog golden builds.** An unattended build job launches a temporary VM from the catalog ISO with an answer file or cloud-init seed, waits for OS setup and generalization to complete, and promotes the resulting read-only `.qcow2` into `<data_dir>/images/golden/`.
3. **Custom base images from machines (`crates/labd/src/images/custom.rs`).** Turning a configured Windows machine into a reusable base image runs a `MakeImage` job:
   1. Takes an internal `before-base-image` safety snapshot (including memory if running).
   2. Ensures the guest agent is reachable, stages the generalization unattend/bootstrap files, removes per-user Store packages that block generalization, and runs `sysprep /generalize /oobe /shutdown /mode:vm`.
   3. Flattens the shut-down disk into an independent `<data_dir>/images/golden/custom-<id>.qcow2` via `qemu-img convert`.
   4. Reverts to and deletes the `before-base-image` snapshot so the source machine returns to its prior state without rebooting an `ONLYSTARTONBOOT` agent.
   Base images cannot be deleted while any linked-clone machine references them.

## ControlUp Agent Lifecycle

- **Agent profiles (`crates/labd/src/agent/`).** Admins configure per-tenant profiles containing the tenant hostname, optional device group and proxy, installer source (auto-downloaded from ControlUp with daily freshness checks and SHA-256 verification, or admin-uploaded), and an encrypted registration code.
- **Secrets at rest (`crates/labd/src/secrets.rs`).** Registration codes and guest passwords are sealed with ChaCha20-Poly1305 (`v1:<base64(nonce || ciphertext)>`) under a 32-byte key stored outside SQLite (`/etc/labd/key`, mode `0600`), bound to row/purpose associated data. Known secret values are scrubbed (`<redacted>`) from job logs and collected diagnostics.
- **Install, uninstall, status, and logs:**
  - *Automatic* (Windows `.msi` and Linux `sip-install-v2.sh`): takes a `before-agent` safety snapshot (kept if already present), copies the installer into the guest over the QEMU Guest Agent, executes the silent install (validating `msiexec` flags and detecting usage-dialog hangs on Windows; supporting `ONLYSTARTONBOOT=1` for base-image machines), and verifies services/registry.
  - *Guided* (OSes without an automated installer): presents an admin-authored Markdown checklist on the machine page and marks the agent installed once all steps are checked off.
  - *Log collection*: gathers scrubbed agent logs (plus Windows Event Logs) into a bounded zip archive downloadable via the API.

## Storage and SQLite Persistence

### Host Storage Layout

`labd.toml` configures three storage roles:

| Role | Setting | Contents | Media expectation |
|---|---|---|---|
| Data | `data_dir` | Active VM disks, golden images, seed ISOs, build scratch, SQLite DB, agent installers | Fast local SSD/NVMe |
| Library | `library_dir` | Downloaded installer ISOs | Local or removable drive |
| Archive | `archive_dir` | Archived machines and golden-image backups | Local or removable drive |

- **Removable mount guard (`crates/labd/src/storage/`).** When `library_mount` or `archive_mount` is configured, `labd` verifies `/proc/self/mountinfo` (falling back to device-ID comparison) and writability before every operation, refusing to write into an unmounted directory. Under systemd (`ProtectSystem=strict`), `deploy/install.sh` generates `ReadWritePaths=` drop-in entries for all configured locations.
- **Free-space preflight.** Before starting builds, clones, downloads, archives, or restores, `labd` checks free space on the target filesystem with a 2 GiB safety margin and returns `409 Conflict` if space is insufficient.

### SQLite and Durable Jobs

- **SQLite configuration (`crates/labd/src/db.rs`).** `labd` uses `sqlx` with runtime-checked queries (no compile-time `DATABASE_URL` required), embedded migrations in `crates/labd/migrations/`, and a connection pool of up to 8 connections configured with:
  - `journal_mode = WAL` so readers never block writers;
  - `synchronous = NORMAL` so commits append to the WAL without per-commit `fsync` stalls when sharing disk I/O with VM builds (only checkpoints `fsync`);
  - `foreign_keys = ON`;
  - `busy_timeout = 30s`.
- **Durable jobs (`crates/labd/src/jobs.rs`).** Long-running operations (create, start/stop/reboot, delete, snapshot, archive/restore, image download/build/make-image, agent install/uninstall/logs) persist rows in `jobs` and `job_logs` (capped per job), run on Tokio tasks bounded by a `job_workers` semaphore, support cooperative cancellation via `CancellationToken`, and broadcast progress updates on `EventBus`. Only one active job is permitted per machine at a time.

## Embedded Web UI and Docs Serving

`labd`'s root Axum router (`crates/labd/src/lib.rs`) mounts three surfaces on one listener:

- `/api/*` — JSON API, SSE stream, OpenAPI document, and WebSocket console relay.
- `/docs` and `/docs/*` (`crates/labd/src/docs.rs`) — Astro Starlight documentation built into `docs-site/dist`, served with canonical trailing-slash redirects and Starlight's `404.html`.
- `/*` fallback (`crates/labd/src/spa.rs`) — SvelteKit static SPA built into `web/build`; paths without a file extension fall back to `index.html` for client-side routing, while missing asset paths return `404`.

Both `spa.rs` and `docs.rs` use `rust-embed` with `#[allow_missing = true]`: release builds embed the static files inside the `labd` binary, while debug builds read directly from disk for rapid local iteration. Content-hashed assets (`_app/immutable/*` and `_astro/*`) are served with `Cache-Control: public, max-age=31536000, immutable`; HTML pages and manifests use `Cache-Control: no-cache` paired with SHA-256 ETags.

## Frontend (`web/`) and Docs (`docs-site/`)

### SvelteKit Static SPA (`web/`)

The portal UI is a Svelte 5 (runes mode enforced for all app source) + SvelteKit 3 static SPA configured in `web/vite.config.ts` (`@sveltejs/adapter-static` with `fallback: 'index.html'`), using Node package `#lib/*` subpath imports and bundled `@fontsource-variable/*` fonts so nothing loads from external CDNs. In development (`npm run dev`), Vite proxies `/api` (including WebSocket console upgrades) to a local `labd`.

Source modules under `web/src/` follow a strict layering boundary:

| Layer | Path | Responsibility |
|---|---|---|
| API & contracts | `src/lib/api/` | Typed HTTP client (`request<TRes, TReq>`, `requestText`, `agentApi`, `LabApiError`), error formatting (`errors.ts`), and `ts-rs` generated types in `src/lib/api/types/` (regenerated from `lab-core` via `just gen-types`) |
| Reactive data & actions | `src/lib/data/` | TanStack Query v6 (`queries.svelte.ts`) for server state, mutation/action helpers (`actions.ts`, `agent-actions.ts`, `image-actions.ts`, `team-actions.ts`), SSE live event reducer (`live.svelte.ts`, `apply-event.ts`), and `.svelte.ts` runes stores (`jobs.svelte.ts`, `toasts.svelte.ts`, `tour.svelte.ts`) |
| Pure domain logic | `src/lib/domain/` | Side-effect-free helpers for capacity/quota math, status/lifecycle wording, image/catalog state, agent profiles, route aliases, audit descriptions, and sanitized help Markdown |
| UI primitives & feature widgets | `src/lib/ui/`, `src/lib/{shell,machines,images,host,console}/` | Accessible `bits-ui` dialogs/menus/switches styled with design tokens in `src/app.css` and component styles in `src/lib/ui/testlab.css`, plus shared feature widgets (console client using `guacamole-common-js`, capacity strip, network picker, storage/lifecycle panels) |
| Routes & colocated views | `src/routes/(app)/`, `src/routes/(console)/` | Page routes and route-colocated subcomponents (machine list, detail, wizard steps, images, agent profiles, team/capacity, help, catch-all not-found/alias route, and full-screen browser console) |

### Documentation Site (`docs-site/`)

User and admin documentation is an Astro 7 + Starlight static site built into `docs-site/dist` and embedded under `/docs/`. It bundles the same `@fontsource-variable/*` fonts for offline use, generates offline search indexes, and verifies internal links during build (`scripts/check-links.mjs`).

### Frontend and Docs Quality Gates

All gates are run locally via `./ci.sh` or `just` (`just web-ci`, `just docs-ci`, `just ci-all`):

- **Formatting:** Prettier 3 with tab indentation (`npm run format:check` in `web/` and `docs-site/`).
- **Linting:** ESLint 10 flat config (`typescript-eslint` type-checked rules + `eslint-plugin-svelte`, `--max-warnings 0`).
- **Typechecking:** `svelte-check --fail-on-warnings` against `web/tsconfig.json` (`strict` + `noUncheckedIndexedAccess` + `noImplicitOverride` + `noFallthroughCasesInSwitch`).
- **Unit tests:** Vitest (`npm test`) covering `src/lib/domain/`, `src/lib/api/`, `src/lib/console/`, and `.svelte.ts` runes stores in Node.
- **Browser E2E, accessibility, and visual regression:** Playwright (`web/e2e/`) running Chromium against `labd-e2e` (fake hypervisor/images, real SQLite/API/jobs/SSE, all external requests blocked), `@axe-core/playwright` WCAG 2.0/2.1 A/AA checks across desktop/phone and dark/light themes, layout overflow assertions, and zero-tolerance `x86_64` visual goldens.
