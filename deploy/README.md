# Deploying Testlab

One host runs `labd` (API, web UI, and docs in one binary), `guacd` (browser consoles, a
Docker container) and libvirt VMs. Teammates open the portal over Tailscale, which also tells
labd who each person is, so there are no passwords.

## Install

Building from source requires Rust >= 1.94 and Node.js >= 24 (or pass `--skip-build` if
`target/release/{labd,labctl}` are already built).

```sh
git clone <repo> && cd lab
deploy/install.sh --dry-run        # shows every step and command, changes nothing
sudo deploy/install.sh             # builds, runs labctl doctor, installs, starts, exposes
```

It prints `Portal: https://<host>.<tailnet>.ts.net:7610` at the end. **Open it yourself
first: the first person to sign in becomes the admin.** Everyone after that is a member.
Admins can promote people on the Team page.

What it sets up (each step is idempotent):

| What | Where |
|---|---|
| `labd`, `labctl` | `/usr/local/bin/` |
| Config (created from the example only if absent) | `/etc/labd/labd.toml` |
| Encryption key for codes and passwords (created once, never replaced; back it up) | `/etc/labd/key` |
| Data: database, VM disks | `data_dir` from the config (default `/srv/controlup/testlab-data`) |
| Service, running as system user `labd` (in group `libvirt`) | `labd.service` + `labd.service.d/10-install.conf` |
| Firewall fix so VMs get internet with Docker installed | `testlab-docker-user.service` |
| guacd container `testlab-guacd` (127.0.0.1:4822) | `/usr/local/share/testlab/guacd/compose.yaml` |
| HTTPS on the tailnet | `tailscale serve --https=7610 → http://127.0.0.1:7610` |

Options: `--user NAME` (run as an existing user instead of `labd`), `--expose caddy|none`,
`--https-port N`, `--skip-build`, `--skip-doctor`, `--force`, `--destdir DIR` (test install
into a fake root). See `deploy/install.sh --help`.

## Upgrade

```sh
git pull && sudo deploy/install.sh
```

Your `/etc/labd/labd.toml` is kept. The new example is installed next to it at
`/usr/local/share/testlab/labd.example.toml`. labd restarts, and jobs that were running at
that moment are marked failed with "try again", so upgrade when nobody is creating machines.

## Storage: data folder, library, archive

Testlab keeps VM disks, golden images and its database in `data_dir`, which must be fast.
ISOs (`library_dir`) and archives (`archive_dir`) can live on a slower or removable drive.
They default to folders inside data_dir. [docs/storage.md](../docs/storage.md) covers:

- the settings;
- how labd behaves when a drive is unplugged (it marks the location unavailable, keeps
  running, and never writes into the empty mountpoint);
- free-space checks;
- archiving machines;
- moving a location.

The short version:

- **After changing data_dir, library_dir, archive_dir or their `*_mount`, run
  `sudo deploy/install.sh --skip-build`.** install.sh derives the unit's `ReadWritePaths=`
  from labd.toml. A location on a removable drive is listed as `-<mountpoint>`, so labd
  still starts without the drive.
- **To move a location, use `migrate-storage`.** Don't copy files by hand: VM definitions,
  overlays and database rows point at the old paths. Run
  `sudo systemctl stop labd && sudo labctl migrate-storage --data-dir /new/place --dry-run`,
  then the same without `--dry-run`, then `sudo deploy/install.sh --skip-build`.
- `labctl doctor` checks each location: it exists, labd can write to it, its drive is
  mounted, and there's free space. It warns if data_dir is on a spinning or USB disk.

## Backing up the key

ControlUp registration codes (agent profiles) and the passwords of machines' local accounts
are stored **encrypted** in the database. The key is a separate file, `/etc/labd/key`
(`key_file` in labd.toml): 32 random bytes in hex, mode `0600`, owned by the `labd` user.
install.sh creates it on the first install and **never replaces it** on upgrades.

Back it up together with the database, and keep the copy somewhere other than this host:

```sh
sudo cp -p /etc/labd/key /path/to/backup/labd-key          # the key
sudo sqlite3 /srv/controlup/testlab-data/labd.sqlite ".backup '/path/to/backup/labd.sqlite'"
```

To restore, put the key back at the same path (`chmod 600`, owned by `labd`) before labd
starts.

**If the key is lost**, labd can't decrypt what it encrypted:

- Every agent profile's registration code must be entered again (Agent profiles page,
  *Change code*). Until then, installs with that profile fail with "can't be decrypted".
- Existing machines' local-account passwords can't be shown any more (the machines still
  work; sign in another way, e.g. the VNC console, and reset the password).

labd never creates a new key over an existing one. If the file is missing labd (or
install.sh) creates a new one and logs where; if it's damaged labd refuses to start and
says so. Upgrading from an older installation with plaintext guest passwords encrypts them
automatically at startup (logged as "encrypted guest passwords stored in plain text").

`uninstall.sh --purge` deletes `/etc/labd`, the key included.

## Uninstall

```sh
sudo /usr/local/share/testlab/uninstall.sh            # or deploy/uninstall.sh
sudo /usr/local/share/testlab/uninstall.sh --purge    # also deletes /etc/labd, data_dir, user labd
```

Uninstall never stops or deletes a VM. `--purge` refuses to delete `data_dir` while any
Testlab machine (`tl-*` domain) still exists. The DOCKER-USER firewall rules stay, because
removing them would cut every VM on the host off the internet. To remove them, run
`sudo /usr/local/libexec/testlab/testlab-docker-user --remove` *before* uninstalling.

