---
title: Add your own ISO
description: Upload installer ISOs directly from the browser or labctl using resumable 64 MiB parts, or register a local file.
---

Windows ISOs cannot be downloaded automatically because Microsoft's download links expire. Admins upload ISOs directly through the Web UI or `labctl` (resumable 64 MiB uploads to Cloudflare R2 or `LocalFS`), or register a file already present on a `LocalFS` controller host.

## Download the ISO

Get a 64-bit English ISO:

- Windows 11: [microsoft.com/software-download/windows11](https://www.microsoft.com/software-download/windows11)
- Windows 10: [microsoft.com/software-download/windows10ISO](https://www.microsoft.com/software-download/windows10ISO)
- Windows Server 2025 / 2022: the **evaluation** ISO from the Microsoft Evaluation Center ([2025](https://www.microsoft.com/evalcenter/download-windows-server-2025), [2022](https://www.microsoft.com/evalcenter/download-windows-server-2022)).

## Upload from the browser or `labctl` (recommended)

1. **Web UI:** On **Images**, press **Upload ISO…** next to the catalog item and pick the `.iso` file. The browser streams fixed **64 MiB** parts directly to Cloudflare R2 (presigned multipart) or `labd` (`LocalFS` chunked upload), computing SHA-256 incrementally without hitting single-request size caps.
2. **CLI (`labctl`):**
   ```sh
   labctl image upload win11-24h2 ~/Downloads/Win11_24H2_English_x64.iso
   ```
   `labctl` automatically handles both R2 presigned multipart uploads (re-signing expired 15-minute part URLs cleanly) and `LocalFS` resumable chunked uploads (`HEAD`/`PATCH`).

> **Cloudflare R2 browser uploads:** Ensure your R2 bucket CORS rule includes `"ExposeHeaders": ["ETag"]` and exact `AllowedOrigins` matching `public_origin`. See [Storage and R2](/docs/admin/storage/).

## Register a file already on a `LocalFS` controller host

On bare-metal `LocalFS` deployments where the ISO is already on the controller host (readable by `labd`), register it in place without copying:

```sh
labctl image add win11-24h2 /srv/iso/Win11_x64.iso --wait
```

Testlab verifies SHA-256 and never moves, alters, or deletes registered host files.

Once the ISO is ready, [build the base image](/docs/images/catalog/#first-build-windows).
