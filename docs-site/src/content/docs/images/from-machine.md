---
title: Base image from a machine
description: Turn a Windows or Linux machine you've set up into a base image that new machines start from.
---

Set up a Windows or Linux machine the way you need it (apps, packages, settings, files, the ControlUp agent) and make a **base image** from it. New machines can then start from that image instead of a fresh install. Each new machine still gets its own name, password and identity.

Any **Windows** (10, 11, Server 2022 and 2025) or **Linux** (Ubuntu Server 24.04 and Ubuntu Desktop 24.04) machine created in Testlab can become a base image. Imported machines can't. You need to own the machine (or be an admin). Everyone can create machines from the image.

## Make the image

On the machine's page, open **⋯** and choose **Make base image…**. Give it a name and, if you like, a description, then press **Make base image**. Or on the host:

```sh
labctl make-image win11-test "Win11 + Office" -d "Office 2024 and the test documents" --wait
labctl make-image ubuntu-dev "Ubuntu + Docker" -d "Docker Engine and test tools" --wait
```

Testlab then:

1. takes a safety snapshot of the machine (`before-base-image`), with its memory if it's running;
2. starts it if it was stopped, waits for the guest agent and first-boot setup to finish, and generalizes the machine:
   - **Windows**: signs everyone out, removes any Store apps updated for one user only (sysprep refuses them; normally there are none, see below), and generalizes Windows with sysprep;
   - **Linux**: resets cloud-init (`cloud-init clean --logs --seed`), clears `/etc/machine-id` (and `/var/lib/dbus/machine-id` if it is a regular file), removes SSH host keys (`/etc/ssh/ssh_host_*`) and stale netplan state, scrubs any ControlUp Linux agent device identity so clones register separately, syncs disks and shuts down cleanly;
3. saves the disk as a new, independent base image (it doesn't depend on the catalog image the machine came from);
4. goes back to the safety snapshot and deletes it, so the machine is exactly as it was: running if it was running.

It takes about 3 minutes on Linux and about 15 minutes on Windows on a quiet host (the dialog shows how long it took here before), and longer while the host's disk is busy; the job shows how far saving the image is, in percent. The machine can't be used meanwhile, and open consoles disconnect. The image takes up to the machine's disk size on the host (usually much less), plus the machine's memory size while the job runs.

### Windows Store apps

Store apps (Notepad, Calculator, Terminal, Photos, the Store itself) are kept in the image. sysprep refuses a Store app that was updated for one user only, and the Store updates the inbox apps within minutes of a machine going online, so Windows machines in Testlab don't update Store apps automatically: they have the machine policy *Turn off Automatic Download and Install of updates* (`HKLM\SOFTWARE\Policies\Microsoft\WindowsStore`, `AutoDownload` = 2), plus the Store's own setting and no suggested apps. Updating an app by hand in the Store still works.

If a Store app was updated anyway (by hand, or on a machine created before this policy), the job removes it so sysprep can run: machines made from the image lack it, and the job log lists it. The source machine keeps it. Desktop apps (installed with an .exe or .msi) aren't affected.

To let the Store update apps on one machine, run as administrator:

```powershell
reg delete HKLM\SOFTWARE\Policies\Microsoft\WindowsStore /v AutoDownload /f
reg delete HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\WindowsStore\WindowsUpdate /v AutoDownload /f
```

A base image made from that machine then loses the apps the Store updated.

If anything fails or you cancel, the machine is put back the same way and no image is kept. On Windows, the job log has sysprep's own error, for example a Store app it couldn't remove, or updates waiting for a restart (restart the machine, let them finish, then try again).

## The ControlUp agent in an image

- **Linux**: if the ControlUp Linux agent (`avaceesip`) is installed on the machine, Testlab stops it during generalization and clears its persisted device identity (`DeviceAccessToken.txt`, `uid.txt`, and `device_id` in `settings.json`) while keeping the service enabled and its tenant and registration code intact. Each machine created from the image registers with ControlUp as its own device on first boot, whether the source machine was running or stopped.
- **Windows**: to have every new machine register with ControlUp as its own device, install the agent on the machine with **Start on first boot** (Agent tab). It installs without registering; the Agent tab then says **Installed. Starts on the next restart**. Make the base image **while the machine is still running**, without restarting it: a running machine never boots for the image, so it stays unregistered. Each machine created from the image shows the agent as installed and registers on its first boot. Its **clean** snapshot includes the agent, so **Reset to clean** keeps it.

  If a Windows machine is stopped, it has to boot for sysprep, and the agent starts then. **Images** says which is which: **(starts on first boot)** after the agent version when it hadn't started, **(already started on** *machine***)** when it had. New machine warns before you use one of the latter: its machines may not register as new devices.

  **Restart now…** on the Agent tab asks first: restarting starts the agent and registers the machine, after which a base image made from it no longer registers each copy on its own. The dialog offers **Make base image…** instead.

## Use it

On **New machine**, pick the system the machine runs (for example **Windows 11**, **Ubuntu Server 24.04** or **Ubuntu Desktop 24.04**): base images made from machines are listed under **Start from**. Or press **New machine from it** on **Images**. A new machine's disk is at least the size of the image's source machine; the system's minimum size applies as for a fresh install.

## Rename or delete

Images made from machines have their own section on **Images**, with who made them, from which machine, the size and how many machines use them. Their creator or an admin can rename one or delete it. An image can't be deleted while machines are created from it: the refusal names them, delete those first. Deleting the source machine doesn't affect the image.
