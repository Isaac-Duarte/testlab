---
title: Runbook scripts
description: Author and run global or shareable user diagnostic, fault-injection, and maintenance scripts on machines without granting arbitrary root exec.
---

**Runbook Scripts** are standalone, reusable scripts not tied to an install/uninstall lifecycle — ideal for network diagnostics, fault injection, service resets, log scraping, or repeatable test setup.

They execute on the exact same ephemeral `GuestScriptRunner` as [Software Packs](/docs/packs/install/), with:

- typed runtime parameters (`string`, `secret`, `bool`, `int`, `enum`, regex validation);
- AEAD-sealed `runbook_secrets` (`SecretBox`, purpose-bound AAD);
- optional automatic safety snapshot (`before-run-<slug>`) before execution;
- optional structured JSON result written to `$LAB_RESULT_FILE`;
- optional diagnostic bundle zip captured from `$LAB_BUNDLE_DIR` and scrubbed in both UTF-8 and UTF-16LE.

## Authoring, scoping & sharing runbooks

Author or import runbooks under **Software → Runbooks** (`/software`), or sync `*.runbook.toml` files into `global` scope via `packs_dir`:

- **Admins & Operators** can create **Global** runbooks (default: visible to **Everyone**, or scoped to **Selected** roles, groups, and/or specific users) as well as personal **User** runbooks.
- **Members** can create **User** runbooks (**Private** by default) and share them with **Selected** roles, groups, and/or colleagues, or **Everyone**.
- **Viewers** and **Bearer API tokens** receive `403` on authoring and secret reveal; non-owners can run shared runbooks while script bodies and sealed secrets stay hidden.

For read-only discovery from scripts or automation tokens (`lab:read` or `lab:packs`):

```sh
labctl runbook list
```

## Running a runbook

- **Web UI:** open a machine's **Software** tab → **Runbooks**, choose a visible runbook, fill any runtime parameters, and press **Run**. If the runbook populates `$LAB_BUNDLE_DIR`, a download button appears for the scrubbed zip bundle.
- **CLI (`labctl`):**
  ```sh
  labctl runbook run win11-test collect-net-trace --param duration_secs=30 -o net-trace.zip
  ```
- **MCP:** invoke `list_runbooks` (`lab:read`) and `run_runbook` (`lab:packs`).

Because runbooks run under `lab:packs` (not `lab:guest`), CI pipelines and AI agents can execute curated operational scripts on prefix-scoped machines without holding unrestricted guest root/SYSTEM execution privileges.
