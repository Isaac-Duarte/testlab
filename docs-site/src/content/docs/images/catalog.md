---
title: Base images
description: The catalog, the first build of a base image, and downloads.
---

Every machine is a linked copy of a **base image** (golden image) for its system. An admin prepares each system once on **Images**; then anyone can create machines from it. Members see the Images page but can't change it.

## The catalog

| System | How Testlab gets it | Base image |
|---|---|---|
| **Ubuntu Server 24.04** | **Download** (Ubuntu's cloud image, checked against its published SHA-256) | ready in a few minutes; no build |
| **Windows 11** Pro | You provide the ISO (Microsoft's download links expire): [add the file](/docs/images/register-iso/). It also needs the **virtio-win** driver disc: **Download** | **Build base image…**, about 15 minutes, unattended |

Other systems (Ubuntu Desktop, Windows Server, Fedora, ChromeOS Flex, GPU desktops, macOS) are listed with the reason they can't be used yet.

`labctl catalog` shows the same, with what's missing for each system.

## First build (Windows)

When the ISO and virtio-win are both in the library, press **Build base image…**. Testlab:

1. writes an answer file and creates a build machine (4 vCPU, 8 GB RAM);
2. installs Windows unattended, then drivers, the guest agent, Remote Desktop and OpenSSH;
3. generalizes Windows with sysprep;
4. saves the result as the base image and removes the build machine.

It takes about 15 minutes, sometimes longer, and runs on the server: you can close the tab. It needs 8 GB of free host RAM while it runs, and free space in the data folder for about twice the image's size. Windows is installed with Microsoft's generic key, so it isn't activated.

If a build fails, its log is on the Images page (and `labctl image log <job>`). **Build again…** starts over. `labctl image build win11-24h2 --keep-vm-on-failure` keeps the failed build machine to look at.

## Downloads

**Download** fetches the file into the library, resumes after an interruption, and checks it against the catalog's SHA-256. A file that doesn't match is refused as damaged. labd needs outbound HTTPS for this; there's no proxy setting.

## Deleting an image

Delete images on the Images page (`labctl image delete <id>`). Testlab refuses while machines are linked copies of it ("is the base of 3 machines"): delete those machines first. A file you added from the host is only forgotten, never deleted.

Golden-image backups (admins, command line only): `labctl image backup`, `labctl image backups`, `labctl image restore`. See [storage](/docs/admin/storage/).
