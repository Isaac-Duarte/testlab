---
title: Packs, profiles, and TOML authoring
description: Author global and shareable user Software Packs on /software, configure role/group/user sharing, and bind sealed secrets in Pack Profiles.
---

Testlab separates reusable **Software Packs** (blueprints with zero secrets) from **Pack Profiles** (environment or tenant bindings holding AEAD-sealed secrets and org-specific overrides). Both live under the top-level **Software** page (`/software`), accessible to all signed-in users. Authoring, TOML import, `packs_dir` sync, artifact uploads, and secret reveals require a **human session** (`403` for all Bearer API tokens and for `Viewer` accounts).

## Global vs. shareable User packs

- **Global packs (`scope = "global"`):** authored by **Admins** and **Operators** in **Software** or synced from `packs_dir` GitOps. Visible to **Everyone** by default, or restricted to **Selected** roles, groups, and/or specific users.
- **User packs (`scope = "user"`):** authored by **Members**, **Operators**, or **Admins** under **Software**. **Private** by default so teams can build and test personal packs without polluting the global catalog, and optionally shared with **Selected** roles, groups, and/or specific colleagues—or with **Everyone**. Different users can reuse the same pack slug without colliding.
- **Script & secret privacy:** when a pack or profile is shared, recipients can install and run it on their machines, while raw install/hook script bodies and hidden/secret profile values remain redacted for non-owners and all Bearer API tokens.
- **Placement labels (`required_node_labels`):** packs can require compute node labels (e.g. `gpu` or `license-dongle`) so VMs created with that pack automatically schedule onto matching nodes.

## Two authoring paths

1. **Web UI (Software, `/software`):** visual editor for packs, typed parameters, install options, `required_node_labels`, OS hooks (`install`, `uninstall`, `health_check`, `pre_image_generalize`), Day-2 actions, hybrid log rules, guided Markdown steps, visibility/sharing controls (**Private**, **Selected** by Roles/Groups/People, or **Everyone**), and one-click TOML import/export.
2. **Optional `packs_dir` GitOps:** set `packs_dir = "/etc/labd/packs"` in `labd.toml` (or mount a read-only directory in Docker Compose). `labd` syncs `*.pack.toml` and `*.runbook.toml` into `global` scope at startup and on **Software → Sync `packs_dir`**. GitOps-managed manifests are read-only in the UI (Admins/Operators can still manage sharing metadata); secrets never live in TOML or Git.

For read-only discovery from scripts or automation tokens (`lab:read` or `lab:packs`), run `labctl pack list` (shows `SCOPE` and `VISIBILITY` with sanitized metadata and zero secrets).

See [`docs/examples/endpoint-agent.pack.toml`](https://github.com/Isaac-Duarte/testlab/blob/main/docs/examples/endpoint-agent.pack.toml) for a complete `schema_version = 1` reference pack covering Windows MSI, Linux shell + `pre_image_generalize`, macOS `.pkg`, structured health checks, native log collectors, guided checklists, and Day-2 actions.

## Pack Profiles & sealed secrets

Create one or more **Profiles** under **Software → Profiles** to bind concrete values for a pack (for example `staging` and `production` tenants). Any **Member** can also create a private **User profile** on a **Global** (or shared) pack to save personal credentials or parameters:

- **Typed validation:** enforces `string`, `secret`, `bool`, `int`, `enum`, regex `pattern`, `os_only`, and `requires_param`.
- **Sharing & effective access:** a user can view or use a profile only if they can view **both** its parent pack and the profile itself.
- **Secrets at rest (`SecretBox`):** every `kind = "secret"` value is sealed individually with ChaCha20-Poly1305 under `labd`'s external `0600` key file using purpose-bound AAD (`pack_secret:<profile_id>:<param_key>`). Secret reveals are restricted to profile owners (and Admins/Operators for Global profiles) and are audit-logged (`pack_profile.reveal_secret`).
- **Scrubbing & visibility:** `scrub = true` redacts sensitive non-secrets (such as tenant hostnames) from logs and errors; `member_visible = false` (default) hides parameter values from non-owners.
- **Org help overrides (`help_overrides_json`):** customize per-parameter Markdown instructions (such as where to find registration keys) without modifying upstream pack manifests.
- **Stateless packs:** packs with zero required parameters (or all defaults) can be installed directly without creating a profile.

## Pack artifacts & resumable uploads

Each OS entry can pull its installer via HTTPS (`download`, 24-hour cached with stale-cache fallback, `SafeDnsResolver` SSRF protection, and magic-byte + HTML-page rejection) or accept an upload (`upload`, up to **2 GiB** via resumable 64 MiB R2 multipart or `LocalFS` chunked uploads). Artifacts are content-addressed under `packs/sha256/<hex>` with ref-counted garbage collection.

## Ephemeral `GuestScriptRunner` contract

Hooks and actions never interpolate secrets into CLI arguments. `GuestScriptRunner` creates a locked per-run directory (`/var/tmp/testlab-run-<uuid>/` `0700` on Linux/macOS; `C:\Windows\Temp\testlab-run-<uuid>\` locked with `icacls` to `SYSTEM` + `Administrators` before writing secrets on Windows), pushes `0600` `params.json` and `env.sh`/`env.ps1`, exports `LAB_PARAM_<KEY>`, `LAB_OPT_<KEY>`, `LAB_ARTIFACT`, `LAB_LOG_DIR`, `LAB_BUNDLE_DIR`, `LAB_RESULT_FILE`, and `LAB_PARAMS_JSON`, and guarantees cleanup via `trap` / `try..finally`.
