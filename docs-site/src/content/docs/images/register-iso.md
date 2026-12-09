---
title: Add your own ISO
description: Register an installer ISO or driver disc that's already on the Testlab host.
---

Windows ISOs can't be downloaded automatically (Microsoft's links expire), so an admin downloads the ISO and adds it. The same works for any catalog file you already have, like a copy of virtio-win.

1. Download the ISO (64-bit, English):
   - Windows 11: [microsoft.com/software-download/windows11](https://www.microsoft.com/software-download/windows11)
   - Windows 10: [microsoft.com/software-download/windows10ISO](https://www.microsoft.com/software-download/windows10ISO)
   - Windows Server 2025 and 2022: the **evaluation** ISO from the Microsoft Evaluation Center ([2025](https://www.microsoft.com/evalcenter/download-windows-server-2025), [2022](https://www.microsoft.com/evalcenter/download-windows-server-2022)). Other Server ISOs (volume licence, MSDN) need a product key during setup and aren't supported.
2. Copy it to the **Testlab host** (not your own computer), for example to `/srv/iso/Win11_x64.iso`. The `labd` user must be able to read it.
3. On **Images**, press **Add the file…** next to the installer (or **Use a file on the host…**), enter the full path and press **Add and check it**.

Or on the host:

```sh
labctl image add win11-24h2 /srv/iso/Win11_x64.iso --wait
```

Testlab checks the file's SHA-256 (against the catalog's, when the catalog has one) and reads it where it is: it's never moved, changed or deleted, also not when you delete the image in Testlab.

Then [build the base image](/docs/images/catalog/#first-build-windows).

## If it's refused

| Message | Fix |
|---|---|
| "… isn't an absolute path" | Use the full path, starting with `/`. |
| "… can't be opened on the host" | The path is wrong, or the file isn't on the Testlab host, or the `labd` user can't read it. |
| "… must be downloaded by Testlab" | Cloud images (Ubuntu Server) only come from **Download**. |
| Already in the library | Delete the old image first. |
| "is damaged or isn't the file Testlab expects" | The checksum doesn't match: download it again. |
