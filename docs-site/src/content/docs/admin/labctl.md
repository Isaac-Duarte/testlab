---
title: labctl and doctor
description: Check the host, and drive Testlab from the command line.
---

`labctl` is installed next to `labd`. It does two things: `labctl doctor` checks the host directly, and every other command calls labd's API. The full list is in the [labctl reference](/docs/reference/labctl/).

## labctl doctor

```sh
labctl doctor          # human-readable, with a "Fix:" line for anything that isn't right
sudo labctl doctor     # also checks Docker's firewall rules (needs root to read them)
labctl --json doctor   # for scripts
```

Exit code: 0 all passed, 1 warnings only, 2 at least one failure. `deploy/install.sh` runs it first and stops on failures.

It checks: CPU virtualization and `/dev/kvm`; libvirt, the `libvirt` group and the default VM network; swtpm and UEFI firmware (Secure Boot); `qemu-img` and `xorriso`; the firewall rules that let machines reach the internet with Docker installed; IOMMU and NVIDIA GPU support (warnings only); Tailscale and Docker; free disk space and each storage location; host memory; and whether labd answers.

It reads `data_dir`, `library_dir` and `archive_dir` from `/etc/labd/labd.toml` (`--config` for another file).

## Using the API from labctl

labd knows callers by their Tailscale identity, so labctl must reach it **through the tailnet address**:

```sh
export LABCTL_URL=https://testlab.example.ts.net:7610
labctl me
labctl machines
labctl start win11-test
labctl snapshot win11-test before-update --wait
```

On the host itself, `http://127.0.0.1:7610` (the default) has no Tailscale identity and gets "Couldn't identify you"; use the tailnet address there too.

Machines are named by name, id or id prefix. `--json` prints raw JSON. Commands that start a job return once it's queued; `--wait` waits for it (up to 30 minutes, 3 hours for base image builds).

`labctl delete win11-test` deletes a machine with its snapshots. Like the web UI, it asks you to type the machine's name; in a script, pass `--yes` instead (without a terminal and without `--yes` it refuses).

Admin-only commands (images, backups) need an admin's identity, like the web UI.
