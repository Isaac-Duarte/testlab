---
title: ControlUp agent on a machine
description: Install, check, collect logs and uninstall the ControlUp agent from a machine's Agent tab.
---

Testlab installs the ControlUp agent into a machine using an [agent profile](/docs/agent/profiles/), which sets the ControlUp tenant it reports to. Pick a profile in the New machine wizard, or later on the machine's **Agent** tab. Anyone who can use the machine can install, check and uninstall the agent.

## Two products

On Windows, what gets installed is the **ControlUp Agent Manager**. Once the device registers with the tenant, the Agent Manager installs the agent itself, **ControlUp Edge DX - SIP Agent**, and the device connects. **Check status** reports both.

On Linux, ControlUp's install script (`sip-install-v2.sh`) installs the **ControlUp Edge DX agent** directly: `/usr/local/avacee/sipagent`, run by the systemd service `avaceesip.service`. There's no Agent Manager.

## Install

**Windows: automatic.** Choose a profile and press **Install agent**. The machine must be running. Testlab:

1. takes a **before-agent** snapshot (an existing one is kept), so you can go back and install again;
2. copies the installer into the machine and runs it silently with the profile's tenant, code, group and proxy;
3. checks that the agent's service runs.

About a minute; the machine keeps running. When you create a machine with a profile, the install runs after the [clean snapshot](/docs/machines/snapshots/), so clean never has the agent.

**Linux: automatic.** Same steps, when the profile's Linux method is Automatic. Testlab copies the install script into `/var/tmp/testlab-agent/` and runs it as root with `-t <tenant> -d <code>`, plus `-g`, `-p` and `-x` from the profile. The machine needs internet access: the script downloads the agent from ControlUp. The script's output (tenant and code removed) is in the job's log.

**Other systems: guided steps.** Profiles can give step-by-step instructions written by an admin (ChromeOS, for example). Press **Show the steps**, do them inside the machine and tick each one; the agent is marked installed when every step is ticked.

### Start on first boot

**Start on first boot** (Windows only, under **For a base image**) installs the agent without registering it: it registers on the **next boot** of this machine, or of each machine made from its base image, instead of now (the installer's `ONLYSTARTONBOOT=1`). The Agent tab then says **Installed. Starts on the next restart**, with **Restart now**. To give every new machine its own registration, [make a base image](/docs/images/from-machine/) from this machine while it's still running, without restarting it. Restart the machine to make it connect now.

## Check status

**Check status** reads the agent's services and version from the machine, through the QEMU guest agent. **Start** and **Restart** finish once the guest agent answers, so Check status works right after them. If Windows (or Linux) is still starting, Check status says so: try again in a minute. Use it after installing by hand, too: it detects the agent. On Linux it looks for packages and systemd services named `controlup` or `avacee`, and for the script's `/usr/local/avacee/sipagent`. The version is shown when the agent came as a package.

## Collect logs

**Collect logs** zips the installer's and uninstaller's logs (`install.log`, `uninstall.log`) and the log, text and config files in the ControlUp and Smart-X folders under Program Files and ProgramData, newest first, plus the Windows Event Log entries of the ControlUp agent (sources SIP Agent, ControlUp SIP Agent and ControlUp Agent Manager, and its installer events) as text, with the tenant and registration code scrubbed out. On Linux: the install and uninstall output, the files in `/var/log/avacee/`, log, text and config files whose path contains `controlup` or `avacee`, and the systemd journal of each agent service. Then **Download the newest logs**. Large files keep their last 20 MB. With labctl: `labctl agent logs win11-test -o ./logs`.

## Uninstall

**Uninstall** removes every ControlUp product from the machine, Agent Manager first (otherwise it would reinstall the agent). On Linux it removes an agent package with the package manager, and the script's install the way the script made it (the service, `/usr/local/avacee`, `/var/log/avacee`). The machine stops reporting to ControlUp.

Going back to **clean** or **before-agent** also removes it, since those snapshots predate it.

## When an install fails

The job's message says why, in plain words. Common ones:

| Message | What to do |
|---|---|
| "… isn't running" | Start it, wait until the system is up, and install again. |
| "couldn't download the agent from ControlUp" (Linux, exit code 2 or 3) | The machine has no internet access to `downloads.sip.controlup.com`. Check its network and try again. |
| "The Linux install command won't work: …" | An admin fixes the profile's Linux command on **Agent profiles**, or goes back to the default. |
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
