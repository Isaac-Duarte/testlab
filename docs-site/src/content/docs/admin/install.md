---
title: Install and upgrade
description: Install Testlab on a Linux host with KVM, expose it over a Cloudflare Tunnel, and upgrade it.
---

One host runs everything: `labd` (the API, Streamable HTTP `/mcp`, web UI and these docs, one binary), `guacd` (browser consoles, a Docker container), `cloudflared-testlab.service` (outbound Cloudflare Tunnel), and the machines (KVM/libvirt).

## Before you start

The host needs KVM, libvirt, Docker with the Compose plugin, `cloudflared` (unless using `--expose caddy` or `--expose none`), and for building from source: Rust (cargo) and Node.js (npm >= 24). Check host readiness first:

```sh
cargo run -p labctl -- doctor
```

Every red line comes with a `Fix:`. See [labctl doctor](/docs/admin/labctl/#labctl-doctor).

## Cloudflare Tunnel and Access setup

Use a single **1st-level** subdomain (for example `testlab.example.com`) so Cloudflare Free Universal SSL (`*.example.com`) covers it without a paid certificate add-on and browser consoles and SSE stay same-origin:

1. **Cloudflare Tunnel:** Create a remotely managed tunnel routing `testlab.example.com` → `http://127.0.0.1:7610` (fallback `http_status:404`), create a proxied DNS CNAME pointing `testlab.example.com` at `<tunnel-id>.cfargotunnel.com`, and save the tunnel token to a `0600` file on the host.
2. **Cloudflare Access:** Create a self-hosted application for `testlab.example.com` with an **Allow** policy for your team's emails (and optionally a **Service Auth** policy for `labctl`), plus an optional path application on `testlab.example.com/mcp` with a dedicated **Service Auth** policy for remote MCP clients. Copy the team domain (`<team>.cloudflareaccess.com`) and the web application's `AUD` tag.

See [access, tokens and roles](/docs/admin/access/) for how `labd` verifies Cloudflare Access JWTs and scopes API tokens.

## Install

```sh
git clone <repo> testlab && cd testlab
deploy/install.sh --dry-run      # shows every step and command, changes nothing
sudo deploy/install.sh \
  --public-url https://testlab.example.com \
  --cf-team-domain <team>.cloudflareaccess.com \
  --cf-aud <app-aud-tag> \
  --allowed-email you@example.com \
  --tunnel-token-file /path/to/tunnel-token
```

(`--tunnel-token-file` accepts a raw single-line token or a `0600` env file containing `TUNNEL_TOKEN=...` or `CF_TUNNEL_TOKEN=...`. On an interactive terminal with no existing `/etc/labd/labd.toml`, `install.sh` prompts for any omitted Cloudflare Access values.)

The installer builds the web UI, the docs and the binaries (as you, not root), runs `labctl doctor`, then installs and starts:

| What | Where |
|---|---|
| `labd`, `labctl` | `/usr/local/bin/` |
| Config (created from the example only if absent) | `/etc/labd/labd.toml` |
| Encryption key for registration codes and machine passwords (created once, never replaced) | `/etc/labd/key` |
| Database, machine disks, base images | `data_dir` in the config |
| Service, as system user `labd` (in group `libvirt`) | `labd.service` |
| Firewall rules so machines get internet with Docker installed | `testlab-docker-user.service` |
| guacd container | `testlab-guacd`, on `127.0.0.1:4822` |
| Cloudflare Tunnel service + secret env file (`0600 root:root`) | `cloudflared-testlab.service` + `/etc/cloudflared/testlab.env` |

Both `install.sh` and `labd` enforce `0600` permissions on the SQLite database files, and `labd.service` runs hardened with `PrivateDevices=yes`, `ProtectSystem=strict`, and `CAP_NET_ADMIN` only.

Open `https://testlab.example.com` and sign in through Cloudflare Access. **The first allowlisted person to sign in becomes the admin.** Then [back up the key](/docs/admin/backups/) and mint scoped API tokens for `labctl` and remote MCP ([access, tokens and roles](/docs/admin/access/#scoped-api-tokens-cli-and-remote-mcp)).

Options: `--user NAME`, `--expose cloudflared|caddy|none`, `--public-url URL`, `--tunnel-token-file PATH`, `--cf-team-domain DOMAIN`, `--cf-aud AUD`, `--allowed-email EMAIL`, `--skip-build`, `--skip-doctor`, `--force`, `--destdir DIR` (test into a fake root). `deploy/install.sh --help` explains each.

Each step checks what's already there, so re-running is safe. If a step fails, fix what it says and run it again.

## Upgrade

```sh
git pull && sudo deploy/install.sh
```

Your `/etc/labd/labd.toml`, `/etc/labd/key`, and `/etc/cloudflared/testlab.env` are kept untouched; the new example config goes to `/usr/local/share/testlab/labd.example.toml` for comparison. Database changes are applied when labd starts.

labd restarts during the upgrade. Jobs running at that moment (creating a machine, a build) fail with "try again", so upgrade when nobody is creating machines. Running machines keep running.

## After changing storage settings

After changing `data_dir`, `library_dir`, `archive_dir` or their `*_mount` in `labd.toml`, run `sudo deploy/install.sh --skip-build`: labd may only write where the service allows. See [storage](/docs/admin/storage/).

## Uninstall

```sh
sudo /usr/local/share/testlab/uninstall.sh           # keeps config, data and machines
sudo /usr/local/share/testlab/uninstall.sh --purge   # also /etc/labd, data_dir and user labd
```

Uninstall stops and removes `cloudflared-testlab.service` and `/etc/cloudflared/testlab.env` if present (never touching any other `cloudflared` service). It never stops or deletes a machine. `--purge` refuses while any Testlab machine still exists.

## Configuration

`/etc/labd/labd.toml`; every top-level key can also be set as `LABD_<KEY>` in the environment. Unknown keys are refused. The keys you're most likely to change:

| Key | Default | |
|---|---|---|
| `listen` | `127.0.0.1:7610` | Where labd listens. Keep it on loopback; `cloudflared` (or Caddy) fronts it. |
| `allowed_hosts` | *(unset)* | Allowed HTTP `Host` header values (DNS rebinding defense), e.g. `["testlab.example.com", "127.0.0.1:7610"]`. |
| `public_origin` | *(unset)* | Exact browser `Origin` allowed on `/api/*`, `/mcp`, and `/api/console/ws`, e.g. `"https://testlab.example.com"`. |
| `[auth.cloudflare_access]` | *(required in prod)* | `team_domain`, `aud` (list of Access app AUD tags), and `allowed_emails` (mandatory non-empty allowlist). |
| `data_dir` | `/srv/controlup/testlab-data` | Fast disk: machine disks, base images, database. |
| `library_dir`, `archive_dir` | inside `data_dir` | ISOs; archives. See [storage](/docs/admin/storage/). |
| `memory_reserve_mib` | `16384` | Starting RAM reserve; admins change it on Team and capacity. |
| `key_file` | `/etc/labd/key` | Encryption key. |
| `guacd_addr` | `127.0.0.1:4822` | The console service. |
| `stop_timeout_secs` | `180` | How long Stop waits for a clean shutdown. |
| `import_existing_vms` | `false` | Show VMs that were on the host before Testlab (read only). |
| `secure_boot_keys` | `true` | New Windows machines boot with Secure Boot enforced (Microsoft's keys). See [Secure Boot](/docs/images/catalog/#secure-boot). |

The commented example lists every key. `dev_user` and `dev_fake_provider` are for development only; the installer refuses to go live with them set.
