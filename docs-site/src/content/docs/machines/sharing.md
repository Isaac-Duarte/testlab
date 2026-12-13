---
title: Visibility, sharing, tags, and transfer
description: Private-by-default machine visibility, group and direct colleague sharing, tags, and admin ownership transfer.
---

Machines are **private by default**: only the owner, **Admins**, and **Operators** (for fleet operations) can see a private machine. Private machines are filtered out of machine lists, API responses, and live SSE (`/api/events`) streams for unauthorized users.

## Visibility & sharing

Configure visibility when creating a machine or from its **Overview** tab (**Visibility & sharing**):

- **Private (default):** visible only to the owner (plus Admins and Operators).
- **Group:** visible and controllable by members of the machine's assigned [group](/docs/admin/access/#groups--projects) (`Viewer` group members get read-only access and view-only console).
- **Everyone:** visible to all signed-in users (`Member` and `Operator` can control it; `Viewer` can observe it read-only).
- **Direct colleague shares:** the owner or an Admin can additionally share any machine directly with specific people (picked from the user directory) with either **View** (read-only + view-only console) or **Control** (full operation) access.

| Action | Owner / Admin | Operator | Member (`Control` / `Group` / `Everyone`) | Member (`View` share) | Viewer (`Group` / `Everyone` / direct share) |
| --- | --- | --- | --- | --- | --- |
| See machine, metrics, snapshots, recordings, and activity | yes | yes (all) | yes | yes | yes |
| Browser console | full | full on own/shared; view-only otherwise | full | view-only | view-only |
| Start, stop, hibernate, restart, move, take snapshot, show sign-in | yes | yes (infra ops + own/shared) | yes | no | no |
| Install/uninstall/check Software Packs, collect logs, run runbooks | yes | yes (own/shared) | yes | no | no |
| Revert/delete snapshots, delete machine, edit visibility/shares/tags/expiry | yes | own only | no | no | no |
| Transfer ownership to another user | Admin only | no | no | no | no |

A shared machine always counts against its **owner's** quota (and its **group's** quota when assigned to a group with caps), whoever starts it.

## Machine tags

Attach up to 16 lowercase tags (`[a-z0-9._-]`, such as `qa-env` or `release-2.4`) at creation (`--tag` in `labctl create` / `tags` in MCP) or inline on the **Overview** tab. Filter the fleet by **Node**, **Group**, or **Tag** on **Machines**, via `labctl machines --node <id> --group <uuid> --tag <tag>`, or via MCP `list_machines`.

## Transfer ownership

Admins can reassign a machine's owner from **Overview → Transfer owner…** (or `POST /api/machines/{id}/transfer`, human Admin session), optionally updating or clearing its group and overriding the recipient's personal quota. Transfers are audit-logged (`machine.transfer`).
