# guacd

Browser consoles flow: browser -> `labd` (WebSocket, `/api/console/ws`) -> **guacd** -> `labd` lazy `TcpBridge` -> outbound `lab-node` WebSocket -> VM (VNC/RDP/SSH). `guacd` is the official `guacamole/guacd` image; there is no Java webapp.

> **Primary deployment:** If you use [`deploy/compose.yaml`](../compose.yaml), `guacd` is already bundled and shares `labd`'s container loopback via `network_mode: service:labd` (zero host ports, zero host networking). Use this standalone file only for bare-metal `labd` installations.

```sh
docker compose -f deploy/guacd/compose.yaml up -d
docker logs -f testlab-guacd          # "Listening on host 0.0.0.0, port 4822"
ss -ltn | grep 4822                   # must show 127.0.0.1:4822, never 0.0.0.0 or *
```

`labd` finds it via `guacd_addr` in `labd.toml` (default `127.0.0.1:4822`), or `LABD_GUACD_ADDR`.

## Why it's set up this way

- **Zero host networking.** Because `labd` is a pure controller and all VM consoles are relayed over outbound `lab-node` WebSocket tunnels through `labd`'s lazy `TcpBridge`, `guacd` never needs direct access to host `libvirt` sockets or `virbr0` bridges.
- **Loopback-only publish.** `guacd` has no authentication of its own. This standalone compose file binds port `4822` strictly to `127.0.0.1:4822` on the host so it is never reachable on the LAN. In the main `deploy/compose.yaml` stack, `guacd` uses `network_mode: service:labd` and publishes zero host ports.
- **Pinned to 1.6.0.** Matches `guacamole-common-js` 1.6.0 in `web/package.json`. Bump deliberately and re-run `cargo test -p labd --test console_live -- --ignored --nocapture`.

## Supported protocols

| Protocol | guacd 1.6.0 | Notes |
|---|---|---|
| VNC | yes | Every Linux KVM and macOS Tart VM exposes VNC via `lab-node`. |
| RDP | yes | Windows VMs, once the guest has an IP and RDP credentials. |
| SSH | yes | Linux VMs, when enabled. |
| SPICE | **no** | The image has no SPICE plugin. Switch the machine display to VNC. |

## Troubleshooting

- *"The console service (guacd) isn't reachable"* in the browser: `guacd` isn't running, or `guacd_addr` is wrong.
- *"User is not responding"* in `guacd`'s log: a client sent nothing for 15 s (`guacamole-common-js` sends keep-alives every 5 s, so the browser tab stalled).
- *"Error handling message from VNC server"* right after connecting: normal while a VM is still booting and changing display modes; re-open once booted.
