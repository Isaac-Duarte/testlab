# ADR-0008: Generic Software Packs, Runbook Scripts, Structured Health Checks, and Hybrid Log Collection

**Status:** Proposed (extends [ADR-0002](0002-product-decisions.md), [ADR-0004](0004-base-images-from-machines.md), [ADR-0006](0006-cloudflare-access-and-remote-mcp.md), and [ADR-0007](0007-distributed-nodes-and-postgres.md)).

**Companion design:** [`docs/DISTRIBUTED-DESIGN.md`](../DISTRIBUTED-DESIGN.md) (§4.1, §8, §9, §10) · **Reference pack:** [`docs/examples/controlup-edge-dx.pack.toml`](../examples/controlup-edge-dx.pack.toml)

## Context

Testlab was originally built to test ControlUp's Edge DX endpoint agent across Windows, Linux, and macOS VMs. That history left vendor-specific assumptions embedded across every layer of the stack:

1. **Vendor-shaped schemas and domain types:** `crates/lab-core/src/agent.rs` and SQLite migrations `0004_agent.sql`, `0007_custom_images.sql`, and `0011_agent_first_boot_and_idle_hours.sql` hardcode ControlUp columns (`tenant`, `code_sealed`, `device_group`, `proxy`, `proxy_test_ip`, `start_on_boot`, `agent_first_boot`) and assume at most one agent per machine (`1:1`).
2. **Hardcoded vendor orchestration in Rust:** `crates/labd/src/agent/{mod,installer,windows,linux,macos/*,logs}.rs` embeds ControlUp download URLs, `msiexec` `ONLYSTARTONBOOT=1` handling, `sip-install-v2.sh` option validators, `/tmp/ControlUpEdgeDX.json` staging, `ControlUp*`/`avacee` registry/systemd/`pkgutil` status probes, Agent Manager-first uninstall ordering, and ControlUp/Smart-X log paths. Even `crates/labd/src/images/custom.rs` (`linux_generalize_script`) hardcodes ControlUp Linux `device_id` scrubbing.
3. **All-or-nothing gap for other workloads:** Installing, checking, collecting logs from, or running diagnostics on any other endpoint agent (CrowdStrike, Datadog, Wazuh, Tailscale, Sysmon) or internal test tool falls back to raw `guest_exec`, which requires `lab:guest` arbitrary root/SYSTEM access and loses sealed parameters, safety snapshots, status badges, structured log bundles, and guided checklists.

At the same time, the existing agent workflow delivers high-value ergonomic and security conveniences that users rely on daily: AEAD-sealed credentials with audited admin-only reveal, UTF-8/UTF-16LE secret scrubbing, 24-hour cached installer downloads with magic-byte/SSRF checks, automatic `before-*` safety snapshots, `MakeImage` deferred-start and generalization awareness, Windows `msiexec` hang detection, bounded log zips with Event Log/`journalctl`/BSD `stat` collection, guided Markdown checklists, and least-privilege MCP/CLI token scoping.

Decoupling Testlab from ControlUp must **remove all vendor code from core Rust** while **preserving 100% of those conveniences** as generic, portable primitives integrated directly into ADR-0007's distributed controller + `lab-node` + PostgreSQL architecture.

## Decisions

### 1. Four-primitive domain model (1:N multi-pack per machine) + shared `GuestScriptRunner`

Replace `AgentProfile` and `MachineAgent` with four vendor-neutral primitives backed by one execution engine (`GuestScriptRunner`) that depends strictly on `Arc<dyn Provider>` (`exec`, `push_file`, `pull_file`, `snapshot`, `snapshots`)—zero hypervisor coupling, transparent across ADR-0007's `RemoteProvider` (`lab-node` WS v2), and insulated from concurrent internal crate refactoring:

1. **Software Pack (`software_packs`) — Reusable Blueprint (zero secrets):** Defines a typed parameter schema (`string`, `secret`, `bool`, `int`, `enum`, regex `pattern`, `os_only`, `requires_param`, `scrub`, `member_visible`), per-OS install-time options (`install_options[]` with optional `defer_start: bool`), per-OS artifact sources (`download` | `upload` | `none`, 24h TTL with stale-cache fallback, magic-byte + HTML rejection, optional `sha256_pin`), lifecycle hooks (`install`, `uninstall`, `health_check`, optional `pre_image_generalize`), hybrid `logs` specs, optional `guided_steps` (up to 50 Markdown steps), and Day-2 custom `actions[]`.
2. **Pack Profile (`pack_profiles` + `pack_profile_secrets`) — Environment/Tenant Binding:** Binds concrete non-secret parameter values, per-parameter admin-editable org help text (`help_overrides_json`, generalizing `agent_code_help`), per-OS artifact/mode overrides, and individually AEAD-sealed secrets (`SecretBox`, ChaCha20-Poly1305) to one pack. Packs with zero required parameters (or all defaulted) can install directly with `profile_id = NULL` (stateless packs).
3. **Machine Pack Installation (`machine_packs` + `machine_pack_steps`) — 1:N Multi-Pack per VM:** Keyed by `PRIMARY KEY (machine_id, pack_id)`. Real test scenarios routinely combine multiple packs on one VM (endpoint agent + VPN + telemetry/Sysmon + EDR conflict testing). Progressive UI disclosure keeps the 0–1 pack case as clean as today while 2+ packs collapse into a compact aggregate health badge on `MachineCard` and full per-pack rows on the Machine **Software** tab.
   - `snapshot_meta.packs_snapshot_json JSONB` replaces scalar `snapshot_meta.agent_state`, restoring all pack states on revert and driving `RevertDialog`'s *"Reinstall removed packs afterwards"* flow (`clean_packs`).
   - `images.baked_packs_json JSONB` replaces `images.agent_*`, recording `{ pack_id, pack_slug, profile_id, version, ready_for_clones }` during `MakeImage` and propagating it to clones and machine forks.
   - `MakeImage` invokes each installed pack's optional `pre_image_generalize` hook inside the ADR-0004 `before-base-image` safety snapshot before OS sysprep/generalization, removing hardcoded ControlUp logic from `images/custom.rs`.
   - Automatic `before-<pack_slug>` safety snapshots run before install unless already present (gracefully skipping on `LabError::Unsupported`, e.g., running macOS Tart VMs).
4. **Standalone Runbook Scripts (`runbook_scripts` + `runbook_secrets`):** Admin-authored reusable scripts not tied to install/uninstall lifecycles (diagnostics, fault injection, maintenance). They run on the exact same `GuestScriptRunner` with typed parameters, sealed secrets, `Scrub`, optional `before-run-<slug>` safety snapshots, optional structured JSON results, and optional `$LAB_BUNDLE_DIR` zip capture.

- **Rejected alternatives:**
  - *Keeping a 1:1 `machine_agent` model:* Reintroduces the single-software bottleneck as soon as a user installs both an agent under test and a companion tool (Sysmon, Tailscale, mock service).
  - *Dropping managed install/health/log UX in favor of raw `guest_exec`:* Forces every CI/MCP caller to hold unrestricted `lab:guest` root/SYSTEM execution and discards safety snapshots, secret isolation, status badges, and scrubbed diagnostic bundles.

### 2. Canonical TOML manifest format, Admin UI authoring, and optional `packs_dir` GitOps

Use **TOML** (`.pack.toml`, `.runbook.toml`, `schema_version = 1`) as the canonical portable interchange format, supported across three authoring paths:

1. **Admin Web UI:** Visual editor for packs, profiles, scripts, health checks, log rules, and guided steps, with one-click TOML import/export.
2. **CLI & REST (`labctl pack import|export`, `/api/packs/{import,export}`):** Scriptable import/export without touching server filesystems.
3. **Optional `packs_dir` GitOps:** A configured directory of `.pack.toml` / `.runbook.toml` files synced at startup and via `POST /api/packs/sync` (`source = 'gitops'`, read-only in the UI). Secrets never live in TOML or Git—they stay strictly in PostgreSQL `pack_profile_secrets` / `runbook_secrets`.

- **Why TOML over YAML:** Matches `labd.toml` and `catalog.toml`, avoids YAML implicit type coercion (`on`/`off`/Norway problem) and whitespace/indentation fragility, and TOML literal multi-line strings (`'''...'''`) embed Windows PowerShell backslashes/quotes and POSIX shell scripts verbatim without escaping.
- **Rejected alternative:** Database-only authoring without a portable file format (blocks version control, code review, and sharing vendor packs like ControlUp outside the core repository).

