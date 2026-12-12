# ADR-0009: Computer-Use Control Plane, Worker-Side CUA Execution, Cross-OS Parity, and Human-in-the-Loop Safety

**Status:** Accepted (extends [ADR-0003](0003-instance-ownership.md), [ADR-0005](0005-network-conditions.md), [ADR-0006](0006-cloudflare-access-and-remote-mcp.md), [ADR-0007](0007-distributed-nodes-and-postgres.md), and [ADR-0008](0008-generic-software-packs.md)).

## Context

Testlab already provides a strong multi-modal foundation for computer-use agents (CUAs) on one VM session: shell execution (`guest_exec`), file transfer (`guest_push_file`/`guest_pull_file`), clipboard (`guest_clipboard`), accessibility trees (`guest_ui_tree`), region-cropped screenshots in full-screen coordinates (`guest_screenshot`), absolute USB-tablet mouse and keyboard injection (`guest_mouse`/`guest_send_keys`), server-side credential unlock (`guest_unlock`), CoW snapshots/clones with independent backing chains, server-only `.guac` recording with read-only live observation, and a shared MCP `2025-06-18` core across Streamable HTTP (`POST /mcp`) and stdio (`labctl mcp`).

Running real-world, multi-OS CUA loops and deterministic evaluations across distributed Linux KVM and macOS Tart workers surfaces six concrete gaps:

1. **Per-event WAN round-trips and JSON screenshot bloat:** Typing a 200-character string or dragging the pointer issues 3–200 individual WebSocket RPCs; unhinted `guest_mouse` calls trigger a hidden full-resolution `provider.screenshot()` to discover display geometry; raw PNG screenshots travel as base64 inside JSON `NodeRpcResult::Bytes` frames without optional downscaling or lossless WebP compression; and callers lack an authoritative logical-vs-physical coordinate contract.
2. **Incomplete input primitives and missing macOS CUA parity:** KVM `virDomainSendKey` atomically presses and releases keys and cannot hold modifiers across mouse events or split `key_down`/`key_up`; there is no per-VM held-modifier RAII cleanup on error/disconnect; clipboard paste hardcodes `LEFTCTRL+V` on macOS instead of `LEFTMETA+V`; non-ASCII text is rejected by the evdev keymap; and macOS Tart nodes report `NodeCapabilities::{send_key: false, send_mouse: false}` with no zero-TCC screenshot/input path or macOS `guest_ui_tree`.
3. **High-token AX snapshots, brittle timing, and slow Windows interactive calls:** Flat `guest_ui_tree` payloads inflate VLM prompt tokens and force coordinate math instead of ephemeral element references; agents guess blind `sleep` delays instead of waiting on visual settle; and Windows interactive calls register a transient Scheduled Task per invocation (1–3s overhead).
4. **Opaque headless runs and secret-leak asymmetries:** `.guac` recording only runs while a browser console is open, leaving headless MCP runs without visual playback or intent-annotated trajectories; `guest_exec` does not apply `packs::scrub::all_secrets` to stdout/stderr; and agents have no way to type vault-managed application credentials without exposing them to LLM context or `.guac` frames.
5. **No human-in-the-loop (HITL) takeover or warm-checkpoint evaluation harness:** MFA, CAPTCHA, and destructive approvals stall autonomous runs because there is no agent input lock or human console handoff compatible with [ADR-0006](0006-cloudflare-access-and-remote-mcp.md) token isolation and stateless `POST /mcp`; hibernated VMs cannot be cloned for warm/pre-authenticated rollouts; and the flat ~48-tool MCP catalog inflates prompt tokens for CUA-focused agents.
6. **Hard architecture boundaries must remain intact:** Every CUA upgrade must preserve [ADR-0007](0007-distributed-nodes-and-postgres.md)'s pure-controller boundary and zero-SSRF console dialing, [ADR-0003](0003-instance-ownership.md)'s instance ownership and imported-VM refusal, [ADR-0005](0005-network-conditions.md)'s offline/isolated network guarantees, [ADR-0006](0006-cloudflare-access-and-remote-mcp.md)'s strict Bearer/cookie isolation, and [ADR-0008](0008-generic-software-packs.md)'s vendor neutrality.

