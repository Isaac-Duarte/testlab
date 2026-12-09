---
title: Console
description: A machine's screen in the browser, its sign-in details, and keyboard tips.
---

Press **Open desktop** (or **Open terminal**) on a running machine. Its screen opens in the browser tab; nothing to install. You can open the console of your own machines, shared machines, and (admins) any machine.

Closing the tab or pressing **Back to machine** leaves the machine running. Only one person can have a machine's console open: if someone else opens it, yours closes with "Closed because someone else opened this console."

## How it connects

The connection is chosen automatically:

- **Windows** uses Remote Desktop once Windows is up and has a network address, signed in with the machine's Testlab account. Before that (for example during the first boot) it shows the screen directly.
- **Linux** shows the screen directly.

## Toolbar

| Button | What it does |
|---|---|
| **Back to machine** | Returns to the machine page. The machine keeps running. |
| **Send Ctrl+Alt+Del** | Sends the key combination your own computer would otherwise catch. Not shown for terminals. |
| **Sign-in** | The machine's user name and password, with **Type it** buttons that type them at the machine's cursor. Each reveal is in the audit log. |
| **Clipboard** | Paste text into the machine. It's typed as keystrokes, so it works at sign-in screens too. Copying from the machine to your computer isn't supported. |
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

## Inactivity timeout

An open console disconnects automatically after 30 minutes with no keyboard, mouse, or clipboard input (admins can adjust `console_idle_timeout_secs` in `labd.toml`, or set `0` to disable it). After an inactivity disconnect, the console does not reconnect on its own so unused machines can be stopped by idle auto-stop. Press **Reconnect** whenever you are ready to continue.

## Troubleshooting messages

| Message | What to do |
|---|---|
| "… isn't running" | Start the machine first. |
| "Testlab's console service (guacd) isn't reachable" | Ask an admin: see [troubleshooting](/docs/admin/troubleshooting/). |
| "Disconnected after … of inactivity" | Press **Reconnect** to resume your session. |
| "Gave up after … reconnect attempts" | Check the machine is running, then press **Reconnect**. |
