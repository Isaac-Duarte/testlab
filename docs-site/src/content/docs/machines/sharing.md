---
title: Sharing
description: Who can see, use, and change a machine.
---

Everyone can **see** every machine, its snapshots, and its activity. Using it is limited to its owner and admins unless the owner **shares** it, allowing any member to open and use it.

Toggle sharing with **Share** on the machine's **Overview** tab or **More actions → Share**. Sharing is cluster-wide (no per-person ACLs).

| Action | Owner | Admin | Member (shared) | Member (not shared) |
| --- | --- | --- | --- | --- |
| See machine, snapshots, and activity | yes | yes | yes | yes |
| Open console, start, stop, hibernate, restart, take snapshot, show sign-in | yes | yes | yes | no |
| Install/uninstall/check Software Packs, collect logs, run curated runbooks | yes | yes | yes | no |
| Revert or delete snapshots, delete machine | yes | yes | no | no |
| Rename, edit notes, toggle sharing, archive, set expiry, Keep running | yes | yes | no | no |
| Cancel a job on it | yes | yes | own jobs only | own jobs only |

A shared machine always counts against its **owner's** quota, whoever starts it.