## Decisions

### 1. Worker-side CUA execution, binary frame transport, and modular crate boundaries

Keep `labd` strictly a pure controller ([ADR-0007](0007-distributed-nodes-and-postgres.md)) and push all latency-sensitive input batching, framebuffer capture, and visual-settle polling onto `lab-node` workers behind `Provider` and Protocol v2 WSS:

- **Batched node-side input RPCs & geometry cache:**
  - Add `NodeRpcOp::SendKeySequence { backend_ref, chords, delay_ms, hold_ms }` and `NodeRpcOp::SendMouseSequence { backend_ref, steps }` (where each step carries pointer events plus dwell timing) in `crates/lab-node/src/protocol.rs` so multi-character typing, drags, and compound clicks execute in **one WSS RPC** instead of 3–200. `NodeRpcOp::Debug` MUST redact key sequence payloads.
  - Eliminate the hidden `provider.screenshot()` call inside `crates/labd/src/services/guest/input.rs` by caching `(width, height)` per running VM (updated on every screenshot and invalidated on stop, revert, or display resize) backed by a lightweight `DisplayGeometry` RPC.
- **Sequential worker-side macro actions (`guest_act`), dynamic visual-settle gate, and `guest_wait_for`:**
  - Add `NodeRpcOp::ExecuteGuestAct` (`guest_act`) executing `[click, type, key, sleep]` **strictly sequentially on the worker**, **failing fast** on the first error (returning `failed_step` plus a settled screenshot), and optionally returning a single post-action settled screenshot (`include_screenshot: true`) with `{ settled, changed_ratio, elapsed_ms, changed_bbox }`.
  - Run visual-settle detection (`100ms` grace → `50–100ms` incremental diff poll → `200–500ms` stability window → `2–5s` cap, filtering localized sub-threshold caret/clock noise via pixel-diff / dHash) directly on the worker using a persistent local loopback VNC/RFB framebuffer reader on both KVM and Tart—never by tight-polling QEMU `virDomainScreenshot` / QMP `screendump`, which stalls QEMU's main loop.
  - Add `guest_wait_for` to wait until a UI element/window appears, the display visually changes or settles, or a guest TCP port/process becomes ready.
  - Mark `guest_screenshot`, `guest_act`, and `guest_wait_for` in `is_long_running_tool` (`crates/lab-mcp/src/schema/mod.rs`) with `max_sync_wait_secs` and 15-second SSE keep-alives so slow captures and settle waits stay safe under Cloudflare's 100-second idle timeout.
- **Binary WSS screenshot transport, optional downscale/WebP, and explicit coordinate contract:**
  - Move raw screenshot payloads off base64-in-JSON `NodeRpcResult::Bytes` onto existing Protocol v2 `WsFrame::Binary` streams (`StreamTarget::Screenshot`, `MAX_STREAM_CHUNK_BYTES = 64 KiB`), removing ~33% base64 overhead and preventing WebSocket control-lane head-of-line blocking.
  - Extend `crates/labd/src/screenshot.rs` and `ScreenshotQuery` with optional `max_long_edge` (e.g., `1280`) and `format: png | webp` (lossless WebP only; any encoder crate must satisfy `deny.toml` and `#![forbid/deny(unsafe_code)]`; lossy JPEG is disallowed because compression ringing degrades OCR and pixel-diff settle checks).
  - Return authoritative coordinate metadata (`{ width, height, full_width, full_height, crop_x, crop_y, logical_w, logical_h, scale_factor }`) in HTTP response headers and MCP `structuredContent`. When callers submit `guest_mouse` / `guest_act` coordinates against a scaled screenshot space, `labd` maps inbound coordinates transparently back to authoritative guest display coordinates before tablet scaling.
