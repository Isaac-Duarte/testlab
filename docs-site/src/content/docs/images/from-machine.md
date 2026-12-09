---
title: Base image from a machine
description: Turn a Windows machine you've set up into a base image that new machines start from.
---

Set up a Windows machine the way you need it (apps, settings, files, the ControlUp agent) and make a **base image** from it. New machines can then start from that image instead of a fresh install. Each new machine still gets its own name, password and Windows identity.

Only **Windows** machines can become base images for now. You need to own the machine (or be an admin). Everyone can create machines from the image.

## Make the image

On the machine's page, open **⋯** and choose **Make base image…**. Give it a name and, if you like, a description, then press **Make base image**. Or on the host:

```sh
labctl make-image win11-test "Win11 + Office" -d "Office 2024 and the test documents" --wait
```

Testlab then:

1. takes a safety snapshot of the machine (`before-base-image`), with its memory if it's running;
2. starts it if it was stopped, waits for Windows, signs everyone out, removes Store apps installed or updated for one user only (sysprep refuses them), and generalizes Windows with sysprep;
3. saves the disk as a new, independent base image (it doesn't depend on the catalog image the machine came from);
4. goes back to the safety snapshot and deletes it, so the machine is exactly as it was: running if it was running.

It takes about 15 minutes. The machine can't be used meanwhile, and open consoles disconnect. The image takes up to the machine's disk size on the host (usually much less), plus the machine's memory size while the job runs.

Store apps that the Store updated after setup count as installed for one user, so Notepad, Calculator, Photos, Terminal and the Store itself are usually missing on machines made from the image (the source machine keeps them). Desktop apps (installed with an .exe or .msi) aren't affected.

If anything fails or you cancel, the machine is put back the same way and no image is kept. The job log has sysprep's own error, for example a Store app it couldn't remove, or updates waiting for a restart (restart the machine, let them finish, then try again).

## The ControlUp agent in an image

To have every new machine register with ControlUp as its own device, install the agent on the machine with **Start on first boot** (Agent tab). It installs without registering; the Agent tab then says **Installed. Starts on the next restart**. Make the base image **while the machine is still running**, without restarting it: a running machine never boots for the image, so it stays unregistered. Each machine created from the image shows the agent as installed and registers on its first boot.

If the machine is stopped, it has to boot for sysprep, and the agent starts then.

## Use it

On **New machine**, pick **Windows 11**: base images made from machines are listed under **Start from**. Or press **New machine from it** on **Images**. A new machine's disk is at least the size of the image's source machine; the system's minimum size applies as for a fresh install.

## Rename or delete

Images made from machines have their own section on **Images**, with who made them, from which machine, the size and how many machines use them. Their creator or an admin can rename one or delete it. An image can't be deleted while machines are created from it: delete those first. Deleting the source machine doesn't affect the image.
