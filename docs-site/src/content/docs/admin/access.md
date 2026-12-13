---
title: Auth, tokens, and roles
description: Invite-only local auth with TOTP 2FA, OIDC + PKCE, optional Cloudflare Access, scoped Bearer API tokens, and HTTP security controls.
---

## Human authentication modes

Testlab ships with **invite-only local authentication** enabled by default (requiring zero external IdP or tunnel), plus optional **OIDC + PKCE** and **Cloudflare Access** adapters behind the same `IdentityResolver`:

### 1. Invite-only local auth & TOTP 2FA (primary default)

- **First-boot admin bootstrap:** On an empty database, `labd` logs a single-use bootstrap link (`/bootstrap#token=...`). Tokens travel in URL fragments (`#token=...`) or POST bodies — never logged URL path segments.
- **Admin-issued invites (zero open signup):** Admins invite people from **Admin → Team → Invites and password resets**, generating a single-use expiring link (`user_invites`, stored as SHA-256).
- **Passwords & optional TOTP 2FA:** Passwords are hashed with **Argon2id**. Users enroll optional RFC 6238 TOTP 2FA under **Security** (QR SVG rendered purely client-side in the browser, secret sealed in `SecretBox`, replay protection via `totp_last_step`, 10 single-use recovery codes, and pre-2FA challenge tokens that cannot satisfy `require_user`).
- **Sessions & offboarding:** HTTPS deployments use DB-revocable `__Host-lab_session` cookies (`HttpOnly`, `Secure`, `SameSite=Lax`). Password changes, TOTP changes, session revocations, role demotions, and account disabling (`users.disabled_at`) immediately tear down active `/api/console/ws` tunnels and `/api/events` SSE streams.
- **Recovery without SQL:** Admins can issue single-use password-reset links or reset lost TOTP from **Admin → Team**, or on the controller host via `labd user reset-password` / `labd user reset-totp`.

### 2. Generic OIDC + PKCE (`S256`)

Configure `[auth.oidc]` (issuer URL, client ID, client secret file, redirect URI, optional allowed email domains/emails) to sign in with Authentik, Keycloak, Entra ID, Okta, or Google Workspace. Successful callbacks establish the same DB-revocable `user_sessions` cookie.

### 3. Cloudflare Access (optional adapter)

When deploying behind `--profile cloudflared`, `[auth.cloudflare_access]` verifies `Cf-Access-Jwt-Assertion` (RS256 against team JWKS) with `iss`, `aud`, `type == "app"`, and mandatory `allowed_emails`. Cloudflare Service Token JWTs lack human `sub`/`email` and can never impersonate a human browser session.

## Scoped API tokens (CLI and remote MCP)

`labctl` and remote MCP clients (`POST /mcp`) authenticate with **scoped Bearer API tokens** (`Authorization: Bearer lab_...`). Mint tokens in the Web UI (**API tokens**), via `labctl login`, or on the controller host:

```sh
labd --config /etc/labd/labd.toml token create \
  --user you@example.com \
  --name ci-mcp \
  --scopes lab:read,lab:vm,lab:packs,lab:guest \
  --prefix ci- \
  --expires-days 90
```

Token secrets are shown once; `labd` stores only SHA-256 hashes and checks expiry, revocation, and user `disabled_at` on every request. Bearer tokens never fall back to cookies or Cloudflare Access, and `/mcp` rejects browser session cookies (`AuthMethod::LocalSession`).

### Token scopes & guardrails

| Scope | Allows |
| --- | --- |
| `lab:read` | Read nodes, node/machine metrics, capacity, groups, visible machines, snapshots, jobs, catalog, images, network options, recordings metadata, and sanitized visible packs/profiles/runbooks; wait for guest agent (`guest_wait`) |
| `lab:vm` | Create (single or batch, with node labels, tags, group, visibility), start, stop, hibernate, reboot, resize, clone/fork, move across nodes, rename, share, delete, set expiry, toggle keep-running, cancel jobs, snapshot/revert, change network conditions, and `make-image` |
| `lab:packs` | Install/uninstall Software Packs, check pack health, collect scrubbed log zips, run Day-2 pack actions, tick guided steps, and run admin-curated runbooks — without granting `lab:guest` root exec |
| `lab:guest` | Run guest commands (`exec`), copy files (`cp`), capture screenshots, inspect desktop UI trees, read/write clipboard, unlock console desktop, and send keyboard/mouse input |

