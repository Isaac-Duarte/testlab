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

## Windows (automatic in Testlab)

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
  base image: make the base image while the machine still runs (Make base image…,
  [ADR-0004](adr/0004-base-images-from-machines.md)); a running machine never boots for it, so the agent stays unregistered. Each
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
- **A command msiexec can't read.** A custom command that runs msiexec is checked when
  it's saved, and again before each install (for profiles saved earlier): one `/i <installer>`,
  a quiet switch (`/qn`, `/quiet`, `/passive`), a file after `/l*v` or `/log`, `NAME=value`
  properties, and no switch msiexec doesn't know or that shows a dialog (`/qb`, `/qn+`). If the
  command has no log, Testlab adds `/l*v C:\Windows\Temp\testlab-agent\install.log`. If msiexec
  still hasn't written its log 90 seconds after it started, it is showing its usage dialog:
  Testlab stops it and the install fails with exit code 1639 ("msiexec couldn't read the
  command line") instead of waiting for the 20-minute timeout.
- **Uninstall** removes every ControlUp product the machine has (from the Uninstall registry),
  **Agent Manager first**: while it runs, it reinstalls the agent it manages. Each one is
  `msiexec /x {product code} /qn /norestart /l*v+ C:\Windows\Temp\testlab-agent\uninstall.log`
  (one log for all of them). Exit code 1605 (not installed any more, e.g. removed with the
  Manager) is fine. Afterwards it checks that nothing is left.
- **Collect logs** zips the newest 200 files (300 MiB at most in all) with the extensions
  `.log`, `.txt`, `.json`, `.xml` or `.config` (and rotated `*.log.*`) from:
  - `C:\Windows\Temp\testlab-agent\` (Testlab's own folder: `install.log` and
    `uninstall.log` from msiexec, UTF-16);
  - `Program Files\ControlUp`, `Program Files (x86)\ControlUp` and `ProgramData\ControlUp`;
  - `Program Files\Smart-X` and `ProgramData\Smart-X`.
  - `Event Log\ControlUp events.txt`: Windows Event Log entries from the sources "SIP Agent",
    "ControlUp SIP Agent" and "ControlUp Agent Manager", any log whose name contains
    ControlUp or SIP, and MsiInstaller events that mention ControlUp (exported as text with
    `Get-WinEvent`, so the tenant and code are scrubbed from it like the other files).

  The tenant and code are scrubbed from every file. Big files keep only their last 20 MiB.

## Linux (automatic in Testlab)

ControlUp's instructions:

```
curl -fsSLO https://downloads.sip.controlup.com/sip-install-v2.sh
chmod +x sip-install-v2.sh
sudo ./sip-install-v2.sh -t <tenant> -d <code> [-p <proxy host:port>] [-x <proxy test IP>] [-g <group>]
```

- `-x` needs `-p`. The group can't be changed after the install.
- What the script does (read from `sip-install-v2.sh`, December 2026; it is a plain
  `/bin/sh` script): checks its options (`-t` and `-d` required), downloads
  `https://downloads.sip.controlup.com/avaceesipagent-linux.tar` with wget or curl,
  unpacks it into `/usr/local/avacee/` (`sipagent` and helpers; `libedgesdk.so` is
  symlinked into `/usr/lib` and `/lib`), stores the tenant and code with
  `sipagent ... store_settings_only=1`, writes `/etc/systemd/system/avaceesip.service`
  ("ControlUp Edge DX Service"), enables and starts it, and checks `pidof sipagent`. The
  agent logs to `/var/log/avacee/`. Exit codes: 2 = wget failed, 3 = curl failed, 1 =
  anything else. There is no package, no Agent Manager and no uninstaller on Linux.
- `-t` is "the first part of the domain" in the script's help (`acme` for
  `acme.sip.controlup.com`). Testlab passes the profile's tenant as it is, so enter it the
  way ControlUp shows it for Linux.

**How Testlab runs it** (the profile's Linux method set to Automatic; everything goes through
the QEMU guest agent as root, nothing over SSH):

1. A `before-agent` snapshot, as on Windows.
2. The installer (uploaded to the profile, or downloaded on the host from the profile's
   address, default the script above) is copied to `/var/tmp/testlab-agent/` in the guest.
3. The profile's command is run there, default
   `/bin/sh "{installer}" -t "{tenant}" -d "{code}"`. Testlab adds `-g`, `-p` and `-x` from the
   profile unless the command has them. Each part is one argument (no shell in between), so
   spaces and quotes in the values are safe. The script's output, colours removed and the
   tenant and code replaced with `<redacted>`, ends up in the job log (last 2,000
   characters) and in `/var/tmp/testlab-agent/install-output.log` in the guest.
4. A status check (below). The job fails with the script's own reason (exit 2/3: "couldn't
   download the agent from ControlUp", with a hint about the machine's internet access).

Commands are checked when the profile is saved and again before an install: no shell
operators (`|`, `&&`, `;`, `>`, `$(`, backticks), and for `sip-install-v2.sh` only its options,
each with a value, `-t` and `-d` present, `-x` only with `-p`. Other commands work too (for
example `dpkg -i "{installer}"` for a `.deb`), as long as they use `{installer}`.

**Check status** reads, without changing anything:

- packages whose name contains `controlup` or `avacee` (dpkg, or rpm), with their version;
- systemd units whose name or description matches (`systemctl list-units` /
  `list-unit-files`), with their state (`systemctl show`);
