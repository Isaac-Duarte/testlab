---
title: Access, tokens and roles
description: How people sign in through Cloudflare Access, scoped API tokens for CLI and remote MCP, and what admins can do.
---

## Signing in (Cloudflare Access)

Human browser sessions sign in through **Cloudflare Access** — there are no separate Testlab passwords.

When someone opens the portal (for example `https://testlab.example.com`), Cloudflare Access authenticates them and passes a signed JWT in `Cf-Access-Jwt-Assertion`. `labd` verifies the JWT signature (RS256) against your team's Cloudflare Access JWKS (`https://<team>.cloudflareaccess.com/cdn-cgi/access/certs`, cached for 24 hours with a 60-second refresh cooldown on key rotation), checks `iss`, `aud`, `exp`/`iat`/`nbf`, requires `type == "app"` with a non-empty `sub` and `email`, and checks the email against `[auth.cloudflare_access].allowed_emails` in `/etc/labd/labd.toml`.

Recommended Cloudflare Access layout (two applications on one 1st-level subdomain):

- **`testlab.example.com`** — Web UI, `/docs/*`, `/api/*`, `/api/events`, `/api/console/ws`:
  - **Allow** policy for your team's emails / IdP (24h–168h session duration).
  - **Service Auth** policy for a `labctl` Service Token if people run `labctl` remotely.
- **`testlab.example.com/mcp`** (optional, recommended for least privilege) — remote MCP:
  - **Service Auth** policy for a dedicated MCP Service Token (cannot reach the web UI or `/api/*` at the edge).

Cloudflare Service Token JWTs have no human `sub` or `email`, so `labd` never allows a Service Token to authenticate as a human browser session.

Who can't sign in to the browser UI:

- anyone whose email is not listed in `[auth.cloudflare_access].allowed_emails` (`403`);
- anyone opening `http://127.0.0.1:7610` directly on the host (`401`: loopback carries no Cloudflare Access JWT);
- requests whose `Host` or `Origin` does not match `allowed_hosts` / `public_origin` (`403`).

## Scoped API tokens (CLI and remote MCP)

`labctl` and remote MCP clients (`POST /mcp`) authenticate with **scoped Bearer API tokens** (`Authorization: Bearer lab_...`). When Testlab sits behind Cloudflare Access, clients also send Cloudflare Access Service Token headers (`CF-Access-Client-Id` and `CF-Access-Client-Secret`) to pass the edge gate.

Create and revoke tokens either from the web portal (requires a human Cloudflare Access session) or on the host:

```sh
# Scoped token for remote MCP (restricts machines to the `claude-` prefix):
sudo -u labd labd --config /etc/labd/labd.toml token create \
  --user you@example.com \
  --name claude-code-mcp \
  --scopes lab:read,lab:vm,lab:agent,lab:guest \
  --prefix claude- \
  --expires-days 90

# Scoped token for labctl CLI:
sudo -u labd labd --config /etc/labd/labd.toml token create \
  --user you@example.com \
  --name labctl-laptop \
  --scopes lab:read,lab:vm,lab:agent,lab:guest

# List or revoke tokens on the host:
sudo -u labd labd --config /etc/labd/labd.toml token list
sudo -u labd labd --config /etc/labd/labd.toml token revoke <id-or-prefix>
```

Run `labd token ...` as `sudo -u labd` so SQLite WAL files stay owned by `labd`. Token secrets are shown **once**; `labd` stores only their SHA-256 hash and checks expiry and revocation on every request.

### Token scopes and guardrails

| Scope | Allows |
|---|---|
| `lab:read` | Read machines, snapshots, jobs, capacity, catalog, images, network conditions, agent profiles (names/methods), agent status, and guest agent readiness (`wait-guest` / `guest_wait`) |
| `lab:vm` | Create (single or batch), start, stop, reboot, resize, rename, share, delete, set expiry (`set_expiry`), toggle keep-running (`keep_running`), cancel jobs (`cancel_job`), snapshot/revert, set network conditions, and build custom base images |
| `lab:agent` | Install, check, collect logs, and uninstall the ControlUp agent |
| `lab:guest` | Run guest commands (`exec`, including `shell` and `interactive` desktop sessions), transfer files (`cp`), capture screenshots (including grid/crop), inspect desktop UI trees (`ui-tree`), read/write the guest clipboard (`clipboard`), unlock the console desktop (`unlock`), send keyboard input (`send-keys`), and send pointer input (`mouse`) |

