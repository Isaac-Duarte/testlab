# Deploying Testlab

Testlab separates the **central control plane (`labd`)** from **compute worker nodes (`lab-node`)**:

- **`labd` (pure controller):** Serves the embedded Web UI, `/docs/`, REST API, Streamable HTTP `/mcp`, PostgreSQL 17 metadata, job orchestration, artifact control plane, and `guacd` browser console proxy. Holds **zero** hypervisor dependencies (`libvirt`, `qemu`, `xorriso`, `CAP_NET_ADMIN`).
- **`lab-node` (outbound compute workers):** Runs natively on Linux KVM/libvirt hosts (`x86_64` / `aarch64`) and Apple Silicon macOS Tart hosts (`arm64`), connecting strictly outbound over WSS + HTTPS (zero inbound firewall ports on worker nodes). Single-host setups simply co-locate `lab-node` alongside `labd` over loopback (`http://127.0.0.1:7610`).
- **Primary ingress:** Bundled **Caddy** (`deploy/labd.Caddyfile`) with automatic Let's Encrypt TLS on ports 80/443, WebSocket pass-through for `/api/node/ws` and `/api/console/ws`, unbuffered SSE for `/api/events` and `/mcp`, and stripped `CF-Connecting-IP`. Optional `--profile cloudflared` supports CGNAT environments without inbound port 443.
- **Primary authentication:** Built-in invite-only `local` auth (first-boot admin bootstrap link, single-use admin invite links, Argon2id passwords, optional TOTP 2FA with recovery codes, zero open signup). Optional Cloudflare Access adapter remains supported behind `--profile cloudflared`.

---

## Option 1: Docker Compose (Recommended Primary)

[`deploy/compose.yaml`](./compose.yaml) runs the complete central control plane:

| Service | Image | Role |
|---|---|---|
| `labd` | `ghcr.io/testlab-dev/labd:latest` (or built via [`deploy/Dockerfile`](./Dockerfile)) | Pure controller (non-root `labd` user, UID/GID `10001`; reads `/run/secrets/labd_key`, plus `/run/secrets/labd_artifacts_secret_access_key` when using [`deploy/compose.r2.yaml`](./compose.r2.yaml)) |
| `postgres` | `postgres:17-alpine` | Primary PostgreSQL 17 database (`postgres_data` named volume + healthcheck) |
| `guacd` | `guacamole/guacd:1.6.0` | Browser console proxy using `network_mode: service:labd` (shares container loopback; **zero** host networking or published ports) |
| `caddy` | `caddy:2-alpine` | Automatic Let's Encrypt HTTPS on ports `80`/`443` fronting `labd:7610` via [`deploy/labd.Caddyfile`](./labd.Caddyfile) |
| `cloudflared` *(optional)* | `cloudflare/cloudflared:latest` | Enabled only with `--profile cloudflared` for CGNAT / no inbound port 443 |

### 1. Configure environment and encryption key

```sh
cp deploy/.env.example deploy/.env
chmod 600 deploy/.env
$EDITOR deploy/.env   # set TESTLAB_DOMAIN, POSTGRES_PASSWORD, and optional R2 settings
```

Generate the 32-byte ChaCha20-Poly1305 encryption key file (mounted read-only via Docker `secrets:` at `/run/secrets/labd_key`, mode `0600`, readable by container UID/GID `10001` — **never** pass secrets as environment variables):

```sh
mkdir -p deploy/secrets
chmod 700 deploy/secrets
od -An -tx1 -N32 /dev/urandom | tr -d ' \n' > deploy/secrets/labd_key
printf '\n' >> deploy/secrets/labd_key
chmod 600 deploy/secrets/labd_key
```

> On standard Linux Docker hosts, Docker Compose bind-mounts non-Swarm secret files with their host ownership and permissions, so ensure `deploy/secrets/labd_key` is readable by container UID/GID `10001` (e.g. `sudo chown 10001:10001 deploy/secrets/labd_key`).

> **Back up `deploy/secrets/labd_key` together with PostgreSQL!** Losing this key makes sealed pack secrets, TOTP secrets, and stored guest passwords unreadable.

