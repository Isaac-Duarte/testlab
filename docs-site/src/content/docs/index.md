---
title: Testlab docs
description: Create Windows and Linux test machines, use them in the browser, snapshot and reset them, and install the ControlUp agent.
---

Testlab runs test machines on one shared host. Open it in a browser through Cloudflare Access, create a machine from a base image, use its screen in the browser, and reset it when a test is done. Everyone sees every machine; you use your own and shared ones.

New here? Start with the [quick start](/docs/quick-start/): five steps, one screen.

## Using Testlab

- [Create a machine](/docs/machines/create/): systems, sizes and quotas.
- [Console](/docs/machines/console/): the machine's screen in the browser, sign-in, keyboard.
- [Snapshots and Reset to clean](/docs/machines/snapshots/).
- [Sharing](/docs/machines/sharing/): what others can do with your machine.
- [Deletes itself and idle hibernation](/docs/machines/lifecycle/): what Testlab does on its own.
- [Network conditions](/docs/machines/network/): offline, isolated, or slow links, and creating several machines at once.
- [Archive and restore](/docs/machines/archive/): keep a machine without using the host's disk.
- [Base image from a machine](/docs/images/from-machine/): turn a configured Windows machine into a reusable base image.
- [ControlUp agent on a machine](/docs/agent/install/): install, check, collect logs, uninstall.

## Running Testlab (admins)

- [Install and upgrade](/docs/admin/install/), [access, tokens and roles](/docs/admin/access/).
- [Base images](/docs/images/catalog/) and [your own ISOs](/docs/images/register-iso/).
- [Agent profiles](/docs/agent/profiles/).
- [Capacity and quotas](/docs/admin/capacity/), [automatic cleanup](/docs/admin/cleanup/), [storage](/docs/admin/storage/).
- [labctl, doctor and MCP](/docs/admin/labctl/), [backups](/docs/admin/backups/), [troubleshooting](/docs/admin/troubleshooting/).
- Reference: [labctl commands](/docs/reference/labctl/), [REST API](/docs/reference/api/).
