---
title: Snapshots and Reset to clean
description: Save a point to return to, go back to it, fork independent copies, and reset a machine to right after setup.
---

A snapshot saves a machine's disk and (on running KVM machines) its memory and UEFI NVRAM. Going back to it returns the machine to that exact moment.

> **macOS Tart nodes:** Tart uses offline APFS copy-on-write snapshots. Stop a macOS machine before taking, reverting, or deleting snapshots.

## Take a snapshot

On the machine's **Snapshots** tab, press **Take snapshot**. Names are up to 64 letters, numbers, dots, dashes, or underscores, like `before-update`; a description is optional. KVM machines keep running while internal snapshots are captured.

Anyone who can use the machine can take a snapshot: its owner, admins, and everyone if it's [shared](/docs/machines/sharing/).

## The clean snapshot

When a KVM machine is created, Testlab takes a snapshot called **clean** right after OS setup, before post-boot [Software Packs](/docs/packs/install/) and manual changes. Machines created from a [custom base image with baked packs](/docs/images/from-machine/#software-packs-in-an-image) include those baked packs in **clean**.

## Reset to clean and Go back to this

- **More actions → Reset to clean…** returns the machine to **clean**.
- **Go back to this**, next to any other snapshot, returns to that state. Reverting to a running snapshot requires free RAM on the node and a running slot in the owner's quota.
- Before installing a Software Pack, Testlab takes an automatic **`before-<pack_slug>`** safety snapshot (when supported by the node) so failed installs can be undone in one click.

The revert dialog keeps **Snapshot the current state first** checked (`before-reset-<date>-<time>`) so the current state is recoverable. Uncheck it to discard current changes permanently.

When a snapshot predates installed packs, the dialog offers **Reinstall removed packs afterwards**, queuing reinstalls sequentially once the revert completes.

Only the owner and admins can revert or delete snapshots.

## Delete a snapshot

Delete unneeded snapshots from the **Snapshots** tab (owner and admins). **clean** cannot be deleted while the machine exists.

## Clone or fork a machine or snapshot

Use **More actions → Clone / Fork…** on a machine page (or **Fork** next to any snapshot on the **Snapshots** tab) to create a separate, independent copy on the same compute node without rebuilding from scratch.

- **Current state or snapshot:** works on running or stopped KVM machines, and on stopped macOS machines (or any offline macOS snapshot while the source runs).
- **Fast and independent:** clones keep their copy-on-write link to the immutable base image (reflinks / APFS `clonefile` when available) without ever linking to the source machine's mutable disk. Changing or deleting the source machine never affects its forks.
- **Fresh identity:** every fork gets a new UUID, MAC address, VNC password, and TPM state, starts stopped unless **Start after cloning** is checked, and defaults to **Normal** networking.
- **Access and quotas:** anyone who can use the source machine can fork it; the caller owns the fork.

## From the command line

```sh
labctl snapshot win11-test before-update --wait
labctl revert win11-test before-update --wait
labctl clone win11-test win11-repro --snapshot before-update --start --wait
```

`labctl revert` does not snapshot the current state first. See [labctl commands](/docs/reference/labctl/).
