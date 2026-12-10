# ADR-0001: Stack

**Decision:** Rust backend (axum, tokio, sqlx/SQLite, `virt` libvirt bindings, bollard), SvelteKit SPA UI (adapter-static, TypeScript, shadcn-svelte, TanStack Query) embedded into the `labd` binary with rust-embed, Astro Starlight docs at `/docs/` (first planned at `/help`). Auth via Tailscale identity (LocalAPI whois). Consoles: labd tunnels the Guacamole protocol to a `guacd` container, and the browser uses guacamole-common-js. GPU Linux desktops use Selkies containers (NVENC/WebRTC).

*(Auth superseded by [ADR-0006](0006-cloudflare-access-and-remote-mcp.md): Tailscale LocalAPI whois was replaced with Cloudflare Tunnel, Cloudflare Access JWT verification, scoped Bearer API tokens, and native Streamable HTTP `/mcp`.)*

**Why:** one deployable binary, typed contract Rust→TS (ts-rs + utoipa), and a rich interactive UI for non-experts. No Java webapp, and no Node at runtime.

**Contract rule:** `lab-core` types and the `Provider` trait are owned by the PM. Work packages must not change them without an ADR/PM sign-off.
