---
title: Testlab docs
description: Create Windows, Linux, and macOS test machines, use them in the browser, snapshot and fork them, and manage Software Packs across a multi-node fleet.
---

Testlab runs Windows, Linux, and macOS test machines across one or more compute nodes controlled by a single pure-controller server (`labd`). Sign in with an invited account (or OIDC / Cloudflare Access), create a machine from a base image, use its screen in the browser, install portable Software Packs, and reset or fork it when a test finishes. Everyone sees every machine; people use their own and shared ones.

![Testlab Distributed Topology](/docs/images/distributed-topology.svg)

New here? Start with the [quick start](/docs/quick-start/): five steps, one screen.

## Using Testlab

- [Create a machine](/docs/machines/create/): operating systems, sizes, node placement, and quotas.
- [Console](/docs/machines/console/): browser desktop/terminal, read-only Watch, session recording, and keyboard tips.
- [Snapshots and Reset to clean](/docs/machines/snapshots/): internal snapshots, clean resets, and independent CoW forks.
- [Sharing](/docs/machines/sharing/): who can see, use, and change a machine.
- [Deletes itself and idle hibernation](/docs/machines/lifecycle/): automatic cleanup and opt-outs.
- [Network conditions](/docs/machines/network/): offline, isolated groups, slow links, and batch creation.
- [Archive and restore](/docs/machines/archive/): move machines off compute nodes and restore them onto any compatible node.
- [Base image from a machine](/docs/images/from-machine/): generalize a configured Windows or Linux machine into a reusable base image.
- [Software packs on a machine](/docs/packs/install/) and [Runbook scripts](/docs/packs/runbooks/): install software, check health, collect scrubbed diagnostic zips, and run curated scripts.

## Operating Testlab (admins)

- [Install and upgrade](/docs/admin/install/): Docker Compose (PostgreSQL 17, `guacd`, bundled Caddy auto-TLS) and bare-metal `labd init`.
- [Multi-node fleet](/docs/admin/nodes/) and [Apple Silicon macOS nodes](/docs/admin/mac-nodes/): zero-restart `lab-node join`, draining, and signed upgrades.
- [Auth, tokens, and roles](/docs/admin/access/): invite-only local auth, TOTP 2FA, OIDC, optional Cloudflare Access, and scoped Bearer tokens.
- [Storage and Cloudflare R2](/docs/admin/storage/): R2 presigned artifacts, `LocalFS` fallback, node caches, and `migrate-storage`.
- [Base images](/docs/images/catalog/), [uploading ISOs](/docs/images/register-iso/), and [Software packs & profiles](/docs/packs/profiles/).
- [Capacity and quotas](/docs/admin/capacity/), [automatic cleanup](/docs/admin/cleanup/), [backups](/docs/admin/backups/), and [troubleshooting](/docs/admin/troubleshooting/).
- [MCP & CLI (`labctl`)](/docs/admin/labctl/) and reference docs: [labctl commands](/docs/reference/labctl/), [REST API](/docs/reference/api/).
