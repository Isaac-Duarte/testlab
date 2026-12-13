# Deploying Testlab

> **Canonical operator guides:**
> [Install & upgrade](../docs-site/src/content/docs/admin/install.md) ·
> [Storage & Cloudflare R2](../docs-site/src/content/docs/admin/storage.md) ·
> [Multi-node fleet](../docs-site/src/content/docs/admin/nodes.md) ·
> [macOS Tart nodes](../docs-site/src/content/docs/admin/mac-nodes.md) ·
> [Backups](../docs-site/src/content/docs/admin/backups.md) ·
> [Troubleshooting](../docs-site/src/content/docs/admin/troubleshooting.md)
> *(served at `/docs/admin/` once `labd` is running)*

Testlab splits the **central control plane (`labd` + PostgreSQL 17 + `guacd` + Caddy)** from **outbound compute workers (`lab-node` on Linux KVM or Apple Silicon macOS Tart)**. Single-host installs co-locate `lab-node` alongside `labd` over `http://127.0.0.1:7610`.

## Directory map

| Path | Purpose |
| --- | --- |
| [`compose.yaml`](./compose.yaml) | Primary control-plane stack: `labd`, `postgres:17-alpine`, `guacd` (`network_mode: service:labd`), `caddy` auto-TLS, and optional `--profile cloudflared` |
| [`compose.r2.yaml`](./compose.r2.yaml) | Optional Compose overlay mounting `deploy/secrets/labd_artifacts_secret_access_key` at `/run/secrets/labd_artifacts_secret_access_key` for Cloudflare R2 |
| [`Dockerfile`](./Dockerfile) | Multi-stage image build for `labd` (non-root UID/GID `10001`, zero hypervisor dependencies) |
| [`.env.example`](./.env.example) | Environment template (`cp deploy/.env.example deploy/.env && chmod 600 deploy/.env`) |
| [`labd.Caddyfile`](./labd.Caddyfile) | Automatic Let’s Encrypt HTTPS ingress (WebSockets, unbuffered SSE, stripped `CF-Connecting-IP`) |
| [`backup.sh`](./backup.sh) | Online PostgreSQL 17 + SecretBox `key_file` backup, SHA-256 manifest, verification, and `--retain N` pruning |
| [`install-node.sh`](./install-node.sh) | Installs `minisign`-verified `lab-node` binaries on Linux (`x86_64`, `aarch64`) and macOS (`arm64`) |
| [`install.sh`](./install.sh) | Idempotent bare-metal systemd installer for `labd` and `labctl` |
| [`uninstall.sh`](./uninstall.sh) | Removes bare-metal `labd` units and binaries (`--purge` also deletes `/etc/labd`, `data_dir`, and user `labd`) |
| [`labd.service`](./labd.service) | Hardened bare-metal pure-controller systemd unit |
| [`cloudflared-testlab.service`](./cloudflared-testlab.service) | Optional bare-metal Cloudflare Tunnel systemd unit |
| [`guacd/`](./guacd/) | Standalone loopback `guacd` Compose definition for bare-metal installs |
| [`libexec/testlab-docker-user`](./libexec/testlab-docker-user) | Reference `DOCKER-USER` helper for `virbr+` forwarding (also embedded in `lab-node`) |

## Quick start — Docker Compose (recommended)

```sh
# 1. Configure environment (set TESTLAB_DOMAIN, POSTGRES_PASSWORD, optional R2 settings)
cp deploy/.env.example deploy/.env && chmod 600 deploy/.env
$EDITOR deploy/.env

# 2. Generate the 32-byte ChaCha20-Poly1305 SecretBox key (never pass via env vars;
#    ensure mode 0600 and readable by container UID/GID 10001, e.g. `sudo chown 10001:10001`)
mkdir -p deploy/secrets && chmod 700 deploy/secrets
od -An -tx1 -N32 /dev/urandom | tr -d ' \n' > deploy/secrets/labd_key
printf '\n' >> deploy/secrets/labd_key
chmod 600 deploy/secrets/labd_key

# 3. Start the control plane (add `-f deploy/compose.r2.yaml` when LABD_ARTIFACTS_BACKEND=r2)
docker compose -f deploy/compose.yaml up -d

# 4. Open the first-boot admin bootstrap URL printed in the startup logs
docker compose -f deploy/compose.yaml logs -f labd
```

- **Cloudflare R2:** write the secret access key to `deploy/secrets/labd_artifacts_secret_access_key` (`0600`, readable by UID/GID `10001`), start with `-f deploy/compose.yaml -f deploy/compose.r2.yaml`, and configure the bucket CORS (`ExposeHeaders: ["ETag"]`, exact `AllowedOrigins`) and 1-day `AbortIncompleteMultipartUpload` lifecycle rule. Full rules and JSON: [`docs-site/src/content/docs/admin/storage.md`](../docs-site/src/content/docs/admin/storage.md).
- **Cloudflare Tunnel (CGNAT / no inbound 443):** set `CF_TUNNEL_TOKEN` in `deploy/.env` and start without Caddy:
  ```sh
  docker compose -f deploy/compose.yaml --profile cloudflared up -d postgres labd guacd cloudflared
  ```
- **Bring-your-own reverse proxy / Tailscale:** `docker compose -f deploy/compose.yaml up -d postgres labd guacd` and proxy to `127.0.0.1:7610` with WebSocket support and SSE buffering disabled.

## Quick start — Enroll worker nodes (`lab-node`)

1. Install `minisign` on the worker host and install the signed `lab-node` binary:
   ```sh
   sudo deploy/install-node.sh --version 0.1.0 --server-url https://testlab.example.com
   ```