- whether the script's agent (`/usr/local/avacee/sipagent`) is there.

Installed and running: "ControlUp Edge DX agent is installed and its service is running."
The version is shown only for a package (Testlab doesn't run the agent binary to ask it).

**Collect logs** zips, with the tenant and code scrubbed from every file (big files keep their
last 20 MiB): the install and uninstall logs in `/var/tmp/testlab-agent/`, files under
`/var/log/avacee/`, `*.log`/`*.txt`/`*.json`/`*.xml`/`*.config` files whose path contains
`controlup` or `avacee` under `/var/log`, `/usr/local` and `/opt`, and `journalctl -u` of each
matching unit.

**Uninstall** removes a package with the package manager (`apt-get purge`, `dnf`, `zypper` or
`rpm`), and the script's install the way the script made it: `systemctl disable --now
avaceesip`, stop `sipagent`, delete the unit file, the `libedgesdk.so` links that point into
`/usr/local/avacee`, `/usr/local/avacee` and `/var/log/avacee`, then `daemon-reload`. A status
check afterwards must find nothing. Reverting to `before-agent` also works.

**Assumptions** (tested with a stand-in script that copies the real one's options and layout,
not with ControlUp's installer, which needs a real tenant):

- The script's options and layout stay as above. If ControlUp renames the unit or the folder,
  status still finds anything named `controlup`/`avacee`, but uninstall only knows
  `avaceesip.service` and `/usr/local/avacee`.
- The agent stores the tenant and code in its settings in a form Testlab doesn't read; if a
  log the agent writes contains the code encoded (not as typed), scrubbing can't catch it.
- Start on first boot (an agent baked into a base image) is Windows-only for now.

## macOS (automatic in Testlab)

| | |
|---|---|
| Supported | macOS 13.7.2+ (Apple Silicon via remote Tart node, e.g. macOS 26 Tahoe) |
| Installer | `https://downloads.sip.controlup.com/ControlUp%20Agent%20Manager.pkg` |

ControlUp's instructions:

1. Write `/tmp/ControlUpEdgeDX.json` (mode `0600`):

   ```json
   {"Tenant": "<tenant>", "Device Registration Code": "<code>", "Device Group": "<group>"}
   ```

   `"Device Group"` is optional.
2. Install the package, then delete both the JSON file and the `.pkg`:

   ```
   sudo installer -pkg "ControlUp Agent Manager.pkg" -target /
   ```

**How Testlab runs it** (the profile's macOS method set to Automatic; everything runs through
the Tart guest agent via `/bin/sh -c` and passwordless `sudo`):

1. Attempts the `before-agent` snapshot. When the provider doesn't support live snapshots of a
   running macOS VM, Testlab logs that the snapshot was skipped and continues cleanly.
2. The `.pkg` installer (uploaded to the profile, or downloaded on `labd` from the profile's
   address, default the official URL above, verified against the `xar!` magic bytes) is copied
   to `/var/tmp/testlab-agent/` (`0700`) in the guest.
3. Testlab writes the registration JSON (`Tenant`, `Device Registration Code`, and optional
   `Device Group`) to a `0600` temporary file on `labd`, transfers it via file push to
   `/tmp/ControlUpEdgeDX.json`, and locks its permissions with `chmod 0600`. The tenant and
   registration code never appear in guest process arguments (`ps`).
4. The profile's install command runs (default `sudo installer -pkg "{installer}" -target /`),
   wrapped with `trap ... EXIT` so both `/tmp/ControlUpEdgeDX.json` and the `.pkg` are always
   deleted when the installer exits (even on failure). Output is saved to
   `/var/tmp/testlab-agent/install-output.log` and scrubbed of secrets before being logged.
5. A status check confirms the ControlUp package receipt and running daemon.

Commands are checked when the profile is saved and again before an install: no shell operators
(`|`, `&&`, `;`, `>`, `$(`, backticks), and when running `installer`, both `-pkg` and `-target`
must be present with values.

**Check status** reads, without changing anything:

- package receipts matching `controlup`, `avacee` or `sip` (`pkgutil --pkgs` and
  `pkgutil --pkg-info`, excluding `com.apple.*`), with their version;
- launch daemons from `/Library/LaunchDaemons/*.plist` and `sudo launchctl list` (excluding
  `com.apple.*`), reporting `Running` when a PID is present and `Stopped` otherwise;
- known install folders (`/Library/Application Support/ControlUp`, `/usr/local/avacee`,
  `/Applications/ControlUp*.app`).

**Collect logs** stages files using BSD-safe `stat -f '%m\t%z\t%N'` into `/var/tmp/testlab-logs`
(newest 200 files, last 20 MiB per large file, 300 MiB total, scrubbed of tenant, registration
code and guest password) from `/var/tmp/testlab-agent/`, `/Library/Logs/ControlUp*`,
`/Library/Application Support/ControlUp*`, and matching files under `/Library/Logs` and
`/var/log`.

**Uninstall** unloads matching `/Library/LaunchDaemons/*.plist` daemons (`launchctl bootout`),
removes the plists and ControlUp/Avacee directories (`/Library/Application Support/ControlUp`,
`/Library/Logs/ControlUp`, `/usr/local/avacee`, `/Applications/ControlUp*.app`), and forgets
every matching package receipt with `sudo pkgutil --forget` (Agent Manager first), then checks
status to confirm nothing remains. Start on first boot remains Windows-only.
