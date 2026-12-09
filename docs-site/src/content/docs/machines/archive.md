---
title: Archive and restore
description: Keep a machine without using the host's RAM or fast disk, and bring it back later.
---

Archiving moves a machine off the host into the archive folder (often a separate drive). It keeps the machine exactly as it is, uses no RAM, and doesn't count toward anyone's disk quota. Restore it when you need it again.

## Archive

On the machine page, choose **Archive…** (on the **Overview** tab or under **More actions**), or run `labctl archive win11-test --wait`. Owner or admin.

1. The machine is shut down cleanly. Save open work first. If it doesn't shut down, use **Force stop**, then archive again.
2. Its disk is copied, compressed and self-contained, into the archive folder.
3. Its disk is removed from the host.

Snapshots are folded into the archived disk: the archive is the machine as it was when archived. The snapshot names are kept for reference only.

Archived machines are listed under **Machines → Archived**. They can't be started or opened. Large machines take a few minutes each way.

Imported machines can't be archived. If the archive is on a drive that isn't connected, archiving is refused: members are told to ask an admin, and admins get the drive and the command to mount it (see [storage](/docs/admin/storage/)).

## Restore

Open the archived machine and press **Restore…**, or `labctl restore win11-test --start --wait`. Owner or admin.

- **Start it afterwards** starts it once it's back. That needs free RAM on the host and a free running-machine slot in the owner's quota.
- Restoring needs room in the owner's disk quota.
- If its base image still exists, the restored disk is linked to it again and takes as little room as before; otherwise it comes back as a full copy.
- The archive copy is removed once the machine is back.

Deleting an archived machine deletes its archive. That needs the archive drive to be connected.
