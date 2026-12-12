---
title: Troubleshooting
description: Common errors across the controller, PostgreSQL, R2/LocalFS storage, worker nodes, consoles, and Software Packs.
---

Start with `labctl doctor` on the controller, `lab-node doctor` on compute workers, and `docker compose -f deploy/compose.yaml logs -n 50 labd` (or `journalctl -u labd -n 50` on bare metal).

## Control plane, PostgreSQL & auth

| Symptom | Fix |
| --- | --- |
| `labd` exits at startup with advisory leader-lock error | Another `labd` process already holds the single-active PostgreSQL lock (`PgAdvisoryLock`). Stop the duplicate instance before starting. |
| `labd` refuses to boot with R2 config error | Check `LABD_R2_*` / `[artifacts]` settings and confirm `secret_access_key_file` is readable (`0600`; in Docker Compose, include `deploy/compose.r2.yaml`). `labd` fails fast rather than silently falling back to local disk. |
| `401` / "Sign in required" | Sign in at `https://<TESTLAB_DOMAIN>`, or open the first-boot bootstrap link logged by `labd` on an empty database. |
| Lost password or TOTP authenticator | An admin can issue a single-use reset link or clear TOTP from **Admin → Team and invites**, or run `labd user reset-password <email>` / `labd user reset-totp <email>` on the controller. |
| `403` on browser, `labctl`, or `/mcp` | Verify `allowed_hosts` / `public_origin`, confirm `labd.Caddyfile` strips `CF-Connecting-IP`, check token scopes (`lab:read`, `lab:vm`, `lab:packs`, `lab:guest`) and `machine_prefix`, and note that admin/node/pack-authoring/console routes reject Bearer tokens. |
| `429` Too Many Requests | Rate limit hit (login/TOTP, auth failures, `create_machine`, or `guest_exec`). Wait for `Retry-After`. |

## Worker nodes (`lab-node`)

| Symptom | Fix |
| --- | --- |
| Worker node shows **Offline** | On the worker host run `lab-node status` and `journalctl -u lab-node -n 50` (Linux) or `tail -f ~/Library/Logs/lab-node.stderr.log` (macOS). Confirm outbound WSS to `https://<domain>/api/node/ws` succeeds. |
| Linux KVM VMs get an IP but no internet on a Docker host | On the KVM worker host, run `sudo lab-node doctor` and `sudo lab-node service install --with-docker-user` so `testlab-docker-user.service` allows `virbr+` in `DOCKER-USER`. |
| Slow network option unavailable on a KVM node | Confirm `lab-node.service` has `AmbientCapabilities=CAP_NET_ADMIN` and restart `lab-node`. |
| `409 Conflict` moving a machine into an isolated group | Isolated groups are node-pinned (`ebtables` on one host's bridge). Create the machine on that group's node or pick a new group name. |
| `lab-node join` fails behind Cloudflare Access | Add a Cloudflare Access **Bypass** policy scoped to `/api/node/*`, or pass `--cf-client-id` + `--cf-client-secret-file`. |

## Storage, R2 & machines

| Symptom | Fix |
| --- | --- |
| Browser R2 ISO or pack upload fails after uploading parts | Ensure the R2 bucket CORS policy includes `"ExposeHeaders": ["ETag"]` and exact `AllowedOrigins` matching `public_origin`. See [Storage and R2](/docs/admin/storage/). |
| "The storage drive at … isn't connected" (`LocalFS`) | Plug in the removable drive and run `sudo mount <mountpoint>`. |
| "read-only file system" on bare-metal `LocalFS` | Re-run `sudo deploy/install.sh --skip-build` after changing storage paths in `labd.toml`. |
| "needs about … free on …, but only … is free there" | Free disk space on the target node or central store, or [move a LocalFS location](/docs/admin/storage/#moving-a-location-migrate-storage). |
| "… is the base of N machines" | Delete linked-clone machines referencing the image first. |

## Consoles

| Symptom | Fix |
| --- | --- |
| "Testlab's console service (guacd) isn't reachable" | In Compose, check `docker compose -f deploy/compose.yaml ps guacd` (`network_mode: service:labd`, `127.0.0.1:4822`). On bare metal, check `docker logs testlab-guacd`. |
| Console disconnects and cannot reconnect | Confirm the machine is running and its worker node is **Online**, then press **Reconnect**. |

## Software packs & runbooks

| Symptom | Fix |
| --- | --- |
| Pack install failed on Windows (exit `1603` / `1618`) | Press **Collect logs** on the **Software** tab to inspect scrubbed logs (`1618` = another installer running; retry once finished). Revert to `before-<pack_slug>` to retry cleanly. |
| "secret … can't be decrypted" | The `SecretBox` key changed; re-enter sealed values on **Admin → Software → Profiles**. See [Backups](/docs/admin/backups/). |
| Pack shows **Installed · starts on next boot** | Installed with a `defer_start` option (ready for [Make base image](/docs/images/from-machine/#software-packs-in-an-image)). Restart the machine to start the service normally. |
