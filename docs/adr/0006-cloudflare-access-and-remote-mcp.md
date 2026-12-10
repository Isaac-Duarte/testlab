# ADR-0006: Cloudflare Tunnel, Cloudflare Access, Scoped API Tokens, and Remote HTTP MCP

**Status:** Accepted (supersedes the Tailscale auth decision in [ADR-0001](0001-stack.md)).

## Context

Testlab originally relied on Tailscale (`tailscale serve` + `tailscaled` LocalAPI `whois` over a Unix socket) for both network reachability and user identity. That forced every browser, CLI user, and AI agent to join the tailnet, prevented native remote HTTP MCP access from clients like Claude Code, and offered no scoped non-human credentials.

## Decision

1. **Ingress: Cloudflare Tunnel (`cloudflared`) on a single 1st-level subdomain.**
   - `labd` stays bound to `127.0.0.1:7610` and `guacd` to `127.0.0.1:4822`; no inbound ports are opened on the host.
   - `deploy/install.sh` defaults to `--expose cloudflared` (`cloudflared-testlab.service`, hardened systemd unit loading `TUNNEL_TOKEN` from a `0600` env file), keeping `--expose caddy` and `--expose none` as alternatives.
   - One 1st-level subdomain (e.g. `testlab.example.com`) serves `/`, `/api/*`, `/docs/*`, and `/mcp` so Cloudflare Free Universal SSL covers it and the SvelteKit SPA, SSE (`/api/events`), and Guacamole WebSocket (`/api/console/ws`) stay same-origin.

2. **Dual-layer authentication (`crates/labd/src/auth.rs`, `db/tokens.rs`).**
   - **Human browser sessions (Cloudflare Access):** `labd` verifies `Cf-Access-Jwt-Assertion` directly using `aws-lc-rs` (RS256) against `https://<team>.cloudflareaccess.com/cdn-cgi/access/certs` (24-hour JWKS cache with a 60-second refresh cooldown on unknown `kid`). It enforces `alg == "RS256"`, `iss`, `aud`, `exp`/`iat`/`nbf` (60s leeway), `type == "app"`, non-empty `sub` and `email`, and a mandatory `allowed_emails` allowlist (`403` for unlisted emails). Because Cloudflare Access Service Token JWTs have no human `sub`/`email`, a Service Token can never impersonate a human user in `labd`.
   - **CLI (`labctl`) and remote MCP (`/mcp`) clients (scoped Bearer API tokens):** Tokens (`lab_<8hex>_<secret>`) are minted from the web portal (human session only) or on the host via `labd token create`, stored as SHA-256 hashes, verified in constant time, and checked for revocation/expiry on every request. Bearer authentication never falls back to Cloudflare Access. Tokens carry explicit scopes (`lab:read`, `lab:vm`, `lab:agent`, `lab:guest`), an optional server-enforced `machine_prefix` (blocking access to non-prefixed or imported VMs), and are hard-blocked (`403`) from admin, token-management, console, guest-login, registration-code reveal, archive/restore, and image-mutation endpoints.
   - **Edge defense-in-depth:** Cloudflare Access Service Tokens gate `/api/*` (`labctl`) and `/mcp` (dedicated path app `testlab.example.com/mcp`) at the Cloudflare edge before traffic reaches the tunnel.

3. **Native Streamable HTTP `/mcp` via shared `crates/lab-mcp`.**
   - MCP protocol handling, schema definitions, and all 30 tools live in `crates/lab-mcp` behind an `ApiTransport` trait.
   - `labd` mounts `POST /mcp` (Bearer token only; `GET`/`DELETE` return `405`; notifications return `202`) using an in-process `tower::ServiceExt::oneshot` adapter against `api::protected_routes`, guaranteeing zero RBAC, validation, or audit-log drift from the REST API.
   - `labctl mcp` remains a thin stdio wrapper over `lab-mcp` using `reqwest`.
   - To avoid Cloudflare's 100-second idle timeout on long-running tools (`create_machine`, `make_base_image`, `wait_for_job`), `POST /mcp` streams `text/event-stream` with 15-second `: keep-alive` comments when the client sends `Accept: text/event-stream`, and caps synchronous waits at 60 seconds for JSON-only clients.

4. **Origin HTTP hardening and rate limiting.**
   - `labd` enforces an explicit `Host` allowlist (`allowed_hosts`), exact `Origin` matching (`public_origin`), `Sec-Fetch-Site: cross-site` rejection on cookie-backed mutations, response security headers (`X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`), authenticated `/api/openapi.json`, minimal unauthenticated `/api/health`, explicit request body caps (`1 MiB` default, `24 MiB` on `files/push`, `100 MiB` on installer upload), and in-memory token-bucket rate limits for auth failures, `create_machine`, and `guest_exec`.

## Consequences

- Tailscale (`tailscaled`, `tailscale serve`, `WhoIs`, `trusted_proxies`) is removed completely from `labd`, `labctl`, `deploy/`, `web/`, and docs.
- Browser consoles, SSE, and remote MCP work from any network with zero client VPN software.
- Clients like Claude Code connect directly to `https://testlab.example.com/mcp` using a local `headersHelper` script that keeps both the Cloudflare Service Token and `lab_...` Bearer token outside repository config files.
- Uploading agent installers larger than 100 MiB through the browser hits Cloudflare Free's body limit; admins use the host-side download endpoint (`POST /api/agent-profiles/{id}/installers/{os}/download`) instead.
