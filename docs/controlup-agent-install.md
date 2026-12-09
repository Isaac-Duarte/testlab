# Installing the ControlUp agent

A summary of ControlUp's official agent install instructions, as Testlab uses them. Every value
below is a placeholder: `<tenant>` and `<code>` come from an agent profile (Admin → Agent
profiles). Testlab stores the code encrypted and never logs either value.

- **Tenant**: a host name. Copy it exactly as the ControlUp console shows it.
- **Device registration code** (`<code>`): an opaque token. Copy it exactly as ControlUp shows
  it, and never split it or add spaces. ControlUp's page can render the end of a real code so
  that it looks like a separate argument (`DEVREGCODE={code} -xxxx`). It isn't one: the whole
  thing is the code.
- **Optional, per profile**: the device group, a proxy (`host:port`), and on Linux only, a proxy
  test IP.

The Agent Manager is what you install. Once the device registers with the tenant, it installs
the ControlUp Agent itself, and the device then connects to the DEX environment. Testlab's
"Check status" reports both: the Agent Manager service, and the Agent's service once it exists.

## Windows (automatic in Testlab, WP-11)

| | |
|---|---|
| Supported | Windows 10 1607+ x64, Windows 11 x64, Windows Server 2016+ x64 |
| Installer | `https://downloads.sip.controlup.com/agentmanagersetup.msi` |
| Product | "ControlUp Agent Manager" (MSI), service "ControlUp Agent Manager", `C:\Program Files\ControlUp\AgentManager\AgentManager.exe` |

```
msiexec /i agentmanagersetup.msi /qn DEVREGCODE=<code> TENANT=<tenant> ALLUSERS=1
```

Optional MSI properties:

| Property | Meaning |
|---|---|
| `GROUP=<name>` | Device group to join |
| `PROXY=<host:port>` | Reach ControlUp through a proxy |
| `ONLYSTARTONBOOT=1` | Register on the next boot instead of right away, for a machine that becomes a base image: each clone registers itself the first time it boots. Seen live with Agent Manager 2.18.1.411: the MSI still starts the "ControlUp Agent Manager" service, and the flag goes into the agent's settings (`only_start_on_boot=1`). |

In Testlab:

- **Where the installer comes from.** A profile's Windows installer comes from one of two
  places:
  - **Download latest from ControlUp** (the default). Testlab fetches the official URL above,
    checks that the file really is an MSI, and records its size, SHA-256 and date. It keeps the
    copy for a day, then fetches it again before the next install. "Download now" on the profile
    page fetches it straight away.
  - **An uploaded MSI.** An admin uploads one; it is checked the same way.
- **The install command.** The profile's command is a template. The default is:

  ```
  msiexec /i "{installer}" /qn DEVREGCODE="{code}" TENANT="{tenant}" ALLUSERS=1 /l*v "{log}"
  ```

  The code and the tenant are each passed as one argument. They are checked when the profile is
  saved: no whitespace and no quotes. Testlab appends the profile's group and proxy as `GROUP=`
  and `PROXY=` unless the command already sets them. It appends `ONLYSTARTONBOOT=1` when you tick
  "Start on first boot" (`labctl agent install --start-on-first-boot`). The Agent tab then says
  "Installed. Starts on the next restart" (not a failed service) until the machine restarts
  through Testlab or the agent is seen running. The option is for a machine that becomes a
  base image: make the base image while the machine still runs (Make base image…, WP-21,
  ADR-0004); a running machine never boots for it, so the agent stays unregistered. Each
  machine created from that image starts with the agent marked installed and registers on its
  first boot.
- **What an install does.**
  1. Takes the "before-agent" snapshot. If one already exists, it is kept.
  2. Copies the MSI to `C:\Windows\Temp\testlab-agent\`.
  3. Runs msiexec. The job log shows the command with the tenant and code replaced by
     `<redacted>`.
  4. Turns msiexec's exit code into plain words.
  5. Checks the Uninstall registry for the product and version, and checks the ControlUp
     services.
- msiexec is started from PowerShell with an exact command line (`GROUP="Lab Group"`), because
  msiexec needs `PROP="value with spaces"`. Given `"PROP=value with spaces"` instead, it shows
  its usage dialog and waits forever, even with `/qn`.
- **Uninstall** runs `msiexec /x {product code}`.
- **Collect logs** zips:
  - the msiexec log (`C:\Windows\Temp\testlab-agent\install.log`, which is UTF-16; the
    tenant and code are scrubbed from it);
  - any files under `Program Files\ControlUp`, `Program Files (x86)\ControlUp`,
    `ProgramData\ControlUp` and `Smart-X`;
  - `Event Log\ControlUp events.txt`: Windows Event Log entries from the sources "SIP Agent",
    "ControlUp SIP Agent" and "ControlUp Agent Manager", any log whose name contains
    ControlUp or SIP, and MsiInstaller events that mention ControlUp (exported as text with
    `Get-WinEvent`, so the tenant and code are scrubbed from it like the other files).

  Big files keep only their last 20 MiB.

## Linux (WP-12, not built yet)

```
curl -fsSLO https://downloads.sip.controlup.com/sip-install-v2.sh
chmod +x sip-install-v2.sh
sudo ./sip-install-v2.sh -t <tenant> -d <code> [-p <proxy host:port>] [-x <proxy test IP>] [-g <group>]
```

- `-x` needs `-p`.
- The group can't be changed after the install.
- Agent binary: `https://downloads.sip.controlup.com/avaceesipagent-linux` (the script fetches
  it).
- Agent profiles already store the group, the proxy and the proxy test IP, and a Linux download
  address that defaults to the script above, so WP-12 needs no schema change.

## macOS 13.7.2+ (WP-14, not built yet)

1. Write `/tmp/ControlUpEdgeDX.json`:

   ```json
   {"Tenant": "<tenant>", "Device Registration Code": "<code>", "Device Group": "<group>"}
   ```

   `"Device Group"` is optional.
2. Install the package, then delete it:

   ```
   sudo installer -pkg "ControlUp Agent Manager.pkg" -target /
   ```

The package is at `https://downloads.sip.controlup.com/ControlUp%20Agent%20Manager.pkg` (the
profile's macOS download address defaults to it). The JSON file holds the code: write it with
mode 0600 and delete it after the install.

## ChromeOS

There is no installer. A profile's ChromeOS method is "guided": steps an admin writes, which
users tick off on the machine's Agent tab.
