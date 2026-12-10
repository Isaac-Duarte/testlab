# Deploying Testlab

One KVM host (for example `tumbleweed`) runs `labd` (API, web UI, docs, and Streamable HTTP
`/mcp` in one binary), `guacd` (browser consoles in Docker on `127.0.0.1:4822`),
`cloudflared-testlab.service` (Cloudflare Tunnel), and libvirt VMs.

- **Human browser sessions** authenticate through **Cloudflare Access**
  (`Cf-Access-Jwt-Assertion`, RS256-verified by `labd` against Cloudflare's JWKS and checked
  against `allowed_emails`).
- **`labctl` CLI and Claude Code remote MCP (`https://testlab.example.com/mcp`)** authenticate
  with **scoped API Bearer tokens** (`lab_...`) minted by `labd`, behind a Cloudflare Access
  Service Token at the edge.

## Prerequisites (`tumbleweed`)

Building from source requires Rust >= 1.94 and Node.js >= 24 (or pass `--skip-build` if
`target/release/{labd,labctl}` are already built).

Install `cloudflared` on the host before running `deploy/install.sh` (unless using
`--expose caddy` or `--expose none`):

- **openSUSE Tumbleweed:**
  ```sh
  sudo zypper install cloudflared
  ```
  (If the distro package isn't available, download the official `cloudflared-linux-amd64`
  release binary to `/usr/local/bin/cloudflared` and `chmod +x` it — `install.sh` detects its
  path automatically.)
- **Arch Linux:** `sudo pacman -S cloudflared`
- **Debian / Ubuntu:** install `cloudflared` from the official Cloudflare apt repository.

## Cloudflare Tunnel + Access setup (`testlab.example.com`)

Use a single **1st-level** subdomain (`testlab.example.com`) so Cloudflare Free Universal SSL
(`*.example.com`) covers it with no paid Advanced Certificate Manager (do **not** use a
2nd-level subdomain like `mcp.testlab.example.com`).

1. **Remotely-managed Tunnel (`testlab`):**
   - Route `testlab.example.com` → `http://127.0.0.1:7610` (`connectTimeout: 30s`,
     `keepAliveTimeout: 90s`, `tcpKeepAlive: 30s`), fallback `http_status:404`.
   - Create a proxied DNS CNAME: `testlab.example.com` → `<tunnel-id>.cfargotunnel.com`.
   - Save the tunnel token to a `0600` file on the host (never pass the token on a systemd
     command line where it would be visible in `ps`).
2. **Cloudflare Access Applications** (in Cloudflare Zero Trust):
   - **App 1 (`testlab.example.com`)** — Web UI, `/docs/*`, `/api/*`, `/api/events`,
     `/api/console/ws`:
     - Policy 1 (**Allow**): your email / IdP (24h–168h session).
     - Policy 2 (**Service Auth**): a `testlab-labctl` Service Token for `labctl` CLI access.
       Cloudflare Service Token JWTs have no human `sub`/`email`, so `labd` never lets a
       Service Token impersonate a human user — `labctl` must still present a valid `lab_...`
       Bearer token.
   - **App 2 (`testlab.example.com/mcp`)** — Claude Code remote MCP:
     - Policy 1 (**Service Auth**): a dedicated `testlab-claude-code-mcp` Service Token
       (least privilege; cannot reach the Web UI or `/api/*` at the edge).

## Install

```sh
git clone <repo> && cd lab
deploy/install.sh --dry-run        # shows every step and command, changes nothing

sudo deploy/install.sh \
  --public-url https://testlab.example.com \
  --cf-team-domain <team>.cloudflareaccess.com \
  --cf-aud <app-aud-tag> \
  --allowed-email you@example.com \
  --tunnel-token-file /path/to/tunnel-token
```

(`--tunnel-token-file` accepts either a raw single-line token or a `0600` env file containing
`TUNNEL_TOKEN=...` or `CF_TUNNEL_TOKEN=...`. Pass `--cf-aud` and `--allowed-email` multiple
times or comma-separated if needed. On an interactive terminal with no existing
`/etc/labd/labd.toml`, `install.sh` prompts for any omitted Cloudflare Access values.)

Open `https://testlab.example.com` and sign in via Cloudflare Access with an allowlisted email.
**The first allowlisted person to sign in becomes the admin.**

What `install.sh` sets up (each step is idempotent):

