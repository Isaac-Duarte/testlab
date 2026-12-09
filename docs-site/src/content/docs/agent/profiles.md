---
title: Agent profiles
description: Admins set up which ControlUp tenant machines report to, and how the agent is installed per system.
---

An agent profile is a ControlUp tenant, its device registration code, and an install method per system. People pick a profile when they create a machine or on its **Agent** tab. Admins manage profiles on **Agent profiles**; members see profile names and methods, not the tenant or code.

## Create a profile

Press **New profile** and fill in:

| Field | |
|---|---|
| **Profile name** | Shown when creating a machine, e.g. `Lab tenant`. |
| **Tenant** | The tenant's host name, exactly as the ControlUp console shows it, e.g. `<tenant>.example.com`. |
| **Registration code** | The device registration code from the ControlUp console. Copy it whole: no spaces, never split. Stored encrypted. |
| **Device group** | Optional: the device group to join (`GROUP=`). |
| **Proxy** | Optional: `host:port` to reach ControlUp through (`PROXY=`). |
| **Proxy test IP** | Optional, Linux only, needs a proxy. |

Then **Install method per OS**:

- **Automatic** (Windows): Testlab installs it. The installer is either downloaded from ControlUp (the default; refreshed after a day, or with **Download now**) or an MSI you upload (**Upload installer**). The **Silent-install command** is a template; the default is

  ```
  msiexec /i "{installer}" /qn DEVREGCODE="{code}" TENANT="{tenant}" ALLUSERS=1 /l*v "{log}"
  ```

  Testlab adds `GROUP=`, `PROXY=` and, for [Start on first boot](/docs/agent/install/#start-on-first-boot), `ONLYSTARTONBOOT=1`, unless the command already sets them.

  A custom command is checked when you save it. msiexec needs one `/i "{installer}"`, a quiet switch (`/qn`, `/quiet` or `/passive`) and a file after `/l*v`; it doesn't know `/silent`. Given a command it can't read, msiexec shows its help dialog and waits, so Testlab refuses it rather than let the install hang.
- **Automatic** (Linux): Testlab runs ControlUp's install script, downloaded from ControlUp (the default) or uploaded (`.sh`, or a `.deb`/`.rpm` with your own command). Switching to Automatic fills in the default command:

  ```
  /bin/sh "{installer}" -t "{tenant}" -d "{code}"
  ```

  Testlab adds `-g`, `-p` and `-x` from the profile unless the command has them. Each part goes to the machine as its own argument, without a shell, so shell operators (`|`, `&&`, `;`, `>`, `$(…)`) are refused. For the script, only its options (`-t -d -p -x -g`) are accepted, each with a value; `-t` and `-d` are required. A `.deb` works with e.g. `dpkg -i "{installer}"`.
- **Guided steps**: steps you write (Markdown), shown as a checklist on the machine's Agent tab. Use this for ChromeOS.
- **Off**: the profile isn't offered for that system. New profiles start here for Linux (switch it to Automatic), ChromeOS (pick Guided and add steps) and macOS (no automatic install yet).

**Create profile** stays disabled until the name, tenant and registration code are filled in; the form says which are missing. If Testlab refuses a value when you save, the error is shown on that field (for example the install command), not as a pop-up.

## The registration code

Only admins can see a saved code (**Show** on the profile), and every reveal is in the audit log. Installs don't need anyone to see it. **Change code** replaces it.

The help under the code field ("Where do I find the registration code?") is text you edit for your team, in Markdown.

If the server's encryption key is ever lost, every profile's code must be entered again. See [backups](/docs/admin/backups/).

Placeholders only on this page: never paste a real tenant or code into docs, tickets or chat.