- **Preserved ownership, zero-SSRF, and modular crate boundaries:**
  - Every new CUA RPC (`SendKeySequence`, `SendMouseSequence`, `DisplayGeometry`, `ExecuteGuestAct`, loopback RFB capture/settle) MUST gate on `DomainClass::Ours` / `verify_instance_ownership` ([ADR-0003](0003-instance-ownership.md)) and refuse `machine.imported == true`. `labd` never sends raw `(host, port)` tuples to workers; workers resolve local graphics endpoints solely from their own hypervisor state.
  - Avoid monolithic files and preserve compile-time isolation: organize new CUA domain contracts into cohesive submodules under `crates/lab-core/src/cua/` (`input.rs`, `ui_tree.rs`, `act.rs`, `hitl.rs`), and keep pure-Rust loopback RFB 3.8 + visual-settle diffing decoupled (`rfb/{mod.rs, auth.rs, keysym.rs, client.rs, frame.rs}`) for extraction into a shared worker-only workspace crate `crates/lab-rfb` consumed by `lab-tart` and `lab-libvirt`. `labd` MUST NEVER depend on `lab-rfb`, `lab-libvirt`, `virt`, or `lab-tart` (enforced in `ci.sh`).
- **Rejected alternatives:**
  - *Keeping per-keystroke RPCs and base64 JSON screenshots:* Wastes ~18s per 200-char string over WAN links and inflates binary frame payloads by ~33%.
  - *Visual-settle polling inside `labd` over repeated `guest_screenshot` RPCs:* Transfers multi-MB frames over WAN on every 50–100ms poll and stalls QEMU's main loop under `virDomainScreenshot`.

### 2. Cross-OS parity: KVM QMP split input, Tart loopback RFB, and pruned epoch-scoped AX trees

Provide one consistent action and inspection contract across Linux, Windows, and macOS guests without brittle host permissions:

- **Complete input primitives, KVM QMP split key events, and stuck-modifier RAII:**
  - Extend `MouseAction` with `TripleClick`, `MouseDown`, and `MouseUp`; add horizontal scrolling (`scroll_dx`), optional `modifiers: Vec<String>` on `MouseRequest` (`Ctrl+Click`, `Shift+Click`), `hold_key`/`key_down`/`key_up` on keyboard input, and adaptive 8–12 step drag interpolation with 30–50ms press dwell.
  - Because `lab-libvirt`'s `virDomainSendKey(..., holdtime=50, ...)` atomically presses and releases keys and cannot hold modifiers across mouse calls or split down/up, implement `key_down`, `key_up`, `hold_key`, and mouse `modifiers` on KVM via **QMP `input-send-event`** (`{"type":"key","data":{"down":true|false,...}}`), extending `crates/lab-libvirt/src/mouse.rs` (or a dedicated QMP input module).
  - Track active held-modifier and held-mouse-button bitmasks per VM on `lab-node` with an **RAII guard** that auto-releases held inputs on error, timeout, or drop, alongside an explicit `release_all` reset.
  - Fix `crates/labd/src/services/guest/clipboard.rs` to dispatch `LEFTMETA+V` on `OsFamily::MacOs` (vs `LEFTCTRL+V` on Windows/Linux), and add opt-in `unicode_mode: "clipboard"` (save → set → paste → restore, zero payload logging) on `guest_send_keys` for non-ASCII or long text (`>64` chars) without weakening evdev keymap validation.
- **macOS Tart parity via pure-Rust loopback RFB 3.8:**
  - Tart already launches VMs with `--no-graphics --vnc[-experimental]` bound to `127.0.0.1:<port>` with a parsed passphrase (`TartRunner::vnc_endpoint`). Implement a pure-Rust RFB 3.8 client (built under `crates/lab-tart/src/rfb/` and extractable to shared `crates/lab-rfb`) dialing strictly loopback after `verify_instance_ownership` to back `Provider::send_mouse`, `Provider::send_key` (evdev → X11 keysym), zero-TCC `Provider::screenshot` (primary/fallback), and macOS `guest_unlock`, flipping `NodeCapabilities::{send_key, send_mouse}` to `true` in `crates/lab-tart/src/local_provider.rs`.
  - Report Retina `2x` vs logical `1x` display geometry explicitly via `scale_factor` (defaulting Tart displays to `1x`, e.g., `1440×900`, where practical).
  - *AX / `CGEvent` trade-off:* Keep all macOS pointer/keyboard input and screenshots on loopback RFB so they require **zero macOS TCC Screen Recording or Accessibility prompts** and work at `loginwindow`. Avoid `CGEvent` for input unless RFB multi-click proves insufficient (in which case `kCGMouseEventClickState = 2|3` must be set). For `guest_ui_tree` on macOS, add an optional in-guest Swift/JXA `AXUIElement` probe (enabling `AXManualAccessibility`/`AXEnhancedUserInterface` for Chromium/Electron apps) relying on pre-baked Accessibility TCC in the Tart golden image, returning a clean `Unsupported` + hint fallback when TCC is absent.