| What | Where |
|---|---|
| `labd`, `labctl` | `/usr/local/bin/` |
| Config (created from the example only if absent) | `/etc/labd/labd.toml` |
| Encryption key for codes and passwords (created once, never replaced; back it up) | `/etc/labd/key` |
| Data: database, VM disks | `data_dir` from the config (default `/srv/controlup/testlab-data`) |
| Service, running as system user `labd` (in group `libvirt`) | `labd.service` + `labd.service.d/10-install.conf` |
| Firewall fix so VMs get internet with Docker installed | `testlab-docker-user.service` |
| guacd container `testlab-guacd` (`127.0.0.1:4822`) | `/usr/local/share/testlab/guacd/compose.yaml` |
| Cloudflare Tunnel service + secret env file (`0600 root:root`) | `cloudflared-testlab.service` + `/etc/cloudflared/testlab.env` |

Options: `--user NAME`, `--expose cloudflared|caddy|none`, `--public-url URL`,
`--tunnel-token-file PATH`, `--cf-team-domain DOMAIN`, `--cf-aud AUD`, `--allowed-email EMAIL`,
`--skip-build`, `--skip-doctor`, `--force`, `--destdir DIR`. See `deploy/install.sh --help`.

## Bootstrapping API tokens (`labd token create`)

Once you have signed in to the portal (or directly on `tumbleweed` for headless bootstrap),
mint scoped API tokens for `labctl` and Claude Code remote MCP:

```sh
# Scoped token for Claude Code remote MCP (enforces machine name prefix `claude-`):
sudo -u labd labd --config /etc/labd/labd.toml token create \
  --user you@example.com \
  --name claude-code-mcp \
  --scopes lab:read,lab:vm,lab:agent,lab:guest \
  --prefix claude-

# Scoped token for labctl CLI:
sudo -u labd labd --config /etc/labd/labd.toml token create \
  --user you@example.com \
  --name labctl-laptop \
  --scopes lab:read,lab:vm,lab:agent,lab:guest

# List or revoke tokens on the host:
sudo -u labd labd --config /etc/labd/labd.toml token list
sudo -u labd labd --config /etc/labd/labd.toml token revoke <id-or-prefix>
```

Run `labd token ...` as the `labd` user (`sudo -u labd`) so SQLite WAL files keep `labd`
ownership. Tokens are printed **once**; only their SHA-256 hash is stored in the database.
You can also create and revoke tokens from the web UI when signed in via Cloudflare Access.

## Upgrade

```sh
git pull && sudo deploy/install.sh
```

Your `/etc/labd/labd.toml` and `/etc/cloudflared/testlab.env` are kept untouched. The new
example config is installed at `/usr/local/share/testlab/labd.example.toml`. `labd` restarts,
and jobs that were running at that moment are marked failed with "try again", so upgrade when
nobody is creating machines.

## Storage: data folder, library, archive

Testlab keeps VM disks, golden images and its database in `data_dir`, which must be fast.
ISOs (`library_dir`) and archives (`archive_dir`) can live on a slower or removable drive.
They default to folders inside `data_dir`. [docs/storage.md](../docs/storage.md) covers:

- the settings;
- how `labd` behaves when a drive is unplugged (it marks the location unavailable, keeps
  running, and never writes into the empty mountpoint);
- free-space checks;
- archiving machines;
- moving a location.

The short version:

- **After changing `data_dir`, `library_dir`, `archive_dir` or their `*_mount`, run
  `sudo deploy/install.sh --skip-build`.** `install.sh` derives the unit's `ReadWritePaths=`
  from `labd.toml`. A location on a removable drive is listed as `-<mountpoint>`, so `labd`
  still starts without the drive.
- **To move a location, use `migrate-storage`.** Don't copy files by hand: VM definitions,
  overlays and database rows point at the old paths. Run
  `sudo systemctl stop labd && sudo labctl migrate-storage --data-dir /new/place --dry-run`,
  then the same without `--dry-run`, then `sudo deploy/install.sh --skip-build`.
- `labctl doctor` checks each location: it exists, `labd` can write to it, its drive is
  mounted, and there's free space. It warns if `data_dir` is on a spinning or USB disk.
