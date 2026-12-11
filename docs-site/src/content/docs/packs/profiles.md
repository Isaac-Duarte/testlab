---
title: Packs, profiles, and TOML authoring
description: Author vendor-neutral Software Packs in the Admin UI, via TOML import/export, or through packs_dir GitOps, and bind sealed secrets in Pack Profiles.
---

Testlab separates reusable **Software Packs** (blueprints with zero secrets) from **Pack Profiles** (environment or tenant bindings holding AEAD-sealed secrets and org-specific overrides). Authoring, TOML import, `packs_dir` sync, artifact uploads, and secret reveals require a **human Admin session** (`403` for all Bearer API tokens).

## Three authoring paths

1. **Admin Web UI (**Admin → Software**):** visual editor for packs, typed parameters, install options, OS hooks (`install`, `uninstall`, `health_check`, `pre_image_generalize`), Day-2 actions, hybrid log rules, guided Markdown steps, and one-click TOML import/export.
2. **CLI & REST (`labctl pack`):**
   ```sh
   labctl pack import docs/examples/endpoint-agent.pack.toml
   labctl pack list
   labctl pack export endpoint-agent > endpoint-agent.pack.toml
   ```
3. **Optional `packs_dir` GitOps:** set `packs_dir = "/etc/labd/packs"` in `labd.toml` (or mount a read-only directory in Docker Compose). `labd` syncs `*.pack.toml` and `*.runbook.toml` at startup and on **Admin → Software → Sync `packs_dir`** (`POST /api/packs/sync`). GitOps-managed packs are marked read-only in the UI; secrets never live in TOML or Git.

See [`docs/examples/endpoint-agent.pack.toml`](https://github.com/testlab-dev/testlab/blob/main/docs/examples/endpoint-agent.pack.toml) for a complete `schema_version = 1` reference pack covering Windows MSI, Linux shell + `pre_image_generalize`, macOS `.pkg`, structured health checks, native log collectors, guided checklists, and Day-2 actions.

## Pack Profiles & sealed secrets

Create one or more **Profiles** under **Admin → Software → Profiles** to bind concrete values for a pack (for example `staging` and `production` tenants):

- **Typed validation:** enforces `string`, `secret`, `bool`, `int`, `enum`, regex `pattern`, `os_only`, and `requires_param`.
- **Secrets at rest (`SecretBox`):** every `kind = "secret"` value is sealed individually with ChaCha20-Poly1305 under `labd`'s external `0600` key file using purpose-bound AAD (`pack_secret:<profile_id>:<param_key>`). Admin secret reveals are audit-logged (`pack_profile.reveal_secret`).
- **Scrubbing & visibility:** `scrub = true` redacts sensitive non-secrets (such as tenant hostnames) from logs and errors while staying readable to admins; `member_visible = false` (default) hides parameter values from non-admin members.
- **Org help overrides (`help_overrides_json`):** customize per-parameter Markdown instructions (such as where to find registration keys) without modifying upstream pack manifests.
- **Stateless packs:** packs with zero required parameters (or all defaults) can be installed directly without creating a profile.

## Pack artifacts & resumable uploads

Each OS entry can pull its installer via HTTPS (`download`, 24-hour cached with stale-cache fallback, `SafeDnsResolver` SSRF protection, and magic-byte + HTML-page rejection) or accept an admin upload (`upload`, up to **2 GiB** via resumable 64 MiB R2 multipart or `LocalFS` chunked uploads). Artifacts are content-addressed under `packs/sha256/<hex>` with ref-counted garbage collection.

## Ephemeral `GuestScriptRunner` contract

Hooks and actions never interpolate secrets into CLI arguments. `GuestScriptRunner` creates a locked per-run directory (`/var/tmp/testlab-run-<uuid>/` `0700` on Linux/macOS; `C:\Windows\Temp\testlab-run-<uuid>\` locked with `icacls` to `SYSTEM` + `Administrators` before writing secrets on Windows), pushes `0600` `params.json` and `env.sh`/`env.ps1`, exports `LAB_PARAM_<KEY>`, `LAB_OPT_<KEY>`, `LAB_ARTIFACT`, `LAB_LOG_DIR`, `LAB_BUNDLE_DIR`, `LAB_RESULT_FILE`, and `LAB_PARAMS_JSON`, and guarantees cleanup via `trap` / `try..finally`.
