---
title: Install and upgrade
description: Install Testlab on a Linux host with KVM, and upgrade it.
---

One host runs everything: `labd` (the API, web UI and these docs, one binary), `guacd` (browser consoles, a Docker container) and the machines (KVM/libvirt).

## Before you start

The host needs KVM, libvirt, Docker with the Compose plugin, Tailscale, and for building: Rust (cargo) and Node.js (npm). Check it first:

```sh
cargo run -p labctl -- doctor
```

Every red line comes with a `Fix:`. See [labctl doctor](/docs/admin/labctl/#labctl-doctor).

## Install

```sh
git clone <repo> testlab && cd testlab
deploy/install.sh --dry-run      # shows every step and command, changes nothing
sudo deploy/install.sh
```

The installer builds the web UI, the docs and the binaries (as you, not root), runs `labctl doctor`, then installs and starts:

| What | Where |
|---|---|
| `labd`, `labctl` | `/usr/local/bin/` |
| Config (created from the example only if absent) | `/etc/labd/labd.toml` |
| Encryption key for registration codes and machine passwords (created once, never replaced) | `/etc/labd/key` |
| Database, machine disks, base images | `data_dir` in the config |
| Service, as system user `labd` (in group `libvirt`) | `labd.service` |
| Firewall rules so machines get internet with Docker installed | `testlab-docker-user.service` |
| guacd container | `testlab-guacd`, on 127.0.0.1:4822 |
| HTTPS on the tailnet | `tailscale serve` on port 7610 |

It ends with the portal's address, like `https://testlab.example.ts.net:7610`. **Open it yourself first: the first person to sign in becomes the admin.** Then [back up the key](/docs/admin/backups/).

Options: `--user NAME`, `--expose tailscale|caddy|none`, `--https-port N`, `--skip-build`, `--skip-doctor`, `--force`, `--destdir DIR` (test into a fake root). `deploy/install.sh --help` explains each.

Each step checks what's already there, so re-running is safe. If a step fails, fix what it says and run it again.

## Upgrade

```sh
git pull && sudo deploy/install.sh
```

Your `labd.toml` and key are kept; the new example config goes to `/usr/local/share/testlab/labd.example.toml` for comparison. Database changes are applied when labd starts.

labd restarts during the upgrade. Jobs running at that moment (creating a machine, a build) fail with "try again", so upgrade when nobody is creating machines. Running machines keep running.

## After changing storage settings

After changing `data_dir`, `library_dir`, `archive_dir` or their `*_mount` in `labd.toml`, run `sudo deploy/install.sh --skip-build`: labd may only write where the service allows. See [storage](/docs/admin/storage/).

## Uninstall

```sh
sudo /usr/local/share/testlab/uninstall.sh           # keeps config, data and machines
sudo /usr/local/share/testlab/uninstall.sh --purge   # also /etc/labd, data_dir and user labd
```

Uninstall never stops or deletes a machine. `--purge` refuses while any Testlab machine still exists.

## Configuration

`/etc/labd/labd.toml`; every key can also be set as `LABD_<KEY>` in the environment. Unknown keys are refused. The keys you're most likely to change:

| Key | Default | |
|---|---|---|
| `listen` | `127.0.0.1:7610` | Where labd listens. Keep it on loopback; `tailscale serve` publishes it. |
| `data_dir` | `/srv/controlup/testlab-data` | Fast disk: machine disks, base images, database. |
| `library_dir`, `archive_dir` | inside `data_dir` | ISOs; archives. See [storage](/docs/admin/storage/). |
| `memory_reserve_mib` | `16384` | Starting RAM reserve; admins change it on Team and capacity. |
| `key_file` | `/etc/labd/key` | Encryption key. |
| `guacd_addr` | `127.0.0.1:4822` | The console service. |
| `stop_timeout_secs` | `180` | How long Stop waits for a clean shutdown. |
| `import_existing_vms` | `false` | Show VMs that were on the host before Testlab (read only). |
| `secure_boot_keys` | `true` | New Windows machines boot with Secure Boot enforced (Microsoft's keys). See [Secure Boot](/docs/images/catalog/#secure-boot). |

The commented example lists every key. `dev_user` and `dev_fake_provider` are for development only; the installer refuses to go live with them set.
