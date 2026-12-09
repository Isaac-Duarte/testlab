---
title: Backups
description: What to back up, and what happens if the encryption key is lost.
---

Back up two things together, and keep the copies somewhere other than the host:

| What | Where | Why |
|---|---|---|
| **The database** | `<data_dir>/labd.sqlite` (`db_path`) | People, roles, quotas, machines' records, snapshots list, agent profiles, settings, audit log |
| **The encryption key** | `/etc/labd/key` (`key_file`) | Decrypts registration codes and machines' local passwords in the database |

```sh
sudo cp -p /etc/labd/key /backup/labd-key
sudo sqlite3 /srv/controlup/testlab-data/labd.sqlite ".backup '/backup/labd.sqlite'"
```

`.backup` is safe while labd runs. Adjust the database path if you changed `data_dir` or `db_path`.

To restore, stop labd, put both back (the key with mode `600`, owned by `labd`), then start labd.

## If the key is lost

labd never replaces an existing key, but if it's gone:

- every agent profile's registration code must be entered again (**Agent profiles → Change code**); until then installs with it fail with "can't be decrypted";
- machines' local passwords can't be shown any more. The machines still work; sign in another way and reset the password.

## Machines and images

Machine disks aren't in these backups. To keep a machine off the host, [archive](/docs/machines/archive/) it. Base images can be copied to the archive with `labctl image backup` (see [storage](/docs/admin/storage/#base-image-backups)), or rebuilt from the catalog.

A database restored on a new install keeps its identity, so its machines are still recognised as its own. Starting from an empty database instead makes Testlab ignore the machines the old one created.