- **Server-enforced prefix (`--prefix`):** when set, `labd` refuses to create, view, or touch machines whose name does not start with that prefix, and always hides imported VMs.
- **Human-only routes (always `403` for Bearer tokens, even for an admin's token):** `/api/tokens*`, `/api/users/*`, `/api/team/*`, `PATCH /api/host*`, `PUT /api/settings/*`, `/api/audit`, agent profile mutations, registration-code reveals, installer uploads/downloads, guest logins (`/api/machines/{id}/login`), browser consoles (`/api/machines/{id}/console`, `/api/console/ws`), archive/restore, and image library mutations (except `make-image` under `lab:vm`).
- **No fallback:** Bearer tokens never fall back to Cloudflare Access. `/mcp` `401` responses include `WWW-Authenticate: Bearer`.

See [labctl, doctor and MCP](/docs/admin/labctl/) for configuring `labctl` and Claude Code.

## HTTP and host security controls

`labd` applies defense-in-depth headers and runtime guards on every deployment:

- **Three-profile `Content-Security-Policy`:**
  - `/api/*` and `/mcp`: `default-src 'none'; frame-ancestors 'none'; sandbox` plus `Cache-Control: no-store` (`no-cache, no-store` on SSE) so decrypted passwords, registration codes, and minted Bearer secrets are never cached.
  - Web UI (`/`): strict `script-src 'self' 'sha256-...'` hashed from SvelteKit's bootstrap script at startup (theme initialization is loaded from static `/theme-init.js`, with zero `'unsafe-inline'` scripts) and `connect-src 'self' wss:` when `public_origin` uses `https://`.
  - Built-in docs (`/docs/*`): Starlight + Pagefind WASM policy (`'wasm-unsafe-eval'`) with `frame-ancestors 'none'`.
- **Browser isolation headers:** `Permissions-Policy`, `Cross-Origin-Opener-Policy: same-origin`, `Cross-Origin-Resource-Policy: same-origin`, `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, and `Referrer-Policy: no-referrer`.
- **WebSocket & CSRF protection:** when `public_origin` is configured, `/api/console/ws` requires a present, exact-matching `Origin` header (`403` if missing or mismatched), and cookie-backed mutations reject `Sec-Fetch-Site: cross-site`.
- **Bounded concurrency & rate limits:** hard caps fail fast with `503` (256 in-flight HTTP requests, 32 active `/api/events` SSE streams, 16 active `/api/console/ws` consoles), paired with per-IP auth failure limits and per-actor `create_machine` / `guest_exec` limits.
- **Outbound download SSRF guard:** agent installer and image downloads require `https://` and block loopback, private, link-local, metadata, and DNS-rebound IP addresses across redirects.
- **Host file & service isolation:** `labd` and `deploy/install.sh` enforce `0600` permissions on `labd.sqlite`, `-wal`, and `-shm` (matching `/etc/labd/key`), and `labd.service` runs hardened with `PrivateDevices=yes`, `ProtectSystem=strict`, `NoNewPrivileges`, and `CAP_NET_ADMIN` only.

## Roles

| | Member | Admin |
|---|---|---|
| Create machines, use own and shared ones | yes | yes |
| Use and change **any** machine | no | yes |
| Quota | yes | none (the RAM reserve still applies) |
| Images: download, add, build, delete | no | yes |
| Agent profiles, registration codes | no | yes |
| Team and capacity: roles, quotas, team defaults, RAM reserve, automatic cleanup, audit log | no | yes |
| Edit the Help page's team contact | no | yes |

**The first allowlisted person to sign in becomes the admin** (or the first user created via `labd token create` on an empty database). Admins make others admin on **Team and capacity → People and quotas → Edit → Role**. Testlab always keeps at least one admin, and you can't change your own role.

If the wrong person became admin (say, a test login on the same data folder), see [troubleshooting](/docs/admin/troubleshooting/).

## Audit log

Everything that changes something (machines, snapshots, API tokens, settings, roles, code reveals, automatic deletions and stops) is in the audit log on **Team and capacity**, with who, when, and how they authenticated (`cf_access` or `api_token`, including token name and MCP client when applicable).

It's kept for a year by default. Change that on **Team and capacity → Team defaults → Change** (30 to 3650 days, or `PATCH /api/team/settings`); labd deletes older entries in its background pass, once a minute.
