---
title: Access and roles
description: How people sign in through Tailscale, and what admins can do.
---

## Signing in

There are no accounts or passwords. People open the portal from a device on the tailnet, and labd asks the host's Tailscale who owns the connecting address. Their Tailscale login is their Testlab identity; they're added on their first visit.

`deploy/install.sh` publishes labd with `tailscale serve` (HTTPS with the tailnet's certificate). Share that address, for example `https://testlab.example.ts.net:7610`. Whoever can reach it on the tailnet can use Testlab; limit that with Tailscale ACLs if needed.

Who can't sign in, and sees "Couldn't identify you":

- devices that aren't on the tailnet;
- **tagged** devices (no person owns them);
- anyone opening `http://127.0.0.1:7610` on the host itself: loopback has no tailnet identity. Use the tailnet address.

Behind your own reverse proxy instead of `tailscale serve`, the proxy must pass the caller's tailnet IP in `X-Forwarded-For` from an address in `trusted_proxies` (loopback by default). `deploy/labd.Caddyfile` is an example; install with `--expose caddy`.

## Roles

| | Member | Admin |
|---|---|---|
| Create machines, use own and shared ones | yes | yes |
| Use and change **any** machine | no | yes |
| Quota | yes | none (the RAM reserve still applies) |
| Images: download, add, build, delete | no | yes |
| Agent profiles, registration codes | no | yes |
| Team and capacity: roles, quotas, team defaults, RAM reserve, automatic cleanup, audit log | no | yes |
| Edit the Help page's team contact | no | yes |

**The first person to sign in becomes the admin.** Admins make others admin on **Team and capacity → People and quotas → Edit → Role**. Testlab always keeps at least one admin, and you can't change your own role.

If the wrong person became admin (say, a test login on the same data folder), see [troubleshooting](/docs/admin/troubleshooting/).

## Audit log

Everything that changes something (machines, snapshots, settings, roles, code reveals, automatic deletions and stops) is in the audit log on **Team and capacity**, with who and when.

It's kept for a year by default. Change that on **Team and capacity → Team defaults → Change** (30 to 3650 days, or `PATCH /api/team/settings`); labd deletes older entries in its background pass, once a minute.
