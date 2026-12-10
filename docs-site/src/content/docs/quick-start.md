---
title: Quick start
description: Open Testlab, create a machine, open it, take a snapshot and reset it.
---

1. **Open Testlab.** Use the address your admin gave you, for example `https://testlab.example.com`, and sign in through Cloudflare Access. There is no separate Testlab password: your allowlisted email is your Testlab identity.

2. **Create a machine.** On **Machines**, press **New machine**. Pick a system, keep the **Medium** size, skip the agent if you don't need it, name it and press **Create machine**. The wizard says how long it usually takes on this host: about a minute for Ubuntu Server and 8 for Windows 11 (it restarts once) when the host isn't busy. Only systems with a ready [base image](/docs/images/catalog/) appear in the wizard; if none are available yet, an admin prepares one on **Images** first.

3. **Open it.** Press **Open desktop** (or **Open terminal** for a server). The screen opens in the browser tab. **Send Ctrl+Alt+Del** and **Clipboard** are in the toolbar. Closing the tab leaves the machine running.

4. **Take a snapshot.** On the machine's **Snapshots** tab, press **Take snapshot** and give it a name like `before-update`. It saves disk and memory; the machine keeps running.

5. **Reset.** To undo everything since setup, choose **More actions → Reset to clean…**. To return to your own snapshot, press **Go back to this** next to it. Both offer to snapshot the current state first, so you can change your mind.

When you're done, **Hibernate** or **Stop** the machine: neither uses RAM. Running machines nobody uses are [hibernated automatically](/docs/machines/lifecycle/) after a few hours.

Next: [sizes and quotas](/docs/machines/create/), [snapshots](/docs/machines/snapshots/), [the console](/docs/machines/console/).
