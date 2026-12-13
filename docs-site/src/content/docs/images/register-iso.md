---
title: Add your own ISO
description: Upload installer ISOs directly from the Web UI using resumable 64 MiB parts, or register a local file on a LocalFS controller.
---

Windows ISOs cannot be downloaded automatically because Microsoft's download links expire. **Admins** and **Operators** upload ISOs directly through the Web UI (resumable 64 MiB uploads to Cloudflare R2 or `LocalFS`), or register a file already present on a `LocalFS` controller host. ISO upload and registration require a human Admin or Operator session (`403` for Bearer API tokens).

## Download the ISO

Get a 64-bit English ISO:

- Windows 11: [microsoft.com/software-download/windows11](https://www.microsoft.com/software-download/windows11)
- Windows 10: [microsoft.com/software-download/windows10ISO](https://www.microsoft.com/software-download/windows10ISO)
- Windows Server 2025 / 2022: the **evaluation** ISO from the Microsoft Evaluation Center ([2025](https://www.microsoft.com/evalcenter/download-windows-server-2025), [2022](https://www.microsoft.com/evalcenter/download-windows-server-2022)).

## Upload from the Web UI (recommended)

On **Images**, press **Upload ISO…** next to the catalog item and pick the `.iso` file. The browser streams fixed **64 MiB** parts directly to Cloudflare R2 (presigned multipart) or `labd` (`LocalFS` chunked upload), computing SHA-256 incrementally without hitting single-request size caps.

> **Cloudflare R2 browser uploads:** Ensure your R2 bucket CORS rule includes `"ExposeHeaders": ["ETag"]` and exact `AllowedOrigins` matching `public_origin`. See [Storage and R2](/docs/admin/storage/).

## Register a file already on a `LocalFS` controller host

On bare-metal `LocalFS` deployments (`storage_backend = "local_fs"`), open **Images** in the Web UI and register a **Controller local path** already readable by `labd` in place without copying (`POST /api/images/register`, human Admin or Operator session). On object-storage deployments (`R2` / S3), controller local-path registration is hidden and browser uploads stream directly to object storage.

Testlab verifies SHA-256 and never moves, alters, or deletes registered host files.

Once the ISO is ready, [build the base image](/docs/images/catalog/#first-build-windows).