- **Pruned hierarchical YAML `guest_ui_tree`, epoch-scoped `ref` IDs, and faster interactive bridges:**
  - Upgrade `UiTreeResponse` to support `format: "yaml" | "json"` (defaulting to compact indented YAML for MCP) with parent-child hierarchy, pruned layout-only containers, rich element states (`focused`, `checked`, `selected`, `expanded`, `value`), and a monotonic server-tracked `epoch: u64` assigning ephemeral `ref` IDs (`e1`, `e2`, …) cached per `(machine_id, epoch)` in `AppState`.
  - Allow `guest_mouse` and `guest_act` to target `{ ref, epoch }` directly; `labd` resolves the element's center coordinates server-side or returns `isError: true` with `code: "stale_ref"` when the epoch has advanced. Invalidate the epoch cache on VM stop, revert, reboot, or HITL resume.
  - Add Wayland-safe Linux window discovery (AT-SPI desktop children + compositor hints instead of X11-only `wmctrl`/`xdotool`) plus `focus_window`.
  - Keep transient Windows Scheduled Task execution (`crates/labd/src/services/guest/session.rs`) as the zero-install fallback, and allow an optional reusable user-session named-pipe helper delivered purely via a generic Software Pack / golden image ([ADR-0008](0008-generic-software-packs.md)) to cut Windows interactive latency from 1–3s to sub-200ms.
- **Rejected alternatives:**
  - *`CGEvent` / `osascript` host automation for macOS CUA:* Breaks at `loginwindow`, fails behind macOS TCC prompts, and violates [ADR-0003](0003-instance-ownership.md) / headless operation.
  - *Bundling a proprietary Windows CUA daemon inside core Rust:* Violates [ADR-0008](0008-generic-software-packs.md) vendor neutrality.

### 3. Headless trajectory recording and secret-safe guest input/output

Make autonomous CUA runs visually replayable and auditable while closing secret-exposure paths across LLM context, audit logs, and `.guac` recordings:

- **Headless background `.guac` recording + synced JSONL trajectory logs:**
  - Separate `crates/lab-guac/src/headless.rs` from `recording.rs` and `relay.rs`. Allow `labd` to attach a headless background `.guac` recorder (`labd` → `guacd` → `TcpBridge` VNC in `read-only` mode with zero browser client) scoped to a VM or MCP session.
  - Accept an optional `intent: Option<String>` parameter on mutating `guest_*` tools and emit a synced, append-only JSONL trajectory log (`{ seq, ts_ms, guac_offset_ms, actor, tool, intent, args_redacted, settled, changed_ratio, pre_hash, post_hash, error }`) stored alongside the `.guac` recording and playable in the existing web recording viewer.
  - Never record raw secrets, keystrokes, or clipboard contents in trajectory logs; enforce existing `max_recording_bytes` (`256 MiB`) caps; and preserve [ADR-0006](0006-cloudflare-access-and-remote-mcp.md) (Bearer API tokens may list recording metadata via `list_recordings`, never stream `/recordings/{id}/stream`).
