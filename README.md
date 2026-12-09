# Testlab

Self-hosted portal for test machines: people create Windows and Linux VMs from base images, use them in the browser, snapshot and reset them, and install the ControlUp agent from agent profiles. One host, reached over Tailscale.

> System design: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md). Deployment guide: [deploy/README.md](deploy/README.md). User and admin docs: `/docs/` on any Testlab (source in `docs-site/`).

## Quick start (host admin)
```sh
cargo run -p labctl -- doctor     # checks KVM, libvirt, Tailscale, disk; a "Fix:" for anything red
deploy/install.sh --dry-run       # what the install would do
sudo deploy/install.sh            # build, install, start, publish on the tailnet
```
Open the printed address (like `https://testlab.example.ts.net:7610`) first: the first person to sign in becomes the admin. Everyone else just opens it from the tailnet; there are no accounts. Upgrade: `git pull && sudo deploy/install.sh`. See [deploy/README.md](deploy/README.md) for exposure options, backups, and troubleshooting.

## Layout
| Path | What |
|---|---|
| `crates/lab-core` | Domain model + `Provider` trait (the contract every backend implements) |
| `crates/lab-libvirt` | KVM/libvirt backend |
| `crates/lab-guac` | Guacamole client for browser consoles |
| `crates/labd` | Daemon: JSON API, jobs, auth; serves the web UI and the docs |
| `crates/labctl` | CLI + `doctor` |
| `web/` | Svelte 5 + SvelteKit 3 static SPA (`ts-rs` types in `web/src/lib/api/types`); Vitest unit tests and Playwright E2E in `web/e2e` |
| `docs-site/` | Astro Starlight docs, served at `/docs/` (in-app Help stays at `/help`) |
| `deploy/` | [Deployment guide](deploy/README.md), `install.sh`, systemd unit, `guacd` |
| `docs/` | [Architecture](docs/ARCHITECTURE.md), ADRs, [voice and copy guide](docs/voice.md), [storage](docs/storage.md) and [agent install](docs/controlup-agent-install.md) notes |

## Dev checks (must pass before merge)
```sh
./ci.sh            # Rust, web (Prettier, ESLint, svelte-check, Vitest, build), docs, Playwright E2E
./ci.sh --no-e2e   # same without Playwright browser tests
just ci-all        # Rust + web + docs gates via justfile (see `just --list` for web-ci, docs-ci, gen-types)
```