- **Server-enforced prefix (`--prefix`):** restricts every read and mutation to machines whose name starts with that prefix and hides imported VMs.
- **Human-only routes (always `403` for Bearer tokens, even for admins):** `/api/tokens*`, `/api/users/*`, `/api/groups` mutations, `/api/team/*`, `/api/auth/*`, `/api/audit`, `/api/webhooks*`, `/api/host/retention*`, `/api/system/health`, `/api/machines/{id}/transfer`, node enrollment/mutations/diagnostics/eviction (`/api/nodes*`, `/api/nodes/join-tokens*`), pack/profile/runbook authoring, TOML import, `packs_dir` sync, secret reveals, artifact/ISO uploads, guest logins (`/api/machines/{id}/login`), browser consoles, archive/restore, and image library admin mutations.

## HTTP & host security controls

- **Three-profile CSP & headers:** Strict `default-src 'none'; sandbox` + `Cache-Control: no-store` on `/api/*` and `/mcp`; startup-hashed `script-src 'self' 'sha256-...'` (zero `'unsafe-inline'` scripts) on the SvelteKit SPA; Starlight/Pagefind WASM policy on `/docs/*`; plus `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`, `COOP`, `CORP`, and `Permissions-Policy`.
- **Origin, proxy & rate-limit guards:** Exact `Host` (`allowed_hosts`) and `Origin` (`public_origin`) enforcement (mandatory on `/api/console/ws` to stop CSWSH), `Sec-Fetch-Site: cross-site` rejection on cookie mutations, rightmost-untrusted `X-Forwarded-For` parsing against `trusted_proxies` (with `CF-Connecting-IP` stripped by Caddy), and per-IP + per-account rate limits.
- **Concurrency & SSRF isolation:** Separate bounded semaphores isolate `/api/node/ws` and bulk artifact routes from the 256-permit API guard. Shared `SafeDnsResolver` blocks loopback, private, link-local, metadata, and DNS-rebound targets across redirects.

## Roles, groups & audit log

Testlab enforces a **4-tier RBAC** model:

| Capability | Viewer | Member | Operator | Admin |
| --- | --- | --- | --- | --- |
| View permitted machines, metrics, recordings, images, and visible software | yes | yes | yes (all machines) | yes (all machines) |
| Browser console | view-only (input dropped server-side) | full on controllable machines; view-only on `view` shares | full on own/shared; view-only otherwise | full on any machine |
| Create/manage own machines, snapshots, own API tokens, and shareable User packs/profiles/runbooks | no (`403`) | yes | yes | yes |
| Manage nodes, images, Global packs/profiles/runbooks, webhooks, lifecycle, retention, and system health | no | no | yes | yes |
| Manage users, roles, invites, password resets, groups, default quotas, ownership transfer, and audit log | no | no | no | yes |
| Resource quota | n/a | enforced | enforced | exempt (node RAM admission still applies) |

### Groups / Projects

Admins create project or team groups under **Admin → Team → Groups** (with optional group-wide vCPU, RAM, disk, and running-machine caps) and assign **Manager** or **Member** roles within each group. Group managers can add or remove members in their group. Groups scope both [machine visibility](/docs/machines/sharing/) and [Software sharing](/docs/packs/profiles/); `labctl groups` lists groups for scripts (`lab:read`).

Every mutation (machines, transfers, snapshots, nodes, groups, packs, secret reveals, auth/sessions, API tokens, webhooks, retention, settings, automatic cleanup) is recorded in the **Audit log** under **Admin → System → Audit log** (retained 1 year by default; configurable 30–3650 days under **Admin → System → Lifecycle & retention**).