2. Mint a one-time `labjoin_...` token in the Web UI (**Admin → Nodes → Add Node**, human Admin session).
3. Join the node (pass the token via `--token-stdin` or `LAB_JOIN_TOKEN`):
   ```sh
   # Remote Linux KVM worker:
   printf '%s\n' 'labjoin_...' | sudo lab-node join https://testlab.example.com --token-stdin

   # Co-located Linux KVM worker on the same host as Docker Compose:
   printf '%s\n' 'labjoin_...' | sudo lab-node join http://127.0.0.1:7610 --token-stdin

   # Apple Silicon macOS Tart worker (no sudo; installs user LaunchAgent):
   printf '%s\n' 'labjoin_...' | lab-node join https://testlab.example.com --token-stdin
   ```

Day-2 worker commands: `lab-node status`, `lab-node doctor`, `sudo lab-node upgrade --version <semver>`, `sudo lab-node leave`.

## Quick start — Bare metal (systemd)

Prepare PostgreSQL 17, then run either the interactive wizard or the scripted installer:

```sh
# Interactive wizard (controller + co-located KVM node, or controller-only):
sudo labd init --all-in-one
sudo labd init --controller

# Or scripted install:
deploy/install.sh --dry-run
sudo deploy/install.sh \
  --public-url https://testlab.example.com \
  --database-url postgres://testlab:<password>@127.0.0.1:5432/testlab
```

Uninstall with `sudo /usr/local/share/testlab/uninstall.sh` (add `--purge` to delete `/etc/labd`, `data_dir`, and user `labd`).

## Backups & Recovery

Always back up **PostgreSQL 17** and the **SecretBox encryption key (`key_file`)** together:

- **Why `key_file` is mandatory:** `labd` seals TOTP enrollments, Software Pack / Runbook secrets, and guest passwords in PostgreSQL using the 32-byte ChaCha20-Poly1305 hex key in `deploy/secrets/labd_key` (Compose) or `/etc/labd/key` (bare metal). Losing `key_file` permanently breaks decryption of those sealed secrets on restore.
- **Protect & encrypt off-host copies:** Every backup contains `labd_key` (mode `0600`) alongside `testlab.dump`. Anyone with both files can decrypt sealed secrets. Encrypt backups (e.g. `age`, `gpg`, `restic`, or `borg`) before replicating them off-host.

### Creating and verifying backups (`deploy/backup.sh`)

`deploy/backup.sh` takes an online `pg_dump --format=custom` snapshot, copies `key_file` (`0600`) plus `labd.toml` (if present) and optional `.env` (`--include-env`), writes `manifest.sha256` inside a mode-`0700` timestamped directory (or mode-`0600` `.tar.gz` with `--archive`), self-verifies before finalizing, and optionally prunes older local backups (`--retain N`).

```sh
# Docker Compose (directory backup, keep 14 most recent):
deploy/backup.sh backup --out-dir /var/backups/testlab --retain 14

# Docker Compose as a mode-0600 .tar.gz archive including deploy/.env:
deploy/backup.sh backup --out-dir /var/backups/testlab --include-env --archive --retain 14

# Bare metal via DATABASE_URL:
sudo DATABASE_URL='postgres://testlab:<password>@127.0.0.1:5432/testlab' \
  deploy/backup.sh backup --key-file /etc/labd/key --out-dir /var/backups/testlab --retain 14

# Verify checksums, exact 32-byte hex key format, PGDMP header, and pg_restore TOC:
deploy/backup.sh verify /var/backups/testlab/testlab-backup-20260101T020000Z
```

### Restoring a backup

1. Verify the backup with `deploy/backup.sh verify <backup-dir-or-tar.gz>`.
2. Stop `labd` (`docker compose -f deploy/compose.yaml stop labd` or `sudo systemctl stop labd`).
3. Restore `labd_key` **first** with mode `0600` (owned by UID/GID `10001` for Compose, or `labd:labd` for bare metal).
4. Restore PostgreSQL from `testlab.dump` (this preserves `labd_instance_id`, so worker nodes immediately recognize existing VMs as `Ours`):
   ```sh
   # Docker Compose:
   docker compose -f deploy/compose.yaml exec -T postgres \
     pg_restore -U testlab -d testlab --clean --if-exists < testlab.dump

   # Bare metal:
   sudo -u postgres pg_restore -d testlab --clean --if-exists testlab.dump
   ```
5. Start `labd` and confirm `GET /api/health` returns `200`.

### Automated schedule (cron or systemd timer)

**Cron** (`/etc/cron.d/testlab-backup`, daily at 02:00 UTC):

```cron
0 2 * * * root /opt/testlab/deploy/backup.sh backup --compose-file /opt/testlab/deploy/compose.yaml --out-dir /var/backups/testlab --archive --retain 14
```

**systemd timer** (`/etc/systemd/system/testlab-backup.service` + `testlab-backup.timer`):

```ini
# /etc/systemd/system/testlab-backup.service
[Unit]
Description=Testlab controller backup

[Service]
Type=oneshot
ExecStart=/opt/testlab/deploy/backup.sh backup --compose-file /opt/testlab/deploy/compose.yaml --out-dir /var/backups/testlab --archive --retain 14
```

```ini
# /etc/systemd/system/testlab-backup.timer
[Unit]
Description=Daily Testlab controller backup

[Timer]
OnCalendar=*-*-* 02:00:00 UTC
Persistent=true

[Install]
WantedBy=timers.target
```

Enable with `sudo systemctl enable --now testlab-backup.timer`. See [`docs-site/src/content/docs/admin/backups.md`](../docs-site/src/content/docs/admin/backups.md) for off-node VM archives and base image backups.