### 2. Start the stack

```sh
# Pull the official image (or build locally with `--build`):
docker compose -f deploy/compose.yaml up -d

# Or, if using Cloudflare R2 artifact storage, include the R2 secrets overlay:
docker compose -f deploy/compose.yaml -f deploy/compose.r2.yaml up -d

# Inspect startup logs for the first-boot admin bootstrap link:
docker compose -f deploy/compose.yaml logs -f labd
```

Open `https://<TESTLAB_DOMAIN>` and complete first-boot admin setup.

### 3. Optional exposure modes

- **Cloudflare Tunnel (`--profile cloudflared`):** For CGNAT or networks without inbound port 443, set `CF_TUNNEL_TOKEN` (and optional `LABD_CF_*` variables if using Cloudflare Access) in `deploy/.env`, configure your remote Cloudflare Tunnel ingress to route `https://<TESTLAB_DOMAIN>` → `http://labd:7610`, and start without `caddy` so ports 80/443 stay unbound:
  ```sh
  docker compose -f deploy/compose.yaml --profile cloudflared up -d postgres labd guacd cloudflared
  ```
  If Cloudflare Access is enabled on your domain, add a Cloudflare Access **Bypass** policy for `/api/node/*` (every `/api/node/*` route enforces 256-bit constant-time bearer tokens, rejects `Origin`, and rate-limits by IP), or pass `--cf-client-id` + `--cf-client-secret-file` to `lab-node join`.
- **Bring-your-own reverse proxy or Tailscale:** Start `postgres`, `labd`, and `guacd` without `caddy` (`docker compose -f deploy/compose.yaml up -d postgres labd guacd`) and proxy to `127.0.0.1:7610` with WebSocket support and SSE buffering disabled.

---

## Artifact Storage: Cloudflare R2 (Primary) vs `LocalFS` Fallback

### Cloudflare R2 (Recommended Primary)

With Cloudflare R2 enabled (`LABD_ARTIFACTS_BACKEND=r2`), set the non-secret bucket/endpoint/access-key-ID values in `deploy/.env`, write the R2 secret access key to `deploy/secrets/labd_artifacts_secret_access_key` (mode `0600`, readable by container UID/GID `10001`), and start Compose with the optional [`deploy/compose.r2.yaml`](./compose.r2.yaml) overlay so the key is mounted strictly via Docker `secrets:` at `/run/secrets/labd_artifacts_secret_access_key` (`LABD_ARTIFACTS_SECRET_ACCESS_KEY_FILE`) and never leaks into `docker inspect`:

```sh
printf '%s\n' '<r2-secret-access-key>' > deploy/secrets/labd_artifacts_secret_access_key
chmod 600 deploy/secrets/labd_artifacts_secret_access_key
# On standard Linux Docker hosts, ensure container UID/GID 10001 can read it:
# sudo chown 10001:10001 deploy/secrets/labd_artifacts_secret_access_key

docker compose -f deploy/compose.yaml -f deploy/compose.r2.yaml up -d
# Or export COMPOSE_FILE=deploy/compose.yaml:deploy/compose.r2.yaml
```

`labd` then acts as a lightweight metadata and presigning control plane:

- **Controller disk footprint:** Only **~1–5 GiB** locally (PostgreSQL, logs, short `.guac` recordings).
- **Zero WAN hairpinning & zero egress fees:** Multi-GiB ISOs, golden `.qcow2` images, archives, and pack artifacts transfer directly between `lab-node` / browsers / `labctl` and R2 via 15-minute presigned URLs using fixed `64 MiB` multipart parts.

Configure two bucket policies on your R2 bucket before enabling browser uploads:

1. **R2 CORS policy** (required for direct Web UI browser ISO and pack artifact uploads — `ExposeHeaders: ["ETag"]` is mandatory so browser `fetch()` can complete multipart uploads):
   ```json
   [
     {
       "AllowedOrigins": ["https://testlab.example.com"],
       "AllowedMethods": ["PUT", "GET", "HEAD"],
       "AllowedHeaders": ["content-type", "content-md5"],
       "ExposeHeaders": ["ETag"],
       "MaxAgeSeconds": 3600
     }
   ]
   ```
   Never set `AllowedOrigins` to `"*"`.

