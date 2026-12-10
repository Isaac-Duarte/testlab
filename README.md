# Testlab

Self-hosted portal for test machines: people create Windows and Linux VMs from base images, use them in the browser, snapshot and reset them, and install the ControlUp agent from agent profiles. One host, published over a Cloudflare Tunnel with Cloudflare Access for browser sessions and scoped API tokens for `labctl` and remote MCP (`/mcp`).

> System design: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md). Deployment guide: [deploy/README.md](deploy/README.md). User and admin docs: `/docs/` on any Testlab (source in `docs-site/`).

## Quick start (host admin)
```sh
cargo run -p labctl -- doctor     # checks KVM, libvirt, Cloudflare Access, disk; a "Fix:" for anything red
deploy/install.sh --dry-run       # what the install would do
sudo deploy/install.sh \
  --public-url https://testlab.example.com \
  --cf-team-domain <team>.cloudflareaccess.com \
  --cf-aud <app-aud-tag> \
  --allowed-email you@example.com \
  --tunnel-token-file /path/to/tunnel-token
```
Open the configured address (like `https://testlab.example.com`) and sign in through Cloudflare Access: the first allowlisted person to sign in becomes the admin. For `labctl` and Claude Code remote MCP (`https://testlab.example.com/mcp`), mint scoped Bearer API tokens from the web portal or on the host with `sudo -u labd labd token create`. Upgrade: `git pull && sudo deploy/install.sh`. See [deploy/README.md](deploy/README.md) for Cloudflare Tunnel/Access setup, exposure options, backups, and troubleshooting.

## Layout
| Path | What |
|---|---|
| `crates/lab-core` | Domain model + `Provider` trait (the contract every backend implements) |
| `crates/lab-libvirt` | KVM/libvirt backend |
| `crates/lab-guac` | Guacamole client for browser consoles |
| `crates/lab-mcp` | Shared MCP protocol, schema, and 40 tools used by `labd` (`/mcp`) and `labctl mcp` |
| `crates/labd` | Daemon: JSON API, Streamable HTTP `/mcp`, jobs, Cloudflare Access + scoped token auth; serves the web UI and the docs |
| `crates/labctl` | CLI + `doctor` + local stdio `mcp` |
| `web/` | Svelte 5 + SvelteKit 3 static SPA (`ts-rs` types in `web/src/lib/api/types`); Vitest unit tests and Playwright E2E in `web/e2e` |
| `docs-site/` | Astro Starlight docs, served at `/docs/` (in-app Help stays at `/help`) |
| `deploy/` | [Deployment guide](deploy/README.md), `install.sh`, systemd units (`labd`, `cloudflared-testlab`), `guacd` |
| `docs/` | [Architecture](docs/ARCHITECTURE.md), ADRs, [voice and copy guide](docs/voice.md), [storage](docs/storage.md) and [agent install](docs/controlup-agent-install.md) notes |

## Dev checks (must pass before merge)
```sh
./ci.sh            # Rust, web (Prettier, ESLint, svelte-check, Vitest, build), docs, Playwright E2E
./ci.sh --no-e2e   # same without Playwright browser tests
just ci-all        # Rust + web + docs gates via justfile (see `just --list` for web-ci, docs-ci, gen-types)
```
