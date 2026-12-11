---
title: Quick start
description: Sign in to Testlab, create a machine, open its console, take a snapshot, and reset it.
---

1. **Open Testlab.** Use the address your admin gave you (for example `https://testlab.example.com`) and sign in with your invited account, OIDC provider, or Cloudflare Access. Set up optional TOTP 2FA under **Settings → Security**.

2. **Create a machine.** On **Machines**, press **New machine**. Pick a system (Windows, Linux, or macOS if a Mac node is online), keep the **Medium** size, select any [Software Packs](/docs/packs/install/) to install automatically, choose a target node (or leave **Auto** for cache-aware placement), name it, and press **Create machine**. Only systems with a ready [base image](/docs/images/catalog/) appear in the wizard; if none are available yet, an admin prepares one on **Images** first.

3. **Open it.** Press **Open desktop** (or **Open terminal** for a server). The screen opens in the browser tab. **Send Ctrl+Alt+Del**, **Clipboard**, and **Record** are in the toolbar. Closing the tab leaves the machine running.

4. **Take a snapshot.** On the machine's **Snapshots** tab, press **Take snapshot** and give it a name like `before-update`. On KVM nodes, it saves disk and memory while the machine keeps running (stop macOS machines before taking APFS snapshots).

5. **Reset or fork.** Choose **More actions → Reset to clean…** to undo everything since setup, **Go back to this** next to any snapshot, or **Clone / Fork…** to branch an independent copy without rebuilding. Both reset flows offer to snapshot the current state first.

When finished, **Hibernate** or **Stop** the machine: neither uses RAM. Running machines nobody uses are [hibernated automatically](/docs/machines/lifecycle/) after a few hours.

Next: [sizes and quotas](/docs/machines/create/), [snapshots](/docs/machines/snapshots/), [software packs](/docs/packs/install/), [the console](/docs/machines/console/).
