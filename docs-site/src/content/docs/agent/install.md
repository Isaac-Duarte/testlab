---
title: ControlUp agent on a machine
description: Install, check, collect logs and uninstall the ControlUp agent from a machine's Agent tab.
---

Testlab installs the ControlUp agent into a machine using an [agent profile](/docs/agent/profiles/), which sets the ControlUp tenant it reports to. Pick a profile in the New machine wizard, or later on the machine's **Agent** tab. Anyone who can use the machine can install, check and uninstall the agent.

## Two products

What gets installed is the **ControlUp Agent Manager**. Once the device registers with the tenant, the Agent Manager installs the agent itself, **ControlUp Edge DX - SIP Agent**, and the device connects. **Check status** reports both.

## Install

**Windows: automatic.** Choose a profile and press **Install agent**. The machine must be running. Testlab:

1. takes a **before-agent** snapshot (an existing one is kept), so you can go back and install again;
2. copies the installer into the machine and runs it silently with the profile's tenant, code, group and proxy;
3. checks that the agent's service runs.

About a minute; the machine keeps running. When you create a machine with a profile, the install runs after the [clean snapshot](/docs/machines/snapshots/), so clean never has the agent.

**Other systems: guided steps.** Profiles can give step-by-step instructions written by an admin (ChromeOS, for example). Press **Show the steps**, do them inside the machine and tick each one; the agent is marked installed when every step is ticked. Automatic installs on Linux aren't available yet.

### Start on first boot

**Start on first boot** (under **For a base image**) installs the agent without registering it: it registers on the **next boot** of this machine, or of each machine made from its base image, instead of now (the installer's `ONLYSTARTONBOOT=1`). The Agent tab then says **Installed. Starts on the next restart**, with **Restart now**. To give every new machine its own registration, [make a base image](/docs/images/from-machine/) from this machine while it's still running, without restarting it. Restart the machine to make it connect now.

## Check status

**Check status** reads the agent's services and version from the machine. Use it after installing by hand, too: it detects the agent.

## Collect logs

**Collect logs** zips the installer's and uninstaller's logs (`install.log`, `uninstall.log`) and the log, text and config files in the ControlUp and Smart-X folders under Program Files and ProgramData, newest first, plus the Windows Event Log entries of the ControlUp agent (sources SIP Agent, ControlUp SIP Agent and ControlUp Agent Manager, and its installer events) as text, with the tenant and registration code scrubbed out. Then **Download the newest logs**. Large files keep their last 20 MB. With labctl: `labctl agent logs win11-test -o ./logs`.

## Uninstall

**Uninstall** removes every ControlUp product from the machine, Agent Manager first (otherwise it would reinstall the agent). The machine stops reporting to ControlUp.

Going back to **clean** or **before-agent** also removes it, since those snapshots predate it.

## When an install fails

The job's message says why, in plain words. Common ones:

| Message | What to do |
|---|---|
| "… isn't running" | Start it, wait until Windows is up, and install again. |
| "The installer hit a fatal error (exit code 1603)" | **Collect logs** and look for "Return value 3" in `install.log`. |
| "Another installation is already running" (1618) | Wait for Windows Update or the other installer to finish, then try again. |
| "msiexec couldn't read the command line" (1639) | The profile's custom silent-install command has a mistake. An admin fixes it on **Agent profiles**, or goes back to the default. |
| "The registration code … can't be decrypted" | An admin enters the code again on **Agent profiles**. |

## From the command line

```sh
labctl agent install win11-test --profile "Lab tenant"
labctl agent status win11-test
labctl agent logs win11-test -o ./logs
labctl agent uninstall win11-test
```