- **Vault-backed `guest_type_secret` with `GuacRecorder` pause handle:**
  - Expose `guest_type_secret(machine, secret_ref)` referencing an admin-managed sealed secret (`pack_profile_secrets`, `runbook_secrets`, or a scoped credential vault)—never accepting plaintext secrets in tool arguments. Enforce an explicit RBAC/allowlist restricting which `secret_ref`s a `lab:guest` token may inject, preserving [ADR-0006](0006-cloudflare-access-and-remote-mcp.md)'s no-secret-reveal invariant.
  - Wire a shared per-machine/session `Arc<AtomicBool>` recording-pause handle through `ActiveConsoles` (`crates/labd/src/console.rs`) into `lab_guac::relay()` (`crates/lab-guac/src/relay.rs`), `headless.rs`, and `GuacRecorder` (`crates/lab-guac/src/recording.rs`).
  - During `guest_type_secret`, `labd` decrypts the secret strictly server-side, sets the pause handle to `true` before injection so even unmasked fields or terminal echoes never land in `.guac` canvas frames, injects via `SendKeySequence` (or `0600` ephemeral clipboard/file), restores recording afterward, and registers the secret value in `Scrub` for subsequent outputs.
- **Uniform secret scrubbing on `guest_exec`:**
  - Wire `crate::packs::scrub::all_secrets(st, Some(m.id))` into `crates/labd/src/services/guest/exec.rs` (`exec_command`) and apply `scrub.text()` to `stdout`, `stderr`, and error messages before returning `GuestExecResponse`, closing the security asymmetry with Software Packs (UTF-8 and UTF-16LE redaction, length ≥ 3).
- **Rejected alternative:** Accepting plaintext secrets in `guest_send_keys` or `guest_exec` arguments (exposes credentials to LLM context, prompts, and client transcripts).

### 4. Live HITL takeover and stateless safety approval gates

Enable humans to step into a live VM console for MFA, CAPTCHA, or sensitive approvals without weakening [ADR-0006](0006-cloudflare-access-and-remote-mcp.md) or breaking stateless Cloudflare-Tunnel-safe `POST /mcp`:

- **Per-machine `hitl_pause` state (`agent_input_lock`):**
  - Persist per-machine `hitl_pause` / approval state in PostgreSQL (`crates/labd/migrations/`) and mirror active locks in `AppState`.
  - When an agent calls `guest_request_human(reason)` or hits a configured safety policy gate (destructive action or sensitive target), `labd` transitions the machine into `hitl_pause`, rejects subsequent agent input calls with `409 hitl_paused` (`isError: true`, `code: "hitl_paused"`), and creates a pending `approval_id`.
- **Stateless pollable `approval_id` + human web UI deep-link:**
  - Return `{ approval_id, status: "pending", human_url: "/machines/{id}" }` over stateless `POST /mcp` (and optionally emit MCP `elicitation/create` in Form/URL mode when the client advertises support). Agents poll the `approval_id` (or wait within `max_sync_wait_secs` over SSE) without requiring stateful MCP WebSockets.
  - The returned `human_url` is strictly a **human portal route (`/machines/{id}`)**—never a Bearer-usable Guacamole console token or direct VNC URL.
- **Human browser takeover and deterministic resume:**
  - A human operator authenticates via their browser session (local session cookie, Cloudflare Access JWT, or OIDC per [ADR-0006](0006-cloudflare-access-and-remote-mcp.md) / [ADR-0007](0007-distributed-nodes-and-postgres.md)), sees the takeover banner on the machine page, clicks **Take Over** in the Guacamole console to resolve 2FA/CAPTCHA/consent, and clicks **Resume Agent**.
  - Resuming clears `hitl_pause`, marks `approval_id` approved (or rejected/cancelled), **bumps the machine's AX `epoch`** (invalidating pre-takeover `ref` IDs), and captures a fresh settled screenshot so the agent resumes against ground truth.
- **Rejected alternatives:**
  - *Returning an embeddable Bearer-authenticated live-view URL to the agent:* Violates [ADR-0006](0006-cloudflare-access-and-remote-mcp.md) token isolation (`Bearer` tokens are hard-blocked `403` on `/console`).
  - *Requiring persistent WebSocket MCP sessions for approval callbacks:* Breaks stateless `POST /mcp` behind Cloudflare Tunnel (`100s` idle timeout, `1 MiB` body cap).

