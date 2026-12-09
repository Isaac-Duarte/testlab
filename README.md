# Testlab

Self-hosted portal for test machines: people create Windows and Linux VMs from base images, use them in the browser, snapshot and reset them, and install the ControlUp agent from agent profiles. One host, reached over Tailscale.

> Status: under construction. See [docs/BACKLOG.md](docs/BACKLOG.md). User and admin docs: `/docs/` on any Testlab (source in `docs-site/`).

## Quick start (host admin)
```sh
cargo run -p labctl -- doctor     # checks KVM, libvirt, Tailscale, disk; a "Fix:" for anything red
deploy/install.sh --dry-run       # what the install would do
sudo deploy/install.sh            # build, install, start, publish on the tailnet
```
Open the printed address (like `https://testlab.example.ts.net:7610`) first: the first person to sign in becomes the admin. Everyone else just opens it from the tailnet; there are no accounts. Upgrade: `git pull && sudo deploy/install.sh`.

## Layout
| Path | What |
|---|---|
| `crates/lab-core` | Domain model + `Provider` trait (the contract every backend implements) |
| `crates/lab-libvirt` | KVM/libvirt backend |
| `crates/labd` | Daemon: JSON API, jobs, auth; serves the web UI and the docs |
| `crates/labctl` | CLI + `doctor` |
| `web/` | SvelteKit UI (types in `web/src/lib/api/types` are generated from Rust); browser tests in `web/e2e` |
| `docs-site/` | Astro Starlight docs, served at `/docs/` (in-app Help stays at `/help`) |
| `deploy/` | install.sh, systemd unit, guacd |
| `docs/` | Backlog, ADRs, [voice and copy guide](docs/voice.md), storage and agent notes |

## Dev checks (must pass before merge)
```sh
./ci.sh            # Rust, web, docs build, browser tests
./ci.sh --no-e2e   # without the browser tests
```
