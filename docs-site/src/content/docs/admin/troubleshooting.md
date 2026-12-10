---
title: Troubleshooting
description: Common errors and what to do about them.
---

Start with `sudo labctl doctor` and `journalctl -u labd -n 50`. Every Testlab error says what happened and, where it can, what to do.

## Signing in and reaching the portal

| Symptom | Fix |
|---|---|
| `401` / "Sign in required" in browser | Check `[auth.cloudflare_access]` in `/etc/labd/labd.toml` (`team_domain`, `aud`, `allowed_emails`). Open `https://testlab.example.com` through Cloudflare Access, not `http://127.0.0.1:7610`. |
| Session expired in browser | Reload the page so Cloudflare Access can refresh your session. |
| `403` from `labd` on browser, `labctl`, or `/mcp` | Email is not in `allowed_emails`, `Host`/`Origin` does not match `allowed_hosts`/`public_origin`, a Bearer token is missing a required scope or prefix, or a Bearer token hit a human-only admin route. |
| `429` Too Many Requests | Rate limit hit (auth failures, `create_machine`, or `guest_exec`). Wait for `Retry-After` and verify token/Access credentials. |
| `502` / `530` or the portal address doesn't load | Check `systemctl status cloudflared-testlab` and `journalctl -u cloudflared-testlab -n 50`. Confirm `curl -fsS http://127.0.0.1:7610/api/health` succeeds on the host and that the tunnel's remote ingress points to `http://127.0.0.1:7610`. |
| `cloudflared-testlab` fails to start | Confirm `/etc/cloudflared/testlab.env` exists (`0600 root:root`) with `TUNNEL_TOKEN=...` and no extra spaces, and `which cloudflared` succeeds. Re-run `sudo deploy/install.sh --skip-build`. |
| `413` uploading an agent installer | Cloudflare Free caps HTTP request bodies at 100 MiB. Use **Download latest** (`POST /api/agent-profiles/{id}/installers/{os}/download`) so the host downloads the installer directly. |
| "Couldn't reach Testlab" in the browser | labd stopped or restarted: `systemctl status labd`. |
| The wrong person is admin | Stop labd, then `sudo sqlite3 <data_dir>/labd.sqlite "UPDATE users SET role='admin' WHERE login='you@example.com'"`, start labd. |

## labd

| Symptom | Fix |
|---|---|
| labd won't start | `journalctl -u labd -n 50`. Usually a config error (it names the key) or a folder it can't write. |
| "read-only file system" | A storage setting changed without re-running the installer: `sudo deploy/install.sh --skip-build`. |
| "No libvirt backend is set up on this host" | `id labd` must list `libvirt`; `sudo systemctl restart labd`; `labctl doctor`. |
| Jobs failed with "try again" after an upgrade | Expected: labd restarted. Run them again. |
| Port 7610 is taken | Set `listen` in `/etc/labd/labd.toml`, update the Cloudflare Tunnel remote ingress target port to match, and re-run `sudo deploy/install.sh --skip-build`. |

## Machines

| Message | Fix |
|---|---|
| "the host can't fit … of RAM right now" | Stop machines, pick a smaller size, or lower the [RAM reserve](/docs/admin/capacity/). |
| "you already have 3 running machines, the limit is 3" | Stop one, or raise the person's quota on Team and capacity. |
| "this would go over your quota: … disk" | Delete or [archive](/docs/machines/archive/) a machine, or raise the quota. |
| "Another operation is already running on this machine" | Wait for it or cancel it on the machine page. |
| "… didn't shut down within 180s" | Use **Force stop**. |
| "No installer or base image is available for …" | Prepare it on [Images](/docs/images/catalog/). |
| "… is the base of N machines" (deleting an image) | Delete those machines first. |
| Machines get an address but no internet | `sudo systemctl restart testlab-docker-user`, then `sudo labctl doctor`. |
| "needs about … free on …, but only … is free there" | Free space there, or [move the location](/docs/admin/storage/#moving-a-location-migrate-storage). |
| "The storage drive at … isn't connected" | Plug it in and `sudo mount <mountpoint>`. |

## Consoles

| Message | Fix |
|---|---|
| "Testlab's console service (guacd) isn't reachable" | `docker compose -f /usr/local/share/testlab/guacd/compose.yaml up -d`; logs: `docker logs testlab-guacd`. |
| Reconnects and gives up | The machine restarted or stopped: check it's running, then **Reconnect**. |

## ControlUp agent

| Message | Fix |
|---|---|
| "The installer hit a fatal error (exit code 1603)" | **Collect logs**, look for "Return value 3" in `install.log`. |
| "Another installation is already running" (1618) | Wait for Windows Update or the other installer, then retry. |
| "The registration code of profile … can't be decrypted" | The key changed: enter the code again on Agent profiles. See [backups](/docs/admin/backups/). |
| Installed but not in the ControlUp console | If it was installed with **Start on first boot**, it registers on the next restart. |
