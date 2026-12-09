---
title: Sharing
description: Who can see, use and change a machine.
---

Everyone can **see** every machine, its snapshots and its activity. Using it is limited to its owner and admins, unless the owner **shares** it: then anyone can open and use it.

Turn sharing on with **Share** on the machine's **Overview** tab, or **More actions → Share**. Sharing is with everyone on this Testlab; there's no per-person sharing.

| | Owner | Admin | Anyone, machine shared | Anyone, not shared |
|---|---|---|---|---|
| See it, its snapshots and activity | yes | yes | yes | yes |
| Open the console, start, stop, restart, take a snapshot, show its sign-in | yes | yes | yes | no |
| Install, check or uninstall the agent, collect logs | yes | yes | yes | no |
| Go back to a snapshot, delete a snapshot, delete it | yes | yes | no | no |
| Rename it, edit notes, change sharing, archive, set its date, Keep running | yes | yes | no | no |
| Cancel a job on it | yes | yes | only jobs they started | only jobs they started |

A shared machine still belongs to its owner: it counts against the **owner's** quota, whoever starts it.