- **Hibernation save space (`/var/lib/libvirt/qemu/save`):** idle hibernation is on by default
  (4 hours). Libvirt saves hibernated VM memory images under `/var/lib/libvirt/qemu/save`
  (often on `/`, separate from `data_dir`). If `/` is small, bind-mount a directory on your
  `data_dir` disk onto `/var/lib/libvirt/qemu/save` (see
  [docs/storage.md](../docs/storage.md#hibernation-save-directory-varliblibvirtqemusave));
  if save space runs low, idle hibernation automatically falls back to stopping the machine.

## Backing up the key

ControlUp registration codes (agent profiles) and the passwords of machines' local accounts
are stored **encrypted** in the database. The key is a separate file, `/etc/labd/key`
(`key_file` in `labd.toml`): 32 random bytes in hex, mode `0600`, owned by the `labd` user.
`install.sh` creates it on the first install and **never replaces it** on upgrades.

Back it up together with the database, and keep the copy somewhere other than this host:

```sh
sudo cp -p /etc/labd/key /path/to/backup/labd-key          # the key
sudo sqlite3 /srv/controlup/testlab-data/labd.sqlite ".backup '/path/to/backup/labd.sqlite'"
```

To restore, put the key back at the same path (`chmod 600`, owned by `labd`) before `labd`
starts.

**If the key is lost**, `labd` can't decrypt what it encrypted:

- Every agent profile's registration code must be entered again (Agent profiles page,
  *Change code*). Until then, installs with that profile fail with "can't be decrypted".
- Existing machines' local-account passwords can't be shown any more (the machines still
  work; sign in another way, e.g. the VNC console, and reset the password).

`labd` never creates a new key over an existing one. If the file is missing `labd` (or
`install.sh`) creates a new one and logs where; if it's damaged `labd` refuses to start and
says so. Upgrading from an older installation with plaintext guest passwords encrypts them
automatically at startup (logged as "encrypted guest passwords stored in plain text").

`uninstall.sh --purge` deletes `/etc/labd`, the key included.

## Uninstall

```sh
sudo /usr/local/share/testlab/uninstall.sh            # or deploy/uninstall.sh
sudo /usr/local/share/testlab/uninstall.sh --purge    # also deletes /etc/labd, data_dir, user labd
```

Uninstall stops and removes `cloudflared-testlab.service` and `/etc/cloudflared/testlab.env`
if present (it never touches any other `cloudflared` service). It never stops or deletes a VM.
`--purge` refuses to delete `data_dir` while any Testlab machine (`tl-*` domain) still exists.
The `DOCKER-USER` firewall rules stay, because removing them would cut every VM on the host
off the internet. To remove them, run
`sudo /usr/local/libexec/testlab/testlab-docker-user --remove` *before* uninstalling.

## Logs and status

```sh
journalctl -u labd -f                   # labd log
journalctl -u cloudflared-testlab -f    # Cloudflare Tunnel log
systemctl status labd cloudflared-testlab
labctl doctor                           # host readiness; sudo labctl doctor also checks firewall rules
docker logs -f testlab-guacd            # consoles
```

## Exposure options

`labd` binds to `127.0.0.1:7610` only and never exposes an unauthenticated port on the LAN.

- **Option A, Cloudflare Tunnel (`--expose cloudflared`, recommended default).**
  `cloudflared-testlab.service` opens an outbound-only tunnel to Cloudflare Edge and proxies
  `testlab.example.com` to `http://127.0.0.1:7610`. No inbound firewall ports are opened on
  `tumbleweed`. SSE (`/api/events`, `/mcp`) and Guacamole WebSockets (`/api/console/ws`) work
  natively with keepalives well under Cloudflare's 100s idle timeout.
- **Option B, Caddy (`--expose caddy`).** Add `/usr/local/share/testlab/labd.Caddyfile` to
  your Caddyfile if you want Caddy to terminate Let's Encrypt TLS directly on a custom domain
  and proxy to `127.0.0.1:7610` (with `flush_interval -1` for SSE).
- **Option C, local only (`--expose none`).** Keeps `labd` reachable only on `127.0.0.1:7610`.

## Why it runs this way

- **User `labd`, group `libvirt`.** `labd` needs `qemu:///system`, which polkit grants to the
  `libvirt` group, outbound HTTPS (Cloudflare Access JWKS fetch and ISO downloads), and its
  `data_dir`. It doesn't open `/dev/kvm` (QEMU does), so it isn't in `kvm`. It doesn't run
  Docker (`install.sh` starts `guacd` as root), so it isn't in `docker`. Note that `libvirt`
  membership is root-equivalent, as it is for anything that manages system VMs.
- **Hardened `labd.service`.** `ProtectSystem=strict` (only `data_dir`, and library/archive
  folders outside it, are writable), `NoNewPrivileges`, `PrivateTmp`, `PrivateDevices`, one
  capability (`CAP_NET_ADMIN`), `@system-service` syscalls, and more. Each directive was
  checked against what `labd` does: socket connects, `qemu-img`, `xorriso`, `tc`,
  `/proc/meminfo`. `PrivateUsers` and `ProcSubset=pid` would break it; `labd.service` says
  why. Existing `labd.sqlite` (and `-wal`/`-shm`) files are tightened to mode `0600` on
  install/upgrade so only the `labd` user can read the database.
- **Hardened `cloudflared-testlab.service`.** Runs as `DynamicUser=yes` with zero
  capabilities, `ProtectSystem=strict`, `ProtectHome=yes`, and `PrivateDevices=yes`.
  `TUNNEL_TOKEN` is read by systemd from `/etc/cloudflared/testlab.env` (`0600 root:root`) via
  `EnvironmentFile=` and is never passed on the command line (invisible in `ps`).
- **`CAP_NET_ADMIN`, nothing else.** Slow networks run `tc` on the host-side device (`vnetN`)
  of `labd`'s own running machines. The unit grants exactly that capability
  (`CapabilityBoundingSet=` and `AmbientCapabilities=CAP_NET_ADMIN`, so the `tc` `labd` runs
  inherits it); `labd` is still the `labd` user with `NoNewPrivileges`. Without it, slow
  networks show as unavailable and everything else works. Offline and isolated networks need
  no capability: `libvirtd` applies them (link state, the `testlab-isolated-v1` network
  filter).
- **`testlab-docker-user.service`.** Docker sets the `FORWARD` policy to `DROP`. That unit
  adds `DOCKER-USER -i/-o virbr+ -j ACCEPT` after Docker starts, and again whenever Docker
  restarts. A libvirt network hook alone misses the boot race where libvirt starts before
  Docker has created the chain.

## Troubleshooting

| Symptom | Fix |
|---|---|
| `401` / "Sign in required" in browser | Check `[auth.cloudflare_access]` in `/etc/labd/labd.toml` (`team_domain`, `aud`, `allowed_emails`). Verify you opened `https://testlab.example.com` through Cloudflare Access, not `http://127.0.0.1:7610`. |
| `403` from `labd` on browser or MCP | Email is not in `allowed_emails`, `Host`/`Origin` doesn't match `allowed_hosts`/`public_origin`, or a Bearer token is missing a required scope/prefix (or hit a human-only admin route). |
| Tunnel unreachable (`502` / `530`) | Check `systemctl status cloudflared-testlab` and `journalctl -u cloudflared-testlab -n 50`. Confirm `curl -fsS http://127.0.0.1:7610/api/health` succeeds on the host and that the tunnel's remote ingress points to `http://127.0.0.1:7610`. |
| `cloudflared-testlab` fails to start | Confirm `/etc/cloudflared/testlab.env` exists (`0600 root:root`) with `TUNNEL_TOKEN=...` and no extra spaces, and that `cloudflared` is installed (`which cloudflared`). Re-run `sudo deploy/install.sh --skip-build`. |
| `413` uploading an agent installer | Cloudflare Free caps HTTP request bodies at 100 MiB. Use the host-side URL download option (`POST /api/agent-profiles/{id}/installers/{os}/download`) for installers over 100 MiB. |
| `labd` won't start | `journalctl -u labd -n 50`. Usually a config error (it names the key) or a `data_dir` it can't write: `sudo chown -R labd: <data_dir>` (only while no VM is running). |
| "libvirt backend unavailable" in the log | `id labd` must list `libvirt`. Then `sudo systemctl restart labd`. Run `labctl doctor`. |
| VMs have an IP but no internet | `sudo systemctl restart testlab-docker-user`, then `sudo labctl doctor`. |
| Consoles: "console service (guacd) isn't reachable" | `docker compose -f /usr/local/share/testlab/guacd/compose.yaml up -d`. See `guacd/README.md`. |
| Port 7610 is taken | Set `listen` in `/etc/labd/labd.toml`, update the Cloudflare Tunnel remote ingress target port to match, and re-run `sudo deploy/install.sh --skip-build`. |
