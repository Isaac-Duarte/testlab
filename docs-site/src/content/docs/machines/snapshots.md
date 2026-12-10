---
title: Snapshots and Reset to clean
description: Save a point to return to, go back to it, and reset a machine to right after setup.
---

A snapshot saves a machine as it is: its disk and, if it's running, its memory. Going back to it returns the machine to exactly that moment, running or stopped as it was then.

## Take a snapshot

On the machine's **Snapshots** tab, press **Take snapshot**. Names are up to 64 letters, numbers, dots, dashes or underscores, like `before-update`; a description is optional. The machine keeps running. The form says how long snapshots take on this host: about 20 seconds on a quiet one, minutes while the host's disk is busy. Stopped machines can be snapshotted too.

Anyone who can use the machine can take a snapshot: its owner, admins, and everyone if it's [shared](/docs/machines/sharing/).

## The clean snapshot

When a machine is created, Testlab takes a snapshot called **clean**: the machine right after setup, before the ControlUp agent and your changes. A machine made from a [base image that has the agent](/docs/images/from-machine/#the-controlup-agent-in-an-image) is the exception: its clean includes the agent, so **Reset to clean** keeps it. It's on by default in the wizard (**Take the clean snapshot**). If the machine is slow to come up, clean is taken anyway after 15 minutes.

## Reset to clean, Go back to this

- **More actions → Reset to clean…** returns the machine to **clean**.
- **Go back to this**, next to any other snapshot, returns to that one. Going back to a snapshot taken while the machine was running starts it, so it needs the same room as **Start**: your running quota and free RAM on the host.
- After an agent install, **Go back to before-agent** returns to the snapshot taken right before it, to test the install again.

The dialog has **Snapshot the current state first** ticked: the current state is saved as `before-reset-<date>-<time>` before going back, so you can return to it. Untick it and the button says **Reset and lose changes**: that can't be undone.

Other snapshots are kept either way.

Resetting to clean removes the ControlUp agent too, because clean predates it. The dialog offers **Install the ControlUp agent again afterwards** when the machine's profile installs automatically.

Only the owner and admins can go back to a snapshot or delete one.

## Delete a snapshot

Delete snapshots you no longer need from the **Snapshots** tab (owner and admins). **clean** can't be deleted, by anyone: Reset to clean needs it. It goes when the machine is deleted.

## Clone or fork a machine or snapshot

Use **More actions → Clone / Fork…** on a machine page (or **Fork** next to any snapshot on the **Snapshots** tab) to create a separate, independent copy without rebuilding from scratch.

- **Current state or snapshot:** works whether the source machine is running or stopped. Forking a running machine's current state uses a temporary internal snapshot and removes it automatically once the copy finishes.
- **Fast and independent:** clones keep their copy-on-write link to the immutable golden base image (and use filesystem reflinks when available) while never linking to the source machine's mutable disk. Changing, snapshotting, or deleting the source machine never affects its forks.
- **Fresh identity:** every fork gets its own domain UUID, MAC address, VNC password, and TPM state, starts stopped unless **Start after cloning** is checked, and defaults to **Normal** networking.
- **Access and quotas:** anyone who can use the source machine (owner, admins, or any member if shared) can fork it; the caller owns the fork. Disk quota always applies; running quotas and host RAM admission apply when starting automatically.

## From the command line

```sh
labctl snapshot win11-test before-update --wait
labctl revert win11-test before-update --wait
labctl clone win11-test win11-repro --snapshot before-update --start --wait
```

`labctl revert` doesn't snapshot the current state first. See [labctl](/docs/reference/labctl/).