2. **R2 Lifecycle rule (1-day multipart cleanup):** Add an object lifecycle rule with **`AbortIncompleteMultipartUpload` set to `1` day** (overriding R2's 7-day default) so aborted/orphaned multipart parts are guaranteed to be cleaned up even if `labd` is offline.

### `LocalFS` Fallback (Air-Gapped or Single-Host LAN)

Leave `LABD_ARTIFACTS_BACKEND=local_fs` (the default when R2 variables are unset) for air-gapped or single-host LAN installations:

- **Controller disk sizing:** Plan central storage realistically:
  - Minimal 2-Windows + 2-Linux lab: **~100–160 GiB** (Windows ISOs ~5–7 GiB each, Windows goldens ~14–22 GiB each, Linux goldens ~5 GiB, custom `MakeImage` goldens, archives, and up to 25 GiB in-flight `.staging/` space).
  - Full 4-Windows catalog + team custom images/archives: **~250–500+ GiB**.
- **Co-located fast path:** When `lab-node` runs on the same Linux host as a `LocalFS`-backed `labd`, setting `local_artifact_dir` (read-only) on `lab-node` verifies SHA-256 and clones via btrfs/XFS reflink (`ioctl_ficlone`) or sparse copy without HTTP transfer (symlinks are forbidden).

---

## Enrolling Compute Worker Nodes (`lab-node`)

Every compute host—including a single-host setup co-located with Docker Compose—runs `lab-node`.

### 1. Install the signed `lab-node` binary

[`deploy/install-node.sh`](./install-node.sh) supports Linux (`x86_64`, `aarch64`) and Apple Silicon macOS (`arm64`), downloads the release binary and `.minisig` signature from the pinned official release origin (`https://github.com/testlab-dev/testlab/releases/download`), verifies the Ed25519 signature + signed trusted comments via `minisign` (failing closed by default), and installs to `/usr/local/bin/lab-node`:

```sh
# Install minisign first (fail-closed verification):
#   macOS:          brew install minisign
#   Debian/Ubuntu:  sudo apt install minisign
#   openSUSE:       sudo zypper install minisign
#   Arch:           sudo pacman -S minisign

sudo deploy/install-node.sh --version 0.1.0 --server-url https://testlab.example.com
```

### 2. Mint a one-time join token (no `labd` restart required)

Open the Web UI (**Admin → Nodes → Add Node**) and mint a short-lived one-time join token (`labjoin_...`). Node join-token creation is a human-only admin action (Bearer API tokens receive `403`).

### 3. Join the node

Pass the one-time token via `--token-stdin` or `LAB_JOIN_TOKEN` (never in URL query strings):

```sh
# Remote Linux KVM worker:
printf '%s\n' 'labjoin_...' | sudo lab-node join https://testlab.example.com --token-stdin

# Co-located Linux KVM worker on the same host as Docker Compose:
printf '%s\n' 'labjoin_...' | sudo lab-node join http://127.0.0.1:7610 --token-stdin

# Apple Silicon macOS Tart worker (no sudo; installs user LaunchAgent):
printf '%s\n' 'labjoin_...' | lab-node join https://testlab.example.com --token-stdin
```

`lab-node join` runs `lab-node doctor` preflight checks, exchanges the one-time join token for a persistent `0600` node credential, installs the hardened OS service (`lab-node.service` + `testlab-docker-user.service` on Linux, or `~/Library/LaunchAgents/io.testlab.node.plist` on macOS), and confirms live WebSocket connectivity.

### Day-2 worker commands

```sh
lab-node status                            # config, service state, controller connectivity
lab-node doctor                            # host KVM or Tart readiness checks
sudo lab-node upgrade --version <semver>   # minisign-verified atomic self-upgrade (then restart service)
sudo lab-node leave                        # deregister and remove OS service (keeps VMs)
```

---

## Option 2: Bare-Metal Controller (`labd init` & `deploy/install.sh`)

If you prefer native systemd instead of Docker Compose, prepare a PostgreSQL 17 instance and either run the interactive `labd init` wizard or `deploy/install.sh`:

### Interactive wizard (`labd init`)

```sh
# Controller + co-located local lab-node:
sudo labd init --all-in-one

# Dedicated pure controller only:
sudo labd init --controller
```

### Scripted source / prebuilt install (`deploy/install.sh`)

```sh
deploy/install.sh --dry-run

sudo deploy/install.sh \
  --public-url https://testlab.example.com \
  --database-url postgres://testlab:<password>@127.0.0.1:5432/testlab
```

What `deploy/install.sh` sets up (all steps are idempotent):

| Component | Path / Unit |
|---|---|
| Pure-controller binaries | `/usr/local/bin/labd`, `/usr/local/bin/labctl` |
| Controller config | `/etc/labd/labd.toml` (`0640 root:labd`) |
| 32-byte encryption key (created once, never overwritten) | `/etc/labd/key` (`0600 labd:labd`) |
| Controller data directory | `/var/lib/testlab` (or `data_dir` in `labd.toml`) |
| Hardened pure-controller service (no `libvirt`, no `CAP_NET_ADMIN`, `After=postgresql.service`) | `labd.service` + `labd.service.d/10-install.conf` |
| Caddy ingress snippet | `/usr/local/share/testlab/labd.Caddyfile` |
| Standalone loopback `guacd` (if Docker is installed) | `/usr/local/share/testlab/guacd/compose.yaml` |
| Optional Cloudflare Tunnel (`--expose cloudflared`) | `cloudflared-testlab.service` + `/etc/cloudflared/testlab.env` |

### Bare-metal uninstall

```sh
sudo /usr/local/share/testlab/uninstall.sh          # keeps /etc/labd and data_dir
sudo /usr/local/share/testlab/uninstall.sh --purge  # deletes /etc/labd, data_dir, and user labd
```

`uninstall.sh` never touches VMs, PostgreSQL databases, R2 buckets, or a co-located `lab-node` worker (run `sudo lab-node leave` separately to remove a worker).

---

## Backups & Key Recovery

Back up both the **encryption key** and **PostgreSQL 17** together, stored off-host:

```sh
# Docker Compose:
cp -p deploy/secrets/labd_key /path/to/backup/labd_key
docker compose -f deploy/compose.yaml exec -T postgres \
  pg_dump -U testlab -Fc testlab > /path/to/backup/testlab.dump

# Bare metal:
sudo cp -p /etc/labd/key /path/to/backup/labd_key
sudo -u postgres pg_dump -Fc testlab > /path/to/backup/testlab.dump
```

To restore, put the key back with mode `0600` before starting `labd` and restore the dump with `pg_restore`.

---

## Troubleshooting

| Symptom | Fix |
|---|---|
| `labd` exits at startup with advisory lock error | Another `labd` instance already holds the single-active PostgreSQL leader lock. Stop the duplicate controller before restarting. |
| Browser console reports `guacd` unreachable | In Docker Compose, verify `docker compose -f deploy/compose.yaml ps guacd` (`guacd` shares `labd`'s loopback at `127.0.0.1:4822`). On bare metal, check `docker logs testlab-guacd`. |
| Browser R2 ISO/pack upload fails after uploading parts | Verify the R2 bucket CORS rule includes `"ExposeHeaders": ["ETag"]` and exact `AllowedOrigins` matching `public_origin`. |
| `403` from `labd` on browser or `/mcp` | Check `TESTLAB_DOMAIN` / `allowed_hosts` / `public_origin`, verify `CF-Connecting-IP` is stripped in `labd.Caddyfile`, and confirm API tokens carry required scopes (`lab:read`, `lab:vm`, `lab:packs`, `lab:guest`). |
| Worker node shows offline | Check `lab-node status` and `journalctl -u lab-node -n 50` on the worker host; ensure outbound WSS to `https://<domain>/api/node/ws` is reachable. |
| Linux KVM VMs get an IP but no internet on a Docker host | Run `sudo lab-node doctor` and `sudo lab-node service install --with-docker-user` on the KVM worker host to ensure `testlab-docker-user.service` adds `DOCKER-USER` rules for `virbr+`. |
