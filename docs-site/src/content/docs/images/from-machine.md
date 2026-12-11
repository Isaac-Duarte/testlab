---
title: Base image from a machine
description: Generalize a configured Windows or Linux machine into a reusable base image across the cluster.
---

Configure any Testlab-created **Windows** (10, 11, Server 2022/2025) or **Linux** (Ubuntu Server/Desktop 24.04) machine with apps, settings, files, and [Software Packs](/docs/packs/install/), then capture it as a reusable **base image**. Every new machine cloned from that image still receives its own hostname, local account password, and identity.

Owners and admins can create custom base images; everyone can create machines from them. Imported machines cannot become base images.

## Make the image

On the machine page, choose **More actions → Make base image…**, enter a name and optional description, and press **Make base image**. Or via `labctl`:

```sh
labctl make-image win11-test "Win11 + Toolchain" -d "Build tools and endpoint agent" --wait
labctl make-image ubuntu-dev "Ubuntu + Docker" -d "Docker Engine and test tools" --wait
```

What happens on the owning compute node:

1. Takes an internal safety snapshot (`before-base-image`), including memory and NVRAM if running.
2. Starts the machine if stopped, waits for the guest agent, and runs each installed Software Pack's optional **`pre_image_generalize`** hook (clearing per-device IDs or tokens cleanly).
3. Generalizes the OS:
   - **Windows:** signs users out, removes any per-user Store updates that block sysprep, and runs `sysprep /generalize /oobe /shutdown /mode:vm`.
   - **Linux:** runs `cloud-init clean --logs --seed`, clears `/etc/machine-id`, removes SSH host keys and stale netplan state, and shuts down cleanly.
4. Flattens the shut-down disk (`qemu-img convert -O qcow2`), computes full-object SHA-256, uploads it via resumable 64 MiB parts to central artifact storage (R2 or `LocalFS`), and hardlinks the flattened copy into the node's own cache so it is warm immediately.
5. Reverts to and deletes `before-base-image` so the source machine returns to its exact prior state (running if it was running).

If anything fails or is cancelled, the source machine reverts to `before-base-image` and no partial image is kept.

### Windows Store apps

Sysprep refuses Store apps updated for a single user. Testlab disables automatic Store app updates (`AutoDownload = 2`) on Windows machines so inbox apps (Notepad, Calculator, Terminal, Photos) survive generalization. Manual updates in the Store still work, though any single-user updated Store app is removed during generalization so sysprep succeeds (the source machine keeps it after snapshot revert).

## Software packs in an image

Testlab records installed packs in `images.baked_packs_json` so machines created from the custom image inherit them automatically and include them in their **clean** snapshot:

- **`pre_image_generalize` hooks:** Any pack that defines `pre_image_generalize` (for example clearing a Linux agent's persisted `device_id` and token cache while keeping its configuration intact) executes automatically inside `before-base-image` so every clone registers as a distinct device.
- **Deferred start (`defer_start`):** For Windows installers that support deferred startup on next boot (such as `start_on_first_boot`), install the pack with that option enabled and run **Make base image** **while the machine is still running** (without rebooting). A running VM never reboots before sysprep, so the service stays unregistered until each clone's first boot. If the VM was stopped, booting it for sysprep starts the service; **Images** flags whether each baked pack is ready for clones.

## Use, rename, or delete

Custom base images appear under **Start from** in the New machine wizard and in **Images**. Creators and admins can rename or delete them (deletion is refused while linked clones still reference the image). Deleting the source machine never affects the custom image.
