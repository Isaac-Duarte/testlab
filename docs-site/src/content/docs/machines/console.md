---
title: Console
description: A machine's screen in the browser, its sign-in details, and keyboard tips.
---

Press **Open desktop** (or **Open terminal**) on a running machine. Its screen opens in the browser tab; nothing to install. You can open an interactive console on your own machines, machines shared with **Control** access (including **Group** and **Everyone** for Members/Operators), and (Admins) any machine. **Viewer** accounts and **View**-only direct shares open in **View-only** mode with keyboard, mouse, and clipboard frames dropped server-side.

Closing the tab or pressing **Back to machine** leaves the machine running. While a console is open, the machine page and machine card show an active viewer count badge. Use **Watch (read-only)** to follow along without taking control.

## How it connects

The connection is chosen automatically:

- **Windows** uses Remote Desktop once Windows is up and has a network address, signed in with the machine's Testlab account. Before that (for example during the first boot) it shows the screen directly.
- **Linux** and **macOS** show the screen directly (VNC).

## Toolbar

| Button | What it does |
|---|---|
| **Back to machine** | Returns to the machine page. The machine keeps running. |
| **Send Ctrl+Alt+Del** | Sends the key combination your own computer would otherwise catch. Not shown for terminals. |
| **Sign-in** | The machine's user name and password, with **Type it** buttons that type them at the machine's cursor. Each reveal is in the audit log. |
| **Clipboard** | Paste text into the machine. It's typed as keystrokes, so it works at sign-in screens too. Copying from the machine to your computer isn't supported. |
| **Record** / **Stop recording** | Capture the session's Guacamole display stream as a `.guac` recording on the machine's **Recordings** tab. |
| **Fit to window** / **Actual size** | Scale the screen to the tab, or show it pixel for pixel. |
| **Fullscreen** | Use the whole screen. |
| **Disconnect** / **Reconnect** | Close or reopen the connection. The machine isn't affected. |

On a phone, the less used buttons are under **More**.

The machine page has the same sign-in details under **Sign-in inside the machine → Show login**.

## Keyboard tips

- Click the screen first: keys go to the machine while it has focus.
- Shortcuts your browser or operating system reserves (Ctrl+Alt+Del, some Ctrl+W/Ctrl+T combinations, the Windows key on some systems) may never reach the machine. Use the toolbar for Ctrl+Alt+Del.
- Leave fullscreen with the toolbar button or your browser's usual key (Esc).
- Long text: use **Clipboard** instead of typing it.

## Starting up and reconnecting

If a machine is still booting or restarting when you open its console (for example, while Windows Remote Desktop or VNC is starting), the console waits and retries automatically for about a minute (up to 12 attempts). During a brief drop or resolution change, it reconnects automatically as well. You can press **Retry now** to try immediately, or **Cancel** to stop.

## Watch (read-only)

Press **Watch (read-only)** on a running machine to observe its screen without sending keyboard, mouse, or clipboard input:

- **Live session join:** if someone already has an interactive console open on the machine, Watch joins that active session read-only so the operator is not disconnected.
- **Watching automation or MCP runs:** if no interactive console is open, Watch opens a fresh read-only VNC connection to the VM's framebuffer so automated sessions (such as an AI agent driving Windows or Linux via MCP) continue uninterrupted.
- **Access rules:** Watch follows the same visibility rules as viewing a machine (owner, Admins, Operators, group members, direct shares, and `Everyone`). For **Viewer** accounts and `View`-only direct shares, the server enforces read-only mode even on raw WebSocket frames. Private machines remain private.

## Session recording

Console sessions can be recorded to `.guac` files stored under `<data_dir>/recordings/`:

- Start recording before connecting via **More actions → Record session** (or **Watch and record**) on the machine page, or toggle **Record** directly in the console toolbar.
- Open the machine's **Recordings** tab to play recordings in the browser (play/pause, timeline scrubber, `0.5×`–`4×` speed), download the raw `.guac` file, or delete recordings (owner or admin).
- Recordings are capped per session by `max_recording_mib` (default `256` MiB in `labd.toml`) so a long session cannot fill host storage. When a machine is deleted, its recording files are removed automatically.
- From the CLI or MCP, `labctl recordings <machine>` and the `list_recordings` tool list recording metadata (`lab:read` scope); playback and live consoles remain restricted to human browser sessions.

## Inactivity timeout

An open console disconnects automatically after 30 minutes with no keyboard, mouse, or clipboard input (admins can adjust `console_idle_timeout_secs` in `labd.toml`, or set `0` to disable it). After an inactivity disconnect, the console does not reconnect on its own so unused machines can be hibernated or stopped automatically. Press **Reconnect** whenever you are ready to continue.

## Troubleshooting messages

| Message | What to do |
|---|---|
| "… isn't running" | Start the machine first. |
| "Testlab's console service (guacd) isn't reachable" | Ask an admin: see [troubleshooting](/docs/admin/troubleshooting/). |
| "Disconnected after … of inactivity" | Press **Reconnect** to resume your session. |
| "Gave up after … reconnect attempts" | Check the machine is running, then press **Reconnect**. |