### 5. Warm checkpoint cloning, deterministic verifier Runbooks, and MCP surface profiles

Support reproducible CUA evaluations, pre-authenticated rollouts, and low-token MCP ergonomics on top of existing Testlab primitives:

- **Warm checkpoint cloning & reusable auth checkpoints (`assert_independent_backing` invariant):**
  - Extend `crates/lab-libvirt/src/clone.rs` (which currently rejects hibernated VMs) to clone an **immutable** stopped or hibernated golden checkpoint's disk plus optional `managedSave` memory state via reflinked independent copies. Strictly preserve `assert_independent_backing`: no cloned VM may ever link its backing chain onto another VM's mutable disk.
  - Pair with fast APFS CoW clones from stopped golden templates on macOS Tart (`crates/lab-tart/src/node/runner/lifecycle.rs`, respecting Apple Virtualization's 2-VM host limit).
  - Enable reusable **profile/auth checkpoints**: a human signs into target apps via Guacamole, saves an immutable checkpoint, and agents fork ephemeral clones without re-hitting login walls.
  - Every warm/RAM clone MUST randomize its MAC address, SMBIOS UUID, and guest hostname—or run inside an [ADR-0005](0005-network-conditions.md) `offline` / `isolated` network—to prevent DHCP and ARP collisions across parallel rollouts.
- **Vendor-neutral OSWorld-style verifier Runbooks ([ADR-0008](0008-generic-software-packs.md)):**
  - Formalize deterministic task evaluation on top of existing [ADR-0008](0008-generic-software-packs.md) Runbook Scripts (`run_runbook`) and `$LAB_RESULT_FILE` structured JSON assertions—adding zero vendor- or benchmark-specific code to core Rust.
  - Eval harnesses lock agent input (`hitl_pause` / separate token) and execute out-of-band verifier Runbooks using a `lab:packs`-scoped token (isolated from the evaluated agent's `lab:guest` token) for tamper-resistant pass/fail/checkpoint scoring.
- **Selectable MCP tool surface profiles, annotations, structured errors, and CUA rate limits:**
  - Add optional MCP profile selection (`?profile=cua|infra|full` on `POST /mcp` and `labctl mcp`, defaulting to `full` for 100% backward compatibility). The `cua` profile exposes a focused ~12–15 tool surface (guest interaction, screenshots, AX tree, snapshots, machine status, HITL) to cut baseline prompt tokens by 50%+ and improve tool selection accuracy, paired with concise CUA workflow guidance in `handle_initialize` `instructions` (`crates/lab-mcp/src/lib.rs`).
  - Populate MCP `2025-06-18` `ToolAnnotations` on `ToolDefinition` (`readOnlyHint`, `destructiveHint: false` on non-destructive GUI actions like `guest_mouse`/`guest_send_keys`, `idempotentHint`, `openWorldHint: false`), return typed `structuredContent` alongside `content` in `CallToolResult`, and standardize recoverable CUA failures (`vm_locked`, `stale_ref`, `settle_timeout`, `window_not_found`, `hitl_paused`) as `isError: true` with a machine-readable code and next-step hint.
  - Split the `Method::POST` `RateLimiters::guest_exec` bucket (`crates/labd/src/ratelimit.rs`, `crates/labd/src/auth.rs`) into `guest_exec` (`60/60s` for `POST /exec`, `/unlock`) and a higher-throughput `guest_input` bucket (`300/60s` for `POST /mouse`, `/keys`, `/ui-tree`, `/clipboard`, `/act`), while leaving `GET /screenshot` unthrottled (or on a separate generous `GET` cap).

### 6. Explicitly rejected anti-patterns & invariant boundaries

To prevent CUA adoption from eroding Testlab's security and architecture invariants, the following external patterns are explicitly rejected:

| External CUA Pattern | Why It Conflicts with Testlab | Safe Testlab Adaptation |
|---|---|---|
| **Direct controller-to-VNC/QEMU/Virt APIs** (single-host controllers dialing VNC/QMP directly) | Violates [ADR-0007](0007-distributed-nodes-and-postgres.md) pure-controller boundary & `ci.sh` dependency bans (`labd` must never depend on `lab-libvirt`, `virt`, `lab-tart`, `lab-rfb`, or raw hypervisor sockets) and zero-SSRF (`labd` never sends `(host, port)`). | Put all RFB, QMP, framebuffer-diff, and input-batching logic inside `lab-libvirt`, `lab-tart`, and worker-only `lab-rfb` behind `Provider` + Protocol v2 WSS (`lab-node`). |
| **Hardcoded model/vendor grounders or agent daemons in core** (bundled OmniParser/UI-TARS weights, vendor SDK loops, or proprietary guest agents inside controller/worker) | Violates [ADR-0008](0008-generic-software-packs.md) vendor neutrality, `deny.toml` / lightweight Rust deployment, and adds large maintenance/licensing surface. | Keep core Rust strictly model- and vendor-agnostic; deliver optional guest helpers (such as a Windows interactive named-pipe helper or browser CDP) via generic Software Packs / Runbooks. |
| **Bearer-accessible live view URLs / unauthenticated VNC streams** (returning an embeddable live stream URL directly to the agent API caller) | Violates [ADR-0006](0006-cloudflare-access-and-remote-mcp.md) strict token isolation (`Bearer` tokens are `403` on `/console` & `/recordings/{id}/stream` and never convert to browser sessions). | Return only a human web UI deep-link (`/machines/{id}`); require human session cookie / CF Access auth to open the Guacamole console and approve takeover. |
| **Backing-file chains onto mutable VM disks** (naive qcow2 overlays directly on a running/mutable parent VM) | Violates `lab-libvirt/src/clone.rs` `assert_independent_backing` (parent writes or deletion corrupt children). | Fork warm/auth checkpoints strictly from immutable checkpoint images or reflinked independent copies. |
| **In-guest HTTP/Flask action servers exposed on VM network** (guest action servers listening on a TCP port inside the VM) | Expands attack surface, breaks under [ADR-0005](0005-network-conditions.md) `offline`/`isolated` network modes, and risks SSRF if `labd` dials guest IPs directly. | Keep all guest control over hypervisor channels (QGA virtio-serial, `tart exec` vsock, host-loopback QMP/RFB) that work even when the VM NIC is offline. |
| **Auto-adopting pre-existing host VMs or running arbitrary host binaries** (local desktop CUA harnesses operating on host sessions) | Violates [ADR-0003](0003-instance-ownership.md) instance ownership (`<testlab:machine instance='...'/>` / `DomainClass::Ours`) and imported-VM refusal (`load_running_guest`). | Every new CUA RPC (`SendKeySequence`, `SendMouseSequence`, `DisplayGeometry`, `ExecuteGuestAct`, RFB, settle-poll) MUST gate on `DomainClass::Ours` / `verify_instance_ownership` and refuse `machine.imported == true`. |
| **Tight polling with QEMU QMP `screendump` / `virDomainScreenshot` or lossy JPEG frames** | `virDomainScreenshot` stalls QEMU's main loop and transfers multi-MB PPMs; JPEG ringing breaks OCR and dHash/pixel-diff settle gates. | Use lossless WebP/PNG plus persistent loopback VNC/RFB incremental framebuffer reads on the worker for visual-settle polling. |
| **Stateful WebSocket-only MCP or raw plaintext secrets in tool args** | Breaks Testlab's stateless Cloudflare-Tunnel-safe `POST /mcp` (`100s` CF timeout, `1 MiB` body limit) and leaks secrets into LLM context, audit logs, and `.guac` frames. | Use stateless pollable `approval_id` handshakes (plus SSE keep-alives within `is_long_running_tool`), and resolve secrets strictly server-side (`guest_type_secret` + `Scrub` + `GuacRecorder` pause). |

## Consequences

### Superseded or extended ADRs

| ADR | Impact |
|---|---|
| **[ADR-0003](0003-instance-ownership.md)** | Extends `DomainClass::Ours` / `verify_instance_ownership` and imported-VM refusal to every new worker-side CUA RPC, loopback RFB connection, and visual-settle reader. |
| **[ADR-0005](0005-network-conditions.md)** | Guarantees all CUA control channels (QGA, vsock, loopback QMP/RFB) operate independently of guest NIC state (`offline`/`isolated`) and requires MAC/UUID/hostname randomization or network isolation for warm checkpoint clones. |
| **[ADR-0006](0006-cloudflare-access-and-remote-mcp.md)** | Preserves strict Bearer/cookie isolation for HITL takeover (`/machines/{id}` deep-link only) and headless `.guac` recordings (metadata listing only, no Bearer streaming); extends `POST /mcp` with `?profile=cua|infra|full`, `ToolAnnotations`, `structuredContent`, stateless `approval_id` handshakes, and a split `POST`-only `guest_input` rate-limit bucket. |
| **[ADR-0007](0007-distributed-nodes-and-postgres.md)** | Extends Protocol v2 with batched CUA RPCs, binary `StreamTarget::Screenshot`, worker-side `ExecuteGuestAct` + visual-settle polling, and worker-only `lab-rfb` (explicitly banned from `labd` alongside `lab-libvirt`, `virt`, and `lab-tart`); adds PostgreSQL migrations for `hitl_pause` / approval state and trajectory metadata. |
| **[ADR-0008](0008-generic-software-packs.md)** | Reuses `packs::scrub::all_secrets` on `guest_exec`, vault secrets (`pack_profile_secrets`/`runbook_secrets`) for `guest_type_secret`, Software Packs for optional Windows interactive named-pipe helpers, and `run_runbook` + `$LAB_RESULT_FILE` for vendor-neutral deterministic verifier Runbooks. |

### Trade-offs

- **Worker statefulness for input safety & settle speed:** Maintaining per-VM held-modifier bitmasks, cached display geometry, and persistent loopback RFB readers adds lightweight in-memory state to `lab-node`, mitigated by strict RAII cleanup on drop/timeout/disconnect and `DomainClass::Ours` validation on every handle.
- **Lossless-only image compression:** Disallowing lossy JPEG trades slightly larger screenshot payloads for deterministic OCR readability and noise-free pixel-diff/dHash settle detection, offset by lossless WebP and optional `max_long_edge` downscaling.
- **macOS `guest_ui_tree` TCC dependency:** While macOS input, unlock, and screenshots work with zero TCC prompts over loopback RFB, `AXUIElement` tree inspection still requires Accessibility TCC pre-baked into the Tart golden image (with a clean `Unsupported` fallback otherwise).
- **Warm RAM-clone network hygiene:** Cloning hibernated memory states introduces potential guest DHCP/ARP/hostname conflicts if launched concurrently on a shared NAT bridge, requiring explicit identity randomization or [ADR-0005](0005-network-conditions.md) `isolated`/`offline` mode.

### Product Defaults

| # | Decision | Default | Alternative |
|---|---|---|---|
| 1 | **MCP tool profile** | **`full`** (backward-compatible default); opt into `?profile=cua` or `?profile=infra` for focused surfaces. | Default to `cua` and require opting into `full`. |
| 2 | **Screenshot wire encoding** | **Binary WSS stream + PNG default**; opt into `format=webp` (lossless) and `max_long_edge`. | Lossy JPEG or mandatory downscaling for all callers. |
| 3 | **AX tree wire format** | **Compact hierarchical YAML** for MCP (`format=json` preserved for REST/programmatic clients). | Flat JSON array with coordinate-only targeting. |
| 4 | **HITL approval handshake** | **Stateless pollable `approval_id` + `/machines/{id}` human deep-link** (optional `elicitation/create`). | Stateful WebSocket MCP or Bearer-accessible console URL. |
| 5 | **Guest input rate limit (`POST`)** | **Split `guest_input` (`300/60s`)** separate from `guest_exec` (`60/60s`); `GET /screenshot` unthrottled. | Single shared `60/60s` bucket across exec and GUI input. |
