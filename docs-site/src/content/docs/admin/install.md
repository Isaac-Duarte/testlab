---
title: Install and upgrade
description: Deploy the Testlab control plane with Docker Compose (PostgreSQL 17, guacd, Caddy auto-TLS) or bare-metal labd init, then join lab-node workers.
---

Testlab separates the **central control plane (`labd`)** from **compute worker nodes (`lab-node`)**. `labd` has zero `libvirt`, `qemu-img`, `xorriso`, or `CAP_NET_ADMIN` dependencies and runs cleanly in Docker Compose or native systemd.

![Testlab Distributed Topology](/docs/images/distributed-topology.svg)

## Option 1: Docker Compose (recommended)

`deploy/compose.yaml` launches four tightly coupled services (plus optional `cloudflared`):

| Service | Image | Role |
| --- | --- | --- |
| `labd` | `ghcr.io/isaac-duarte/labd:latest` | Pure controller (reads `/run/secrets/labd_key`, plus `/run/secrets/labd_artifacts_secret_access_key` via `deploy/compose.r2.yaml` when R2 is enabled, binds `127.0.0.1:7610`) |
| `postgres` | `postgres:17-alpine` | Primary PostgreSQL 17 database (`postgres_data` volume) |
| `guacd` | `guacamole/guacd:1.6.0` | Browser console proxy using `network_mode: service:labd` (zero host networking) |
| `caddy` | `caddy:2-alpine` | Automatic Let's Encrypt HTTPS on ports `80`/`443` (`deploy/labd.Caddyfile`) |
| `cloudflared` *(optional)* | `cloudflare/cloudflared:latest` | Enabled only with `--profile cloudflared` for CGNAT / no inbound port 443 |

### 1. Configure environment and encryption key

```sh
git clone https://github.com/Isaac-Duarte/testlab.git && cd testlab
cp deploy/.env.example deploy/.env && chmod 600 deploy/.env
$EDITOR deploy/.env   # set TESTLAB_DOMAIN, POSTGRES_PASSWORD, and optional R2 settings

# Generate the 32-byte ChaCha20-Poly1305 SecretBox key (mounted via Docker secrets, never env vars;
# keep mode 0600 and readable by container UID/GID 10001 — e.g. `sudo chown 10001:10001` on Linux):
mkdir -p deploy/secrets && chmod 700 deploy/secrets
od -An -tx1 -N32 /dev/urandom | tr -d ' \n' > deploy/secrets/labd_key
printf '\n' >> deploy/secrets/labd_key
chmod 600 deploy/secrets/labd_key
```

Back up `deploy/secrets/labd_key` together with PostgreSQL. See [Backups](/docs/admin/backups/).

### 2. Start the stack and complete first-boot setup

```sh
# LocalFS default:
docker compose -f deploy/compose.yaml up -d

# Or, with Cloudflare R2 artifact storage (mounts deploy/secrets/labd_artifacts_secret_access_key):
docker compose -f deploy/compose.yaml -f deploy/compose.r2.yaml up -d
# (or set COMPOSE_FILE=deploy/compose.yaml:deploy/compose.r2.yaml)

docker compose -f deploy/compose.yaml logs -f labd
```

For Cloudflare R2 secret setup, CORS, and lifecycle rules, see [Storage and Cloudflare R2](/docs/admin/storage/).

Open the one-time admin bootstrap URL printed in the startup logs (`https://<TESTLAB_DOMAIN>/bootstrap#token=...`) to create the initial admin account.

### 3. Optional exposure modes

- **Cloudflare Tunnel (`--profile cloudflared`):** Set `CF_TUNNEL_TOKEN` (and optional `LABD_CF_*` vars for Cloudflare Access) in `deploy/.env`, route `https://<TESTLAB_DOMAIN>` → `http://labd:7610`, and start without `caddy` so ports 80/443 stay unbound: `docker compose -f deploy/compose.yaml --profile cloudflared up -d postgres labd guacd cloudflared`.
- **Bring-your-own reverse proxy or Tailscale:** Start `docker compose -f deploy/compose.yaml up -d postgres labd guacd` and proxy to `127.0.0.1:7610` with WebSocket support and unbuffered SSE.

### 4. Join compute worker nodes

Enroll one or more Linux KVM or Apple Silicon macOS nodes (including a co-located KVM worker on the same host via `http://127.0.0.1:7610`). See [Multi-node compute fleet](/docs/admin/nodes/).