### 3. Ephemeral `0600` parameter delivery, auto-cleanup traps, and defense-in-depth scrubbing

All pack hooks, actions, and runbooks receive parameters and secrets through **ephemeral guest files**, never through CLI argument interpolation:

- `GuestScriptRunner` pre-creates `$LAB_LOG_DIR` with locked permissions and creates a per-run guest directory (`/var/tmp/testlab-run-<uuid>/` mode `0700` owned by the executing guest-agent user — `root` via QGA on Linux, or the Tart guest user with passwordless `sudo` on macOS; `C:\Windows\Temp\testlab-run-<uuid>\` locked via `icacls /inheritance:r /grant:r SYSTEM:(OI)(CI)F Administrators:(OI)(CI)F` *before* pushing secrets on Windows).
- Pushes `params.json` (`0600`, owned by the executing guest-agent user), `env.sh` or `env.ps1` (`0600`, exporting `LAB_PARAM_<KEY>`, `LAB_OPT_<KEY>`, `LAB_ARTIFACT`, `LAB_LOG_DIR`, `LAB_BUNDLE_DIR`, `LAB_RESULT_FILE`, `LAB_PARAMS_JSON`), `script.<sh|ps1>`, and optional staged artifact.
- Wraps execution in `trap 'rm -rf ...' EXIT INT TERM` (POSIX) or `try { ... } finally { Remove-Item -Recurse -Force ... }` (PowerShell), plus a host-driven best-effort cleanup call on timeout or job cancellation, teeing scrubbed hook output to `$LAB_LOG_DIR/<hook>-output.log` so it never collides with vendor installer logs.
- Eliminates shell/MSI quoting injection bugs and secret exposure at the **runner / `guest-exec` boundary** across all three OSes; end-to-end `ps` / Windows Event 4688 secrecy holds when the underlying installer reads secrets from env or files (e.g., macOS `ControlUpEdgeDX.json`), while flag-based vendor CLIs remain bounded by ephemeral guest execution plus UTF-8/UTF-16LE `Scrub`.
- **Defense-in-depth scrubbing:** Retains `SecretBox` AEAD with purpose-bound AAD (`pack_secret:<profile_id>:<param_key>`, `runbook_secret:<script_id>:<param_key>`), the no-echo JSON body parser (`parse_body`), admin-only audited secret reveal, `scrub = true` on sensitive non-secrets (such as `tenant`), `member_visible = false` default privacy for non-admins, and `Scrub` (minimum length ≥ 3) redacting job logs, `LabError` messages/hints, health-check JSON strings, `MANIFEST.txt`, and collected log files in **both UTF-8 and UTF-16LE** (required for Windows `msiexec` logs). `lab-node` never logs `exec` or `PushFile`/`PullFile` payloads and never caches decrypted `params.json`/`env.*` files.

### 4. Two-tier structured health checks and hybrid diagnostic log collector

- **Structured health checks:**
  - *Tier 1 (exit-code baseline):* `0` = `installed` + `healthy: true`; `1` = `installed` + `healthy: false`; `2` = `degraded` (`healthy: false`); `3` = `not_installed` (LSB convention); other non-zero = check error.
  - *Tier 2 (optional JSON schema):* Written to `$LAB_RESULT_FILE` (preferred, immune to PowerShell `#< CLIXML` and login banner noise on stdout) or stdout JSON fallback, carrying `state`, `healthy`, `version`, `summary`, `deferred_cleared`, `details`, and `checks[]` (capped at 64 KiB / 32 checks, scrubbed before storage).
  - Post-install polls `health_check` up to `post_check_wait_secs` (default `90s`, `5s` interval) until `installed && (healthy || deferred_start)`. Post-uninstall verifies `not_installed`. Optional pack triggers: `on_revert` (default `true`) and `on_boot` (default `false`, throttled 30s after boot). Manual checks work even when `not_installed` to detect manual installs.
- **Hybrid 3-layer log collector:**
  1. *Declarative paths/globs (`logs.paths`):* Always includes `$LAB_LOG_DIR`; Windows opens files with `FileShare::ReadWrite | Delete` (readable while locked); Linux uses `find -xdev`; macOS uses BSD-safe `stat -f '%m\t%z\t%N'`.
  2. *Declarative OS-native collectors (`logs.native`):* Windows Event Log (`Get-WinEvent` by providers, log name globs, MsiInstaller regex), Linux `journalctl -u`, macOS `/usr/bin/log show` predicates.
  3. *Optional custom `collect` script (`logs.script`):* Writes extra diagnostic files into `$LAB_BUNDLE_DIR/custom/`.
  - All three feed one Rust staging/pull/scrub/zip pipeline enforcing `MAX_FILES = 200`, `TAIL_BYTES = 20 MiB`, `MAX_TOTAL = 300 MiB`, `STAGE_TIMEOUT = 10m`, symlink-escape refusal, `PullFile { max_bytes }`, zip-slip-safe normalized entry names, `MANIFEST.txt`, UTF-8 + UTF-16LE redaction, atomic `.zip.part` → `.zip`, guaranteed guest staging cleanup, and bounded MCP zip extraction (`64 KiB/file`, `256 KiB total`).

### 5. Greenfield PostgreSQL baseline schema and distributed `lab-node` artifact delivery

Because ADR-0007 performs a clean greenfield PostgreSQL cutover (`migrations/0001_initial.sql`), Testlab adopts the generic Software Pack and Runbook tables directly in `0001_initial.sql` instead of porting legacy `agent_profiles`, `machine_agent`, `machine_agent_steps`, `machines.agent_*`, `images.agent_*`, and `snapshot_meta.agent_state` only to rewrite them later.

- Central pack artifact storage integrates into ADR-0007's unified `ArtifactStore`: `packs/sha256/<hex>` in **`R2ArtifactStore`** (Phase 3 primary, keeping controller local disk at ~1–5 GiB) or `<data_dir>/packs/artifacts/sha256/<hex>` in **`LocalFsArtifactStore`** (air-gapped / single-host LAN fallback), with ref-counted GC deleting/unlinking a blob only when zero `pack_artifacts` rows reference that `sha256`. Diagnostic log zips stay lightweight under `<data_dir>/packs/logs/<machine_id>/<pack_id>/<job_id>.zip` (or R2).
- Pack downloads preserve shared `SafeDnsResolver` (`ssrf::validate_url_syntax`) untouched. Uploads accept direct `PUT` (< 64 MiB) or ADR-0007's resumable `64 MiB` multipart/chunked upload flow (`upload_sessions` with `purpose = 'pack_artifact'`, `target_kind = 'packs'`, `storage_backend = 'r2' | 'local_fs'`, `part_size_bytes = 64 MiB`, optional `profile_id`, R2 presigned multipart primary or `LocalFS` `packs/.staging/` fallback with dedicated semaphore and upfront byte reservation, up to `2 GiB`).
- Worker delivery uses credit-controlled `StreamTarget::PushFile` by default (preventing WebSocket head-of-line blocking on VNC/RPCs), with optional Phase 3+ node-side LRU pack artifact caching (`GET /api/node/artifacts/pack/{sha256}` reusing `lab-node`'s dual-client SSRF boundary: `control_client` `302` → `object_client` pinned to `Welcome.artifact_storage_origin` on R2, or `ServeFile` `206` on `LocalFS`). Decrypted `params.json`/`env.*` are never stored in R2 or cached on `lab-node`. Offline nodes fail fast (`503`); WebSocket disconnects mid-install and controller startup recovery mark orphaned `machine_packs.state = 'installing'` rows `'failed'` while preserving `before-<pack_slug>`.

### 6. Strict RBAC and MCP token-scope boundary (`lab:packs`)

- **Admin Human Session only (hard-blocked `403` for all Bearer API tokens):** Pack/profile/runbook CRUD, TOML import, `packs_dir` sync, artifact upload/download, and secret reveal (`POST /api/pack-profiles/{id}/secrets/{key}/reveal`, audit-logged as `pack_profile.reveal_secret`). This prevents a leaked API token from editing a pack script to escalate into arbitrary `lab:guest` execution or exfiltrate sealed secrets.
- **`lab:read` (members and read tokens):** Lists and inspects sanitized pack, profile, and runbook metadata (secrets, script bodies, and non-`member_visible` parameter values stripped) plus machine pack states (`GET /api/machines/{id}/packs*`).
- **`lab:packs` (replaces `lab:agent`, usable machines only):** Installs, uninstalls, health-checks, collects logs, runs Day-2 pack actions, toggles guided steps, and invokes admin-curated runbooks—subject to `machine_prefix` and imported-VM blocks—**without requiring `lab:guest` arbitrary execution** and without ever reading secrets.

## Consequences

### Superseded or extended ADRs

| ADR | Impact |
|---|---|
| **[ADR-0002](0002-product-decisions.md)** | Generalizes #5 (per-OS automatic/guided installers), #6 (admin-only audited secret reveal), #12 (admin-editable Markdown help text becomes per-parameter `help_overrides_json`), and #13 (per-OS automatic/guided methods) from ControlUp agents to any Software Pack. |
| **[ADR-0004](0004-base-images-from-machines.md)** | Generalizes `ONLYSTARTONBOOT` and `CustomImageInfo.agent_*` into `install_options[].defer_start`, per-pack `pre_image_generalize` hooks executed inside `before-base-image`, and `images.baked_packs_json`. |
| **[ADR-0006](0006-cloudflare-access-and-remote-mcp.md)** | Replaces `TokenScope::Agent` (`lab:agent`) with `TokenScope::Packs` (`lab:packs`), extends hard-blocks on Bearer tokens to pack/profile/runbook authoring and secret reveal, and removes the 100 MiB browser upload cliff via ADR-0007's `<= 64 MiB` chunked pack artifact upload. |
| **[ADR-0007](0007-distributed-nodes-and-postgres.md)** | Replaces legacy `agent_profiles`/`machine_agent`/`machine_agent_steps` in `migrations/0001_initial.sql` with the generic pack/runbook DDL, renames central `agent/` storage to `packs/`, renames the macOS worker LaunchAgent label to `io.testlab.node.plist`, and integrates pack delivery into `DISTRIBUTED-DESIGN.md` (§9, §10). |

### Trade-offs

- **Script ownership moves out of Rust:** Vendor-specific quirks (such as ControlUp's Windows MSI hang detector, Agent Manager-first uninstall order, or Linux `device_id` stripping) now live in editable TOML packs rather than compiled Rust. That makes vendor changes a zero-recompile edit, at the cost of testing pack scripts separately from `cargo test`.
- **Admin trust boundary:** Pack and runbook scripts execute with root/SYSTEM privileges inside guest VMs; restricting all authoring and TOML import strictly to human Admin sessions is mandatory to keep `lab:packs` tokens safely sandboxed to curated operations.
- **No built-in ControlUp code:** Out of the box, Testlab contains zero ControlUp branding, URLs, or logic. Teams testing ControlUp import [`docs/examples/controlup-edge-dx.pack.toml`](../examples/controlup-edge-dx.pack.toml) (via UI, CLI, or `packs_dir`) and create a profile with their tenant and registration code to achieve 100% parity with the previous built-in integration.

### Open Product Decisions (Recommended Defaults)

The design proceeds with the following defaults; each can be changed before Phase 1/4 implementation without altering the core schema:

| # | Decision | Recommended Default | Alternative |
|---|---|---|---|
| 1 | **Default pack seeding** | **No vendor packs auto-seeded** into Postgres on first boot; import `docs/examples/controlup-edge-dx.pack.toml` on demand or via `packs_dir`. | Auto-seed starter utility packs (e.g., Sysmon) or ControlUp on first boot. |
| 2 | **API token scope granularity** | **Single `lab:packs` scope** covers both Software Pack operations and admin-curated Runbook Scripts. | Split into `lab:packs` and `lab:runbooks` for finer-grained automation tokens. |
| 3 | **Post-boot automatic health recheck** | **Opt-in per pack** (`on_boot = false`, `on_revert = true`) to avoid guest-exec bursts during batch boot storms. | Default `on_boot = true` for all packs with a global concurrency cap. |
| 4 | **Repository & branding cleanup** | **Vendor-neutral identifiers** across all new distributed/pack paths (`io.testlab.node.plist`, `packs/`, `lab:packs`); leave git repo rename as a separate administrative task. | Rename repository, container image names, and legacy docs in the same PR. |
