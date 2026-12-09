---
title: Base images
description: The catalog, the first build of a base image, and downloads.
---

Every machine is a linked copy of a **base image** (golden image) for its system. An admin prepares each system once on **Images**; then anyone can create machines from it. Members see the Images page but can't change it.

## The catalog

| System | How Testlab gets it | Base image |
|---|---|---|
| **Ubuntu Server 24.04** | **Download** (Ubuntu's cloud image, checked against its published SHA-256) | ready in a few minutes; no build |
| **Ubuntu Desktop 24.04** | Built on the Ubuntu Server 24.04 image: **Download** that first | **Build base image…**, about 30 minutes, unattended; needs the Ubuntu archive |
| **Windows 11** Pro | You provide the ISO (Microsoft's download links expire): [add the file](/docs/images/register-iso/). It also needs the **virtio-win** driver disc: **Download** | **Build base image…**, about 15 minutes, unattended |
| **Windows 10** Pro 22H2 | You provide the ISO, as for Windows 11 | **Build base image…**, about 20 minutes |
| **Windows Server 2025** and **2022** Datacenter (Desktop Experience) | You provide Microsoft's **evaluation** ISO | **Build base image…**, about 20 minutes |

Other systems (Fedora, GPU desktops, macOS) are listed on **Images** with the reason they can't be used yet; they stay hidden in **New machine**.

`labctl catalog` shows the same, with what's missing for each system.

## First build (Windows)

When the ISO and virtio-win are both in the library, press **Build base image…**. Testlab:

1. writes an answer file and creates a build machine (4 vCPU, 8 GB RAM);
2. installs Windows unattended, then drivers, the guest agent, Remote Desktop and OpenSSH (last, see below);
3. generalizes Windows with sysprep;
4. saves the result as the base image and removes the build machine.

It takes about 15 minutes on a quiet host and up to an hour on a busy one, and runs on the server: you can close the tab. Once a system has been built here, **Images** shows how long builds took on this host. While a slow step runs, the build log says every minute what it is waiting for, for example "Still installing OpenSSH Server (Windows downloads it from Microsoft): 12 min". It needs 8 GB of free host RAM while it runs, and free space in the data folder for about twice the image's size. Windows 10 and 11 are installed with Microsoft's generic key, so they aren't activated. Windows Server is installed from the evaluation ISO without a key and runs for 180 days; to keep a machine longer, convert it with `DISM /Online /Set-Edition:ServerDatacenter /ProductKey:<your key> /AcceptEula`.

Every Windows base image and machine has:

- **Secure Boot on**, with Microsoft's keys (`Confirm-SecureBootUEFI` is True), and a TPM 2.0. See [Secure Boot](#secure-boot).
- **No automatic Store app updates**, so [base images made from machines](/docs/images/from-machine/) keep Notepad, Calculator, Terminal and the other Store apps.
- Remote Desktop, OpenSSH Server and the QEMU guest agent; on Windows Server, Server Manager doesn't open at sign-in.

  Windows downloads OpenSSH Server from Microsoft during the build. If that doesn't finish within 30 minutes or fails, the build carries on without it: the job ends with "…is ready, without OpenSSH Server" and a warning in its log. Testlab needs Remote Desktop and the guest agent, not SSH. To add it to a machine: **Settings → System → Optional features → OpenSSH Server**.
- A local administrator `labadmin` with its own password per machine (**Show login**). On Windows Server the built-in `Administrator` gets the same password.

## Secure Boot

New Windows machines and base-image builds boot with Secure Boot enforced: Microsoft's KEK and db certificates (the 2011 and 2023 CAs) are enrolled in their UEFI variables. When the host's firmware package ships a template with those keys (Fedora, Debian), Testlab uses it; otherwise (Arch) labd makes one from the empty template when it starts, in `<data_dir>/firmware/`. `labctl doctor` reports which (**Secure Boot keys**).

Machines that existed before keep their UEFI variables, so they stay in Secure Boot **setup mode** (Secure Boot not enforced) and work exactly as before; nothing changes on them, including their snapshots. Base images don't hold UEFI variables, so new machines from images built earlier get Secure Boot on too. `secure_boot_keys = false` in `labd.toml` goes back to setup mode for new machines.

If a build fails, its log is on the Images page (and `labctl image log <job>`). A build you stopped shows **Cancelled**. Either way, **Build again…** starts over. `labctl image build win11-24h2 --keep-vm-on-failure` keeps the failed build machine to look at.

## First build (Ubuntu Desktop)

Once the Ubuntu Server image is downloaded, press **Build base image…** on Ubuntu Desktop 24.04. Testlab:

1. creates a build machine (4 vCPU, 4 GB RAM, 25 GB disk) from the Ubuntu Server image;
2. installs Ubuntu's desktop (`ubuntu-desktop-minimal`: GNOME, Firefox) from the Ubuntu archive, sets the machine's account to sign in automatically, and turns off the screen lock and sleep;
3. clears its identity (cloud-init, machine-id, SSH host keys), so each machine made from it gets its own host name, machine-id and SSH keys on its first boot;
4. saves the result as the base image and removes the build machine.

About 30 minutes, most of it installing the desktop's packages: the build machine needs internet access to the Ubuntu archive. The base image is about 5.5 GB. Machines need at least 4 GB of RAM (the Medium size). They open on the GNOME desktop in the browser console (VNC); the password is under **Show login**, for SSH, sudo or after signing out. The desktop's graphics aren't GPU-accelerated.

## Downloads

**Download** fetches the file into the library, resumes after an interruption, and checks it against the catalog's SHA-256. A file that doesn't match is refused as damaged. labd needs outbound HTTPS for this; there's no proxy setting.

## Deleting an image

Delete images on the Images page (`labctl image delete <id>`). Testlab refuses while machines are linked copies of it and names them ("is the base of 3 machines: a, b, c"): delete those machines first. A file you added from the host is only forgotten, never deleted.

Golden-image backups (admins, command line only): `labctl image backup`, `labctl image backups`, `labctl image restore`. See [storage](/docs/admin/storage/).