## Option 2: Bare-metal controller (`labd init` & `deploy/install.sh`)

Prepare PostgreSQL 17 and run either the interactive wizard or the scripted installer:

```sh
# Interactive wizard (controller + auto-enrolled local KVM node, or controller-only):
sudo labd init --all-in-one
sudo labd init --controller

# Or scripted install:
deploy/install.sh --dry-run
sudo deploy/install.sh \
  --public-url https://testlab.example.com \
  --database-url postgres://testlab:<password>@127.0.0.1:5432/testlab
```

`deploy/install.sh` installs pure-controller `labd` and `labctl` into `/usr/local/bin/`, creates `/etc/labd/labd.toml` (`0640`) and `/etc/labd/key` (`0600`), configures hardened `labd.service` (no `libvirt` group, no `CAP_NET_ADMIN`, `After=postgresql.service`), starts loopback `guacd` when Docker is present, copies a ready-to-use Caddy snippet to `/usr/local/share/testlab/labd.Caddyfile` (with setup instructions), and optionally configures `cloudflared` (`--expose cloudflared`).

### Uninstall (bare metal)

```sh
sudo /usr/local/share/testlab/uninstall.sh          # keeps /etc/labd and data_dir
sudo /usr/local/share/testlab/uninstall.sh --purge  # deletes /etc/labd, data_dir, and user labd
```

`uninstall.sh` never touches VMs, PostgreSQL databases, R2 buckets, or a co-located `lab-node` worker (run `sudo lab-node leave` separately to remove a worker).

## Upgrade

Always upgrade in **controller-first order**: upgrade `labd` first, then update `lab-node` compute workers. Existing Protocol v2 workers remain connected while `labd` restarts and can be updated immediately afterward.

1. **Upgrade `labd` (Docker Compose):**
   ```sh
   docker compose -f deploy/compose.yaml pull
   docker compose -f deploy/compose.yaml up -d
   # Include `-f deploy/compose.r2.yaml` (or set COMPOSE_FILE) if Cloudflare R2 is enabled.
   ```
   **Or bare metal:**
   ```sh
   git pull && sudo deploy/install.sh
   ```
2. **Publish signed worker binaries (self-hosted, zero CI):** Build and Minisign-sign `lab-node` locally with `deploy/release-node.sh` and upload via **Admin → Nodes → Updates** (`/admin/nodes?tab=updates`) or `labd node release import <binary> <minisig>` (or host on GitHub Releases). See [Self-hosted releases (zero CI)](/docs/admin/nodes/#self-hosted-releases-zero-ci).
3. **Update `lab-node` workers:** Trigger one-click per-node or rolling fleet updates from **Admin → Nodes**, enable opt-in automatic updates under **Admin → Nodes → Updates**, or run `sudo lab-node upgrade --version <semver>` manually on hosts where remote updates are disabled. See [Controller-managed worker updates](/docs/admin/nodes/#controller-managed-worker-updates).

PostgreSQL schema migrations apply automatically on `labd` startup. Upgrading restarts `labd`, interrupting in-flight jobs while leaving running VMs untouched on worker nodes.

## Key configuration (`labd.toml` / `LABD_*`)

| Key | Default | Purpose |
| --- | --- | --- |
| `listen` | `127.0.0.1:7610` | Listener address fronted by Caddy or proxy |
| `database_url` | *(required)* | PostgreSQL 17 connection URL |
| `key_file` | `/etc/labd/key` | Mode `0600` 32-byte ChaCha20-Poly1305 `SecretBox` key |
| `public_origin` | *(recommended)* | Exact browser `Origin` allowed on API, MCP, and console WS |
| `allowed_hosts` | *(recommended)* | Allowed `Host` headers (DNS rebinding guard) |
| `trusted_proxies` | loopback + bridge CIDRs | Trusted reverse-proxy CIDRs for rightmost-untrusted `X-Forwarded-For` |
| `guacd_addr` | `127.0.0.1:4822` | Loopback `guacd` console proxy |
| `[artifacts]` | `backend = "local_fs"` | `r2` (bucket, account/endpoint, credentials) or `local_fs` (`data_dir`, `library_dir`, `archive_dir`) |
| `[auth]` | `local` | Built-in invite-only local auth (+ TOTP), optional `[auth.oidc]`, optional `[auth.cloudflare_access]` |
| `packs_dir` | *(unset)* | Optional read-only GitOps directory for `*.pack.toml` and `*.runbook.toml` |
