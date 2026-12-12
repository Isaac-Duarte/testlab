# Apple Silicon macOS Node Setup (`lab-node` + Tart)

> **Canonical operator guide:** [`docs-site/src/content/docs/admin/mac-nodes.md`](../docs-site/src/content/docs/admin/mac-nodes.md) (served at `/docs/admin/mac-nodes/`).

![Zero-Restart Node Onboarding, Protocol v2 & SSRF-Safe Console Relay](diagrams/node-onboarding-and-console.svg)

## Developer quick summary

Apple Silicon Macs (`darwin-arm64`) run the same `lab-node` worker binary (`crates/lab-node-bin` + `crates/lab-tart`), connecting outbound over `wss://` to `/api/node/ws`:

- **Runtime:** [Tart](https://tart.run/) over Apple’s `Virtualization.framework`, installed as a non-root user LaunchAgent (`~/Library/LaunchAgents/io.testlab.node.plist`) so `lab-node` accesses `~/.tart` and GUI entitlements.
- **Limits & defaults:** Apple enforces at most 2 concurrent macOS VMs per host (`max_vms` defaults to `1`, clamped `1..=2`); snapshots are offline APFS clones (`<vm>--snap--<name>`); hibernation uses `tart suspend` (`state.vzvmsave`, `suspendable = true`); console uses `vnc_mode = "experimental"`.
- **Guest automation & packs:** `ghcr.io/cirruslabs/macos-tahoe-base:latest` ships `tart-guest-agent` for `labctl exec`, file transfers, screenshots, and `.pkg` Software Packs (`log show` + BSD `stat`).

For prerequisites, `lab-node join`, LaunchAgent management, the full `~/.config/lab-node/config.toml` reference, and troubleshooting, see [`docs-site/src/content/docs/admin/mac-nodes.md`](../docs-site/src/content/docs/admin/mac-nodes.md).