## Logs and status

```sh
journalctl -u labd -f           # labd log
systemctl status labd
labctl doctor                   # host readiness; sudo labctl doctor also checks firewall rules
docker logs -f testlab-guacd    # consoles
tailscale serve status          # what the tailnet sees
```

## Exposure: why `tailscale serve`

labd identifies each request by asking tailscaled `whois <client tailnet IP>`. A proxy in
front must hand labd that IP, from an address labd trusts (`trusted_proxies`, default
loopback only).

**Option A, `tailscale serve` (recommended, done by install.sh).** tailscaled terminates
HTTPS with the tailnet's certificate and proxies to `127.0.0.1:7610`. It **sets** (replaces)
`X-Forwarded-For` to the caller's tailnet IP, so a client can't inject its own. labd trusts it
because the request comes from 127.0.0.1, and then asks whois as usual. No labd change is
needed. labd ignores the `Tailscale-User-Login` headers that serve also adds. WebSockets
(consoles) and SSE (live updates) pass through. One host can serve multiple apps this way
on separate HTTPS ports (`tailscale serve status`).

**Option B, Caddy.** Only if Caddy can see the tailnet client's IP *and* reach labd on
loopback: Caddy on the host, or in a container with `network_mode: host`. Add
`/usr/local/share/testlab/labd.Caddyfile` to your Caddyfile, and install with `--expose caddy`.
A Caddy container on a Docker bridge network (for example, behind `tailscale serve`) doesn't
qualify: it can't reach the host's 127.0.0.1, and labd would see a Docker gateway address
instead of the caller.

## Why it runs this way

- **User `labd`, group `libvirt`.** labd needs `qemu:///system`, which polkit grants to the
  `libvirt` group. It also needs the tailscaled socket (mode 0666, so any user can reach
  it) and its data_dir. It doesn't open `/dev/kvm` (QEMU does), so it isn't in `kvm`. It doesn't
  run Docker (install.sh starts guacd as root), so it isn't in `docker`. Note that `libvirt`
  membership is root-equivalent, as it is for anything that manages system VMs.
- **Hardened unit.** `ProtectSystem=strict` (only data_dir, and library/archive folders outside it, are writable), `NoNewPrivileges`,
  `PrivateTmp`, one capability, `@system-service` syscalls, and more. Each directive was
  checked against what labd does: socket connects, `qemu-img`, `xorriso`, `nvidia-smi`, `tc`,
  `/proc/meminfo`, `/dev/dri`. `PrivateUsers`, `PrivateDevices` and `ProcSubset=pid` would
  break it; `labd.service` says why.
- **`CAP_NET_ADMIN`, nothing else.** Slow networks run `tc` on the host-side
  device (`vnetN`) of labd's own running machines. The unit grants exactly that capability
  (`CapabilityBoundingSet=` and `AmbientCapabilities=CAP_NET_ADMIN`, so the `tc` labd runs
  inherits it); labd is still the `labd` user with `NoNewPrivileges`. Without it, slow
  networks show as unavailable and everything else works. Offline and isolated networks
  need no capability: libvirtd applies them (link state, the `testlab-isolated-v1` network
  filter). To apply it to an existing install, re-run `sudo deploy/install.sh`
  (or copy `deploy/labd.service` to `/etc/systemd/system/`, then
  `sudo systemctl daemon-reload && sudo systemctl restart labd`).
- **testlab-docker-user.service.** Docker sets the FORWARD policy to DROP. That unit adds
  `DOCKER-USER -i/-o virbr+ -j ACCEPT` after Docker starts, and again whenever Docker
  restarts. A libvirt network hook alone misses the boot race where libvirt starts before
  Docker has created the chain.

## Troubleshooting

| Symptom | Fix |
|---|---|
| "Couldn't identify you" | You're not on the tailnet, or you opened `http://127.0.0.1:7610` on the host (loopback has no tailnet identity). Use the `https://…ts.net:7610` URL. Tagged devices (no human owner) can't sign in. |
| "Couldn't ask Tailscale who you are" | tailscaled is down: `sudo systemctl restart tailscaled`. |
| Portal URL doesn't load | `tailscale serve status` should list `:7610 → http://127.0.0.1:7610`. HTTPS certificates must be enabled for the tailnet (admin console → DNS). `curl http://127.0.0.1:7610/api/health` on the host checks labd itself. |
| labd won't start | `journalctl -u labd -n 50`. Usually a config error (it names the key) or a data_dir it can't write: `sudo chown -R labd: <data_dir>` (only while no VM is running). |
| "libvirt backend unavailable" in the log | `id labd` must list `libvirt`. Then `sudo systemctl restart labd`. Run `labctl doctor`. |
| VMs have an IP but no internet | `sudo systemctl restart testlab-docker-user`, then `sudo labctl doctor`. |
| Consoles: "console service (guacd) isn't reachable" | `docker compose -f /usr/local/share/testlab/guacd/compose.yaml up -d`. See `guacd/README.md`. |
| The wrong person is admin (e.g. `dev@example.com` from a dev run on the same data_dir) | `sudo systemctl stop labd`, then `sudo sqlite3 <data_dir>/labd.sqlite "UPDATE users SET role='admin' WHERE login='you@example.com'"`, then start labd again. |
| Port 7610 is taken | Set `listen` in `/etc/labd/labd.toml` and re-run install.sh (it serves the same port on the tailnet; `--https-port` to differ). |
