# guacd

Browser consoles go browser → labd (WebSocket, `/api/console/ws`) → **guacd** → the machine
(VNC/RDP/SSH). guacd is the official `guacamole/guacd` image; there's no Java webapp.

```sh
docker compose -f deploy/guacd/compose.yaml up -d
docker logs -f testlab-guacd          # "Listening on host 127.0.0.1, port 4822"
ss -ltn | grep 4822                   # must show 127.0.0.1:4822, never 0.0.0.0 or *
```

labd finds it via `guacd_addr` in `labd.toml` (default `127.0.0.1:4822`), or `LABD_GUACD_ADDR`.

## Why it's set up this way

- **Host networking.** VNC/SPICE displays listen on the host's `127.0.0.1`, and RDP/SSH are
  guest IPs on `virbr0`. A container on a Docker bridge can reach neither.
- **Loopback only.** guacd has no authentication: anyone who can reach port 4822 can make it
  connect anywhere. The image has no bind-address env var (its entrypoint hardcodes
  `-b 0.0.0.0`), so `command: ["-b", "127.0.0.1", ...]` overrides it; the last `-b` wins.
- **Pinned to 1.6.0.** Bump deliberately and re-run
  `cargo test -p labd --test console_live -- --ignored --nocapture`.

## What it can show

| Protocol | guacd 1.6.0 | Notes |
|---|---|---|
| VNC | yes | Every libvirt VM Testlab creates has a VNC display on 127.0.0.1. |
| RDP | yes | Windows, once the guest has an IP and RDP credentials. |
| SSH | yes | Linux, when asked for. |
| SPICE | **no** | The image has no SPICE plugin. guacd logs `Support for protocol "spice" is not installed`. labd answers 422 with "This machine's display uses SPICE; switch it to VNC." |

## Troubleshooting

- *"The console service (guacd) isn't reachable"* in the browser: guacd isn't running, or
  `guacd_addr` is wrong.
- *"User is not responding"* in guacd's log: a client sent nothing for 15 s.
  guacamole-common-js sends a keep-alive every 5 s, so this means the browser tab stalled.
- *"Error handling message from VNC server"* right after connecting: seen while a VM is
  still booting and its display changes mode. Open the console again once it has booted.
