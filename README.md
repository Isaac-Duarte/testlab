# Testlab

Self-hosted portal where your team creates and uses test machines (Windows, Linux, ChromeOS Flex, GPU Linux desktops, macOS) from a browser, with one-click ControlUp agent install.

> Status: under construction. See [docs/BACKLOG.md](docs/BACKLOG.md).

## Quick start (host admin)
```sh
cargo run -p labctl -- doctor     # checks KVM, libvirt, GPU, disk — tells you how to fix anything red
cargo run -p labd                 # starts the portal (dev)
```
Teammates just open the portal URL over Tailscale; there's no account to create.

## Layout
| Path | What |
|---|---|
| `crates/lab-core` | Domain model + `Provider` trait (the contract every backend implements) |
| `crates/lab-libvirt` | KVM/libvirt backend |
| `crates/labd` | Daemon: JSON API, jobs, auth, serves the web UI |
| `crates/labctl` | CLI + `doctor` |
| `web/` | SvelteKit UI (types in `web/src/lib/api/types` are generated from `lab-core`) |
| `site/` | Astro Starlight docs, served at `/help` |
| `docs/` | Backlog, ADRs, [voice and copy guide](docs/voice.md) |

## Dev checks (must pass before merge)
```sh
./ci.sh
```
