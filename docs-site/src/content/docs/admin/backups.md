---
title: Backups
description: Back up PostgreSQL 17 and the SecretBox encryption key together, and recover cleanly.
---

Back up two items together and store copies off-host:

| Item | Location | Holds |
| --- | --- | --- |
| **PostgreSQL 17 database** | `postgres` container (`postgres_data`) or system PostgreSQL | Users, sessions, invites, nodes, machines, snapshots, images, Software Packs, profiles, runbooks, settings, audit log |
| **SecretBox encryption key** | `deploy/secrets/labd_key` (Compose) or `/etc/labd/key` (bare metal), mode `0600` | ChaCha20-Poly1305 key sealing pack/runbook secrets, TOTP secrets, and guest passwords |

```sh
# Docker Compose:
cp -p deploy/secrets/labd_key /backup/labd_key
docker compose -f deploy/compose.yaml exec -T postgres \
  pg_dump -U testlab -Fc testlab > /backup/testlab.dump

# Bare metal:
sudo cp -p /etc/labd/key /backup/labd_key
sudo -u postgres pg_dump -Fc testlab > /backup/testlab.dump
```

`pg_dump` is safe online while `labd` runs.

To restore, stop `labd`, restore the key file with mode `0600` first, restore the dump with `pg_restore`, then start `labd`. Restoring the database preserves `labd_instance_id`, so worker nodes immediately recognize existing Testlab VMs as `Ours`. Starting from a fresh empty database generates a new `labd_instance_id`, making prior VMs foreign to the new instance.

## If the encryption key is lost

`labd` never overwrites an existing key file. If the key is lost:

- Sealed parameters in Pack Profiles and Runbooks cannot be decrypted and must be re-entered under **Admin → Software**.
- Existing TOTP enrollments must be cleared with `labd user reset-totp` (or by an admin) so users can re-enroll.
- Stored guest local passwords cannot be revealed; existing VMs continue running and can have passwords reset inside the guest.

## Machines & images

VM disks live on worker nodes (use [Archive](/docs/machines/archive/) for off-node snapshots). Canonical base images live in your Cloudflare R2 bucket or `LocalFS` `data_dir` (and `LocalFS` goldens can be copied to archive storage from **Images** in the Web UI; see [Base image backups](/docs/admin/storage/#base-image-backups)).
