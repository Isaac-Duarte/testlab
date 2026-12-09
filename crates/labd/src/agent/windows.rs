//! Windows specifics: where things go in the guest, the PowerShell that reads the agent's
//! state, and what msiexec's exit codes mean.
//!
//! The ControlUp agent installs as the MSI product "ControlUp Agent Manager" (product code
//! and version from the Uninstall registry key) with a Windows service of the same name.
//! Once the device registers with the tenant, the Agent Manager installs the ControlUp Agent
//! itself, which brings its own service(s). Status reports both: every service matching
//! `*ControlUp*` on name or display name, the Agent Manager told apart by "Manager".

use serde::Deserialize;

/// Folder in the guest for the installer and the installer's logs.
pub const GUEST_DIR: &str = r"C:\Windows\Temp\testlab-agent";
pub const INSTALL_LOG: &str = r"C:\Windows\Temp\testlab-agent\install.log";
pub const UNINSTALL_LOG: &str = r"C:\Windows\Temp\testlab-agent\uninstall.log";
/// Where "Collect logs" stages copies before pulling them.
pub const STAGE_DIR: &str = r"C:\Windows\Temp\testlab-logs";
/// Collect logs writes the agent's Windows Event Log entries here (inside [`GUEST_DIR`], so
/// they are staged like the other logs), then removes it.
pub const EVENTS_DIR: &str = r"C:\Windows\Temp\testlab-agent\Event Log";
/// Event Log sources of the ControlUp agent (Agent Manager + "ControlUp Edge DX - SIP Agent").
pub const EVENT_SOURCES: &str = "'SIP Agent', 'ControlUp SIP Agent', 'ControlUp Agent Manager'";
pub const MSIEXEC: &str = r"C:\Windows\System32\msiexec.exe";
/// Registry `DisplayName` pattern of the agent's MSI product.
pub const PRODUCT_PATTERN: &str = "ControlUp*";

/// MSI properties from the profile and install options, added to the command unless it
/// already sets them: GROUP=, PROXY= and ONLYSTARTONBOOT=1. Each is one argument (a group
/// name may have spaces: guest-exec quotes the whole argument, which msiexec accepts).
pub fn msi_extras(
    args: &[String],
    group: Option<&str>,
    proxy: Option<&str>,
    start_on_first_boot: bool,
) -> Vec<String> {
    let has = |prop: &str| {
        let want = format!("{prop}=");
        args.iter()
            .any(|a| a.to_ascii_uppercase().starts_with(&want))
    };
    let mut out = Vec::new();
    if let Some(g) = group.filter(|_| !has("GROUP")) {
        out.push(format!("GROUP={g}"));
    }
    if let Some(p) = proxy.filter(|_| !has("PROXY")) {
        out.push(format!("PROXY={p}"));
    }
    if start_on_first_boot && !has("ONLYSTARTONBOOT") {
        out.push("ONLYSTARTONBOOT=1".to_owned());
    }
    out
}

/// One argument in the form msiexec's own parser wants: a property whose value has spaces is
/// `NAME="value"` (msiexec does NOT accept the usual `"NAME=value"`: it shows its usage
/// dialog and waits forever, even with /qn); any other word with spaces is `"word"`.
pub fn msi_arg(a: &str) -> String {
    if !a.chars().any(char::is_whitespace) {
        return a.to_owned();
    }
    if let Some((name, value)) = a.split_once('=')
        && !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
    {
        return format!("{name}=\"{value}\"");
    }
    format!("\"{a}\"")
}

pub fn msi_command_line(args: &[String]) -> String {
    args.iter()
        .map(|a| msi_arg(a))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Marks the PowerShell that runs a program with a hand-built command line.
pub const RUN_MARKER: &str = "# testlab: run with a raw command line";

/// How long msiexec gets to start writing its log. A command line msiexec can't read makes
/// it show its help (usage) dialog and wait for a click that never comes (even with /qn);
/// it then never writes the log, so the run is stopped after this and fails as 1639.
pub const USAGE_DIALOG_WAIT_SECS: u32 = 90;

/// PowerShell that starts `program` with exactly `command_line` (guest-exec would quote each
/// argument its own way) and exits with its exit code. Holds secrets: never log it.
///
/// `log`: the log file the command line makes msiexec write. If it hasn't been written
/// [`USAGE_DIALOG_WAIT_SECS`] after the start, msiexec is stuck on its help dialog: the
/// script stops it and exits with 1639 (`ERROR_INVALID_COMMAND_LINE`) instead of waiting for
/// the job's timeout.
pub fn run_script(program: &str, command_line: &str, log: Option<&str>) -> String {
    let q = |s: &str| s.replace('\'', "''");
    let wait = match log {
        None => "$p.WaitForExit()\n".to_owned(),
        Some(log) => format!(
            "$log = '{}'\n\
             $deadline = $started.AddSeconds({USAGE_DIALOG_WAIT_SECS})\n\
             while (-not $p.WaitForExit(2000)) {{\n\
             \x20 if ($deadline -and (Get-Date) -gt $deadline) {{\n\
             \x20   $written = (Test-Path -LiteralPath $log) -and ((Get-Item -LiteralPath $log).LastWriteTime -ge $started)\n\
             \x20   if (-not $written) {{ $p.Kill(); [Console]::Error.WriteLine('msiexec wrote no log in {USAGE_DIALOG_WAIT_SECS} s: it is showing its help dialog'); exit 1639 }}\n\
             \x20   $deadline = $null\n\
             \x20 }}\n\
             }}\n",
            q(log)
        ),
    };
    format!(
        "{RUN_MARKER}\n\
         $ErrorActionPreference = 'Stop'\n\
         $ProgressPreference = 'SilentlyContinue'\n\
         $psi = New-Object System.Diagnostics.ProcessStartInfo\n\
         $psi.FileName = '{}'\n\
         $psi.Arguments = '{}'\n\
         $psi.UseShellExecute = $false\n\
         $started = (Get-Date).AddSeconds(-2)\n\
         $p = [System.Diagnostics.Process]::Start($psi)\n\
         {wait}\
         exit $p.ExitCode\n",
        q(program),
        q(command_line)
    )
}

/// msiexec switches that show a dialog and wait for a click (so a silent install hangs).
const MSI_MODAL: &[&str] = &[
    "/qb",
    "/qr",
    "/qf",
    "/qb+",
    "/qn+",
    "/qb!+",
    "/qb+!",
    "/promptrestart",
];
/// msiexec UI switches that never wait for anyone.
const MSI_QUIET: &[&str] = &["/q", "/qn", "/quiet", "/passive", "/qb-", "/qb-!", "/qb!-"];

/// Check an msiexec install command line (its words after `msiexec`, placeholders or values
/// in place) is one msiexec reads without showing its help dialog, which waits for a click
/// and so hangs a silent install until the job times out. Returns what's wrong, in words.
///
/// Accepted: one `/i <package>` (or `/package`), a quiet UI switch (`/qn`, `/quiet`,
/// `/passive`, ...), `/norestart`, logging (`/l*v <file>`, `/log <file>`) and properties
/// `NAME=value`. Switches may start with `-` as well as `/`.
pub fn check_msiexec_args(args: &[String]) -> Result<(), String> {
    let mut package = 0;
    let mut quiet = false;
    let mut i = 0;
    let needs_value = |i: usize, what: &str| -> Result<(), String> {
        match args.get(i + 1) {
            Some(v) if !v.starts_with('/') && !v.starts_with('-') && !v.is_empty() => Ok(()),
            _ => Err(format!("{what} needs a file after it")),
        }
    };
    while i < args.len() {
        let word = &args[i];
        let lower = word.to_ascii_lowercase();
        let switch = lower
            .strip_prefix('-')
            .map(|s| format!("/{s}"))
            .unwrap_or(lower.clone());
        if switch.starts_with('/') {
            match switch.as_str() {
                "/i" | "/package" => {
                    needs_value(i, word)?;
                    package += 1;
                    i += 2;
                    continue;
                }
                "/log" => {
                    needs_value(i, word)?;
                    i += 2;
                    continue;
                }
                "/norestart" => {}
                s if MSI_QUIET.contains(&s) => quiet = true,
                s if MSI_MODAL.contains(&s) => {
                    return Err(format!(
                        "{word} shows a dialog that waits for a click; use /qn"
                    ));
                }
                "/forcerestart" => {
                    return Err(format!(
                        "{word} restarts the machine in the middle of the install; use /norestart"
                    ));
                }
                "/x" | "/uninstall" | "/a" | "/j" | "/jm" | "/ju" | "/p" | "/update" | "/f" => {
                    return Err(format!(
                        "{word} isn't an install; the command installs with /i \"{{installer}}\""
                    ));
                }
                // /l, /l*v, /L*V+ ...: log modes, then the file.
                s if s.starts_with("/l")
                    && s[2..].chars().all(|c| "iwearucmopvx+!*".contains(c)) =>
                {
                    needs_value(i, word)?;
                    i += 2;
                    continue;
                }
                _ => return Err(format!("msiexec has no {word} option")),
            }
            i += 1;
            continue;
        }
        if let Some((name, _)) = word.split_once('=')
            && !name.is_empty()
            && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
        {
            i += 1;
            continue;
        }
        return Err(format!(
            "\"{word}\" is neither an option nor a NAME=value property"
        ));
    }
    match (package, quiet) {
        (0, _) => Err("it has no /i \"{installer}\"".to_owned()),
        (1, false) => {
            Err("it has no quiet switch (/qn), so the installer would wait for a click".to_owned())
        }
        (1, true) => Ok(()),
        _ => Err("it installs more than one package (/i appears twice)".to_owned()),
    }
}

/// The log file an msiexec command line writes (`/l*v <file>`, `/log <file>`), if any.
pub fn msiexec_log(args: &[String]) -> Option<&str> {
    args.windows(2).find_map(|w| {
        let s = w[0].to_ascii_lowercase();
        let s = s.strip_prefix('-').map(|x| format!("/{x}")).unwrap_or(s);
        let is_log = s == "/log"
            || (s.starts_with("/l") && s[2..].chars().all(|c| "iwearucmopvx+!*".contains(c)));
        is_log.then_some(w[1].as_str())
    })
}

/// PowerShell's serialized progress records on stderr ("#< CLIXML" with only progress
/// objects, e.g. "Preparing modules for first use"): not an error, so not worth logging.
pub fn is_progress_noise(stderr: &str) -> bool {
    let t = stderr.trim();
    t.starts_with("#< CLIXML") && !t.contains("S=\"Error\"") && !t.contains("S=\"Warning\"")
}

/// The command line inside a [`run_script`] (for tests and the fake guest).
pub fn run_script_command_line(script: &str) -> Option<String> {
    let start = script.find("$psi.Arguments = '")? + "$psi.Arguments = '".len();
    let rest = &script[start..];
    let end = rest.find("'\n")?;
    Some(rest[..end].replace("''", "'"))
}

/// Program names that mean the system's msiexec (guest-exec doesn't search PATH reliably).
pub fn resolve_program(program: &str) -> String {
    match program.to_ascii_lowercase().as_str() {
        "msiexec" | "msiexec.exe" => MSIEXEC.to_owned(),
        "powershell" | "powershell.exe" => crate::images::golden::POWERSHELL.to_owned(),
        "cmd" | "cmd.exe" => r"C:\Windows\System32\cmd.exe".to_owned(),
        _ => program.to_owned(),
    }
}

/// Make the guest folder (and clear an old install log, so a failed run can't show a
/// stale one).
pub fn prepare_script() -> String {
    format!(
        "$ErrorActionPreference = 'Stop'\n\
         New-Item -ItemType Directory -Force -Path '{GUEST_DIR}' | Out-Null\n\
         Remove-Item -Force -ErrorAction SilentlyContinue '{INSTALL_LOG}', '{UNINSTALL_LOG}'\n\
         'ok'\n"
    )
}

/// One line of JSON: the agent's MSI product (if installed) and its services.
pub fn status_script() -> String {
    format!(
        r#"$ErrorActionPreference = 'SilentlyContinue'
$keys = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*',
        'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*'
$all = @(Get-ItemProperty $keys | Where-Object {{ $_.DisplayName -like '{PRODUCT_PATTERN}' }})
$p = $all | Where-Object {{ $_.DisplayName -notlike '*Manager*' }} | Select-Object -First 1
if (-not $p) {{ $p = $all | Select-Object -First 1 }}
$pr = @($all | ForEach-Object {{ [ordered]@{{ name = $_.DisplayName; version = $_.DisplayVersion; code = $_.PSChildName }} }})
$s = @(Get-Service | Where-Object {{ $_.Name -like '*ControlUp*' -or $_.DisplayName -like '*ControlUp*' }} |
  ForEach-Object {{ [ordered]@{{ name = $_.Name; display = $_.DisplayName; status = "$($_.Status)" }} }})
$o = [ordered]@{{ product = $p.DisplayName; version = $p.DisplayVersion; product_code = $p.PSChildName; products = $pr; services = $s }}
$o | ConvertTo-Json -Compress -Depth 4
"#
    )
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct Service {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub display: String,
    #[serde(default)]
    pub status: String,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct Status {
    pub product: Option<String>,
    pub version: Option<String>,
    pub product_code: Option<String>,
    /// Every installed ControlUp product: the Agent Manager and the agent it downloads
    /// (e.g. "ControlUp Edge DX - SIP Agent") are separate MSI products.
    #[serde(default, deserialize_with = "one_or_many")]
    pub products: Vec<Product>,
    #[serde(default, deserialize_with = "one_or_many")]
    pub services: Vec<Service>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct Product {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
}

/// Product codes look like `{GUID}`; anything else isn't one we'll pass to msiexec /x.
fn is_product_code(c: &str) -> bool {
    c.len() == 38
        && c.starts_with('{')
        && c.ends_with('}')
        && c[1..37]
            .chars()
            .all(|ch| ch.is_ascii_hexdigit() || ch == '-')
}

/// PowerShell 5 turns a one-element array into a bare object (and an empty one into null).
fn one_or_many<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany<T> {
        Many(Vec<T>),
        One(T),
        None(()),
    }
    Ok(match Option::<OneOrMany<T>>::deserialize(d)? {
        Some(OneOrMany::Many(v)) => v,
        Some(OneOrMany::One(s)) => vec![s],
        _ => vec![],
    })
}

impl Status {
    pub fn parse(stdout: &str) -> Option<Self> {
        let line = stdout
            .lines()
            .rev()
            .find(|l| l.trim_start().starts_with('{'))?;
        let mut s: Self = serde_json::from_str(line.trim()).ok()?;
        // Normalize primary product/version/code from `products` so the actual agent (e.g.
        // "ControlUp Edge DX - SIP Agent") is reported ahead of "ControlUp Agent Manager"
        // regardless of registry enumeration order.
        if let Some(p) = s.primary_product().cloned() {
            let same_product = p.name == s.product;
            s.product = p.name;
            s.version = p
                .version
                .filter(|v| !v.is_empty())
                .or_else(|| same_product.then_some(s.version).flatten());
            s.product_code = p
                .code
                .or_else(|| same_product.then_some(s.product_code).flatten());
        }
        Some(s)
    }

    fn is_manager_product(p: &Product) -> bool {
        p.name
            .as_deref()
            .is_some_and(|n| n.to_ascii_lowercase().contains("manager"))
    }

    /// Primary ControlUp product to report in status: prefer the non-manager agent product
    /// (e.g. "ControlUp Edge DX - SIP Agent") when installed, falling back to Agent Manager
    /// only when no agent product is present yet.
    pub fn primary_product(&self) -> Option<&Product> {
        let named = || {
            self.products
                .iter()
                .filter(|p| p.name.as_deref().is_some_and(|n| !n.is_empty()))
        };
        named()
            .find(|p| !Self::is_manager_product(p))
            .or_else(|| named().next())
    }

    pub fn installed(&self) -> bool {
        self.product.as_deref().is_some_and(|p| !p.is_empty())
    }

    fn is_manager(s: &Service) -> bool {
        s.name.contains("Manager") || s.display.contains("Manager")
    }

    /// The Agent Manager's service is running (or, if no service is recognisably the
    /// manager, every ControlUp service is).
    pub fn running(&self) -> bool {
        let managers: Vec<&Service> = self
            .services
            .iter()
            .filter(|s| Self::is_manager(s))
            .collect();
        if managers.is_empty() {
            !self.services.is_empty() && self.services.iter().all(|s| s.status == "Running")
        } else {
            managers.iter().all(|s| s.status == "Running")
        }
    }

    /// The ControlUp Agent's own services (everything but the Agent Manager).
    pub fn agent_services(&self) -> Vec<&Service> {
        self.services
            .iter()
            .filter(|s| !Self::is_manager(s))
            .collect()
    }

    /// One sentence about the ControlUp Agent the Agent Manager installs.
    pub fn agent_summary(&self) -> String {
        let a = self.agent_services();
        if a.is_empty() {
            return "It installs the ControlUp Agent after the device registers.".to_owned();
        }
        let line = a
            .iter()
            .map(|s| {
                let n = if s.display.is_empty() {
                    &s.name
                } else {
                    &s.display
                };
                format!("{n}: {}", s.status)
            })
            .collect::<Vec<_>>()
            .join("; ");
        if a.iter().all(|s| s.status == "Running") {
            "The ControlUp Agent is installed and running.".to_owned()
        } else {
            format!("The ControlUp Agent is installed but not running ({line}).")
        }
    }

    /// Product codes look like `{GUID}`; anything else isn't one we'll pass to msiexec /x.
    pub fn msi_product_code(&self) -> Option<&str> {
        self.product_code.as_deref().filter(|c| is_product_code(c))
    }

    /// What to remove, in order: (name, product code). The Agent Manager goes first:
    /// while it runs it reinstalls the agent it manages as soon as that is removed.
    /// Falls back to `product_code` when the guest didn't report `products`.
    pub fn uninstall_order(&self) -> Vec<(String, String)> {
        let mut v: Vec<(String, String)> = self
            .products
            .iter()
            .filter_map(|p| {
                let code = p.code.as_deref().filter(|c| is_product_code(c))?;
                Some((p.name.clone().unwrap_or_default(), code.to_owned()))
            })
            .collect();
        if v.is_empty()
            && let Some(c) = self.msi_product_code()
        {
            v.push((self.product.clone().unwrap_or_default(), c.to_owned()));
        }
        v.sort_by_key(|(name, _)| !name.contains("Manager"));
        v.dedup_by(|a, b| a.1 == b.1);
        v
    }

    /// e.g. "ControlUp Agent Manager (cuAgentManager): Running".
    pub fn service_line(&self) -> Option<String> {
        if self.services.is_empty() {
            return None;
        }
        Some(
            self.services
                .iter()
                .map(|s| {
                    if s.display.is_empty() || s.display == s.name {
                        format!("{}: {}", s.name, s.status)
                    } else {
                        format!("{} ({}): {}", s.display, s.name, s.status)
                    }
                })
                .collect::<Vec<_>>()
                .join("; "),
        )
    }
}

/// msiexec / Windows Installer exit codes, in plain words. `Ok` = installed fine
/// (`Some(note)` when a restart is needed).
pub fn msi_exit(code: i32) -> Result<Option<&'static str>, (String, &'static str)> {
    let fail = |what: &str, hint: &'static str| Err((format!("{what} (exit code {code})"), hint));
    match code {
        0 => Ok(None),
        3010 | 1641 => Ok(Some(
            "Windows needs a restart to finish the install; restart the machine.",
        )),
        1602 => fail(
            "The installer was cancelled",
            "Check the silent-install command has /qn and every property the installer needs.",
        ),
        1603 => fail(
            "The installer hit a fatal error",
            "Use Collect logs and look for \"Return value 3\" in install.log: it names the step that failed (often the registration code or tenant).",
        ),
        1618 => fail(
            "Another installation is already running in the machine",
            "Wait a few minutes (Windows Update may be installing) and try again.",
        ),
        1619 => fail(
            "The installer file couldn't be opened",
            "Upload the installer again on the Agent profiles page; it may be damaged.",
        ),
        1620 => fail(
            "The installer file isn't a valid Windows Installer package",
            "Upload the right .msi on the Agent profiles page.",
        ),
        1625 | 1643 => fail(
            "A Windows policy blocked the install",
            "Check the machine's software restriction or AppLocker policies.",
        ),
        1638 => fail(
            "Another version of the agent is already installed",
            "Uninstall it first (Uninstall on the Agent tab), or go back to the before-agent snapshot.",
        ),
        1639 => fail(
            "msiexec couldn't read the command line (it showed its help dialog instead of installing)",
            "Check the silent-install command on the Agent profiles page (quotes, option names, a file after /l*v), or go back to the default.",
        ),
        1605 => fail(
            "The agent isn't installed",
            "Nothing to uninstall. Use Check status to refresh.",
        ),
        _ => fail(
            "The installer failed",
            "Use Collect logs and read install.log for the reason.",
        ),
    }
}

/// Collect logs, step 1: find the agent's and installer's logs, copy each into
/// [`STAGE_DIR`] (opened shared, so files the agent is writing can be read; only the last
/// `tail_bytes` of big files), and print a JSON list of what was staged.
pub fn stage_logs_script(tail_bytes: u64, max_files: usize, max_total: u64) -> String {
    format!(
        r#"$ErrorActionPreference = 'SilentlyContinue'
$stage = '{STAGE_DIR}'
Remove-Item -Recurse -Force $stage
New-Item -ItemType Directory -Force -Path $stage | Out-Null
# Windows Event Log: the agent's own sources, plus Windows Installer events about ControlUp
# products, as text (so secrets can be scrubbed), newest first.
$evdir = '{EVENTS_DIR}'
Remove-Item -Recurse -Force $evdir
New-Item -ItemType Directory -Force -Path $evdir | Out-Null
$sources = @({EVENT_SOURCES})
$ev = @()
foreach ($src in $sources) {{
  $ev += @(Get-WinEvent -FilterHashtable @{{ ProviderName = $src }} -MaxEvents 2000 -ErrorAction SilentlyContinue)
}}
foreach ($l in @(Get-WinEvent -ListLog '*ControlUp*', '*SIP*' -ErrorAction SilentlyContinue | Where-Object {{ $_.RecordCount }})) {{
  $ev += @(Get-WinEvent -LogName $l.LogName -MaxEvents 2000 -ErrorAction SilentlyContinue)
}}
$ev += @(Get-WinEvent -FilterHashtable @{{ LogName = 'Application'; ProviderName = 'MsiInstaller' }} -MaxEvents 3000 -ErrorAction SilentlyContinue |
  Where-Object {{ $_.Message -match 'ControlUp|SIP Agent|Agent Manager' }})
$ev = @($ev | Sort-Object RecordId, LogName -Unique | Sort-Object TimeCreated -Descending)
$text = "Windows Event Log: sources $($sources -join ', '), logs named *ControlUp* or *SIP*, and MsiInstaller events about ControlUp. $($ev.Count) event(s), newest first.`r`n`r`n"
$text += ($ev | Format-List TimeCreated, LogName, ProviderName, Id, LevelDisplayName, Message | Out-String -Width 4096)
Set-Content -LiteralPath (Join-Path $evdir 'ControlUp events.txt') -Value $text -Encoding UTF8
$roots = @('{GUEST_DIR}', "$env:ProgramFiles\ControlUp", "${{env:ProgramFiles(x86)}}\ControlUp",
           "$env:ProgramData\ControlUp", "$env:ProgramFiles\Smart-X", "$env:ProgramData\Smart-X")
$files = foreach ($r in $roots) {{
  if (Test-Path -LiteralPath $r) {{
    Get-ChildItem -LiteralPath $r -Recurse -File -Force |
      Where-Object {{ $_.Extension -in '.log', '.txt', '.json', '.xml', '.config' -or $_.Name -like '*.log.*' }}
  }}
}}
$files = @($files | Sort-Object LastWriteTime -Descending | Select-Object -First {max_files})
$out = @(); $total = 0; $i = 0
foreach ($f in $files) {{
  $i++
  $dst = Join-Path $stage ('{{0:D4}}.bin' -f $i)
  $entry = [ordered]@{{ source = $f.FullName; staged = $dst; size = $f.Length; copied = 0; truncated = $false; error = $null }}
  if ($total -ge {max_total}) {{ $entry.error = 'skipped: the collection is already at its size limit'; $out += $entry; continue }}
  try {{
    $in = [System.IO.File]::Open($f.FullName, 'Open', 'Read', 'ReadWrite, Delete')
    try {{
      $len = $in.Length
      if ($len -gt {tail_bytes}) {{ [void]$in.Seek(-{tail_bytes}, 'End'); $entry.truncated = $true }}
      $o = [System.IO.File]::Create($dst)
      try {{ $in.CopyTo($o) }} finally {{ $o.Close() }}
      $entry.copied = (Get-Item -LiteralPath $dst).Length
      $total += $entry.copied
    }} finally {{ $in.Close() }}
  }} catch {{ $entry.error = $_.Exception.Message }}
  $out += $entry
}}
ConvertTo-Json -Compress -Depth 3 -InputObject @($out)
"#
    )
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct StagedFile {
    pub source: String,
    pub staged: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub copied: u64,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub error: Option<String>,
}

pub fn parse_staged(stdout: &str) -> Option<Vec<StagedFile>> {
    let text = stdout.trim();
    let start = text.find(['[', '{'])?;
    let json = &text[start..];
    if let Ok(v) = serde_json::from_str::<Vec<StagedFile>>(json) {
        return Some(v);
    }
    serde_json::from_str::<StagedFile>(json)
        .ok()
        .map(|f| vec![f])
}

pub fn cleanup_stage_script() -> String {
    format!(
        "Remove-Item -Recurse -Force -ErrorAction SilentlyContinue '{STAGE_DIR}', '{EVENTS_DIR}'\n'ok'\n"
    )
}

/// `C:\Program Files\ControlUp\x.log` → `C/Program Files/ControlUp/x.log` (zip entry name).
pub fn zip_name(source: &str) -> String {
    let s = source.replace('\\', "/").replace(':', "");
    s.split('/')
        .filter(|p| !p.is_empty() && *p != "." && *p != "..")
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_parsing() {
        let s = Status::parse(
            "noise\r\n{\"product\":\"ControlUp Agent Manager\",\"version\":\"2.18.1.411\",\"product_code\":\"{2AE0BDC4-26B3-4352-81EA-F4811B5B9B60}\",\"services\":{\"name\":\"cuAgentManager\",\"display\":\"ControlUp Agent Manager\",\"status\":\"Running\"}}\r\n",
        )
        .unwrap();
        assert!(s.installed() && s.running());
        assert_eq!(s.version.as_deref(), Some("2.18.1.411"));
        assert_eq!(
            s.msi_product_code(),
            Some("{2AE0BDC4-26B3-4352-81EA-F4811B5B9B60}")
        );
        assert_eq!(
            s.service_line().unwrap(),
            "ControlUp Agent Manager (cuAgentManager): Running"
        );
        let none =
            Status::parse(r#"{"product":null,"version":null,"product_code":null,"services":[]}"#)
                .unwrap();
        assert!(!none.installed() && !none.running());
        let null_services = Status::parse(r#"{"product":"x","services":null}"#).unwrap();
        assert!(null_services.services.is_empty());
        let bad_code = Status {
            product_code: Some("{x}; calc".into()),
            ..Default::default()
        };
        assert_eq!(bad_code.msi_product_code(), None);
    }

    #[test]
    fn uninstall_removes_the_manager_first() {
        // As a real Windows 11 guest reports it: the agent before the Manager.
        let s = Status::parse(
            r#"{"product":"ControlUp Edge DX - SIP Agent","version":"2.18.2.10071","product_code":"{0EE8541E-2D9F-4382-820F-DE7B93F7ED53}","products":[{"name":"ControlUp Edge DX - SIP Agent","version":"2.18.2.10071","code":"{0EE8541E-2D9F-4382-820F-DE7B93F7ED53}"},{"name":"ControlUp Agent Manager","version":"2.18.1.411","code":"{2AE0BDC4-26B3-4352-81EA-F4811B5B9B60}"}],"services":[]}"#,
        )
        .unwrap();
        let order: Vec<_> = s.uninstall_order().into_iter().map(|(n, _)| n).collect();
        assert_eq!(
            order,
            ["ControlUp Agent Manager", "ControlUp Edge DX - SIP Agent"]
        );
        // PowerShell 5 sends a one-element array as a bare object; older guests send none.
        let one = Status::parse(
            r#"{"product":"ControlUp Agent Manager","product_code":"{2AE0BDC4-26B3-4352-81EA-F4811B5B9B60}","products":{"name":"ControlUp Agent Manager","code":"{2AE0BDC4-26B3-4352-81EA-F4811B5B9B60}"}}"#,
        )
        .unwrap();
        assert_eq!(one.uninstall_order().len(), 1);
        let legacy = Status::parse(
            r#"{"product":"ControlUp Agent Manager","product_code":"{2AE0BDC4-26B3-4352-81EA-F4811B5B9B60}"}"#,
        )
        .unwrap();
        assert_eq!(legacy.uninstall_order().len(), 1);
        let bad = Status::parse(r#"{"products":[{"name":"x","code":"{x}; calc"}]}"#).unwrap();
        assert!(bad.uninstall_order().is_empty());
    }

    #[test]
    fn primary_product_prefers_agent_over_manager_in_any_order() {
        // Registry order 1: Agent Manager listed before SIP Agent (what caused `2.18.1.411`
        // to hide SIP Agent `2.18.2.10071`).
        let manager_first = Status::parse(
            r#"{"product":"ControlUp Agent Manager","version":"2.18.1.411","product_code":"{2AE0BDC4-26B3-4352-81EA-F4811B5B9B60}","products":[{"name":"ControlUp Agent Manager","version":"2.18.1.411","code":"{2AE0BDC4-26B3-4352-81EA-F4811B5B9B60}"},{"name":"ControlUp Edge DX - SIP Agent","version":"2.18.2.10071","code":"{0EE8541E-2D9F-4382-820F-DE7B93F7ED53}"}],"services":[]}"#,
        )
        .unwrap();
        assert_eq!(
            manager_first.product.as_deref(),
            Some("ControlUp Edge DX - SIP Agent")
        );
        assert_eq!(manager_first.version.as_deref(), Some("2.18.2.10071"));
        assert_eq!(
            manager_first.msi_product_code(),
            Some("{0EE8541E-2D9F-4382-820F-DE7B93F7ED53}")
        );
        // Uninstall order must still remove Agent Manager first!
        let order: Vec<_> = manager_first
            .uninstall_order()
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(
            order,
            ["ControlUp Agent Manager", "ControlUp Edge DX - SIP Agent"]
        );

        // Registry order 2: SIP Agent listed before Agent Manager.
        let agent_first = Status::parse(
            r#"{"product":"ControlUp Edge DX - SIP Agent","version":"2.18.2.10071","product_code":"{0EE8541E-2D9F-4382-820F-DE7B93F7ED53}","products":[{"name":"ControlUp Edge DX - SIP Agent","version":"2.18.2.10071","code":"{0EE8541E-2D9F-4382-820F-DE7B93F7ED53}"},{"name":"ControlUp Agent Manager","version":"2.18.1.411","code":"{2AE0BDC4-26B3-4352-81EA-F4811B5B9B60}"}],"services":[]}"#,
        )
        .unwrap();
        assert_eq!(
            agent_first.product.as_deref(),
            Some("ControlUp Edge DX - SIP Agent")
        );
        assert_eq!(agent_first.version.as_deref(), Some("2.18.2.10071"));

        // Agent Manager alone (before SIP Agent is downloaded): reports Manager version.
        let manager_only = Status::parse(
            r#"{"product":"ControlUp Agent Manager","version":"2.18.1.411","product_code":"{2AE0BDC4-26B3-4352-81EA-F4811B5B9B60}","products":{"name":"ControlUp Agent Manager","version":"2.18.1.411","code":"{2AE0BDC4-26B3-4352-81EA-F4811B5B9B60}"},"services":[]}"#,
        )
        .unwrap();
        assert_eq!(
            manager_only.product.as_deref(),
            Some("ControlUp Agent Manager")
        );
        assert_eq!(manager_only.version.as_deref(), Some("2.18.1.411"));

        // PowerShell status script also prefers non-manager product when choosing `$p`.
        let script = status_script();
        assert!(script.contains("-notlike '*Manager*'"), "{script}");
    }

    #[test]
    fn exit_codes() {
        assert_eq!(msi_exit(0), Ok(None));
        assert!(msi_exit(3010).unwrap().is_some());
        let (m, h) = msi_exit(1603).unwrap_err();
        assert!(m.contains("1603") && h.contains("Collect logs"));
        assert!(msi_exit(12345).is_err());
    }

    #[test]
    fn staged_parsing_and_names() {
        let one = parse_staged(r#"{"source":"C:\\a.log","staged":"C:\\s\\0001.bin","size":5,"copied":5,"truncated":false,"error":null}"#).unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(parse_staged("[]").unwrap().len(), 0);
        assert_eq!(
            zip_name(r"C:\Program Files\ControlUp\..\x.log"),
            "C/Program Files/ControlUp/x.log"
        );
        assert_eq!(resolve_program("MSIEXEC"), MSIEXEC);
    }

    #[test]
    fn progress_noise() {
        assert!(is_progress_noise(
            "#< CLIXML\r\n<Objs Version=\"1.1.0.1\"><Obj S=\"progress\" RefId=\"0\"></Obj></Objs>"
        ));
        assert!(!is_progress_noise(
            "#< CLIXML\r\n<Objs><S S=\"Error\">boom</S></Objs>"
        ));
        assert!(!is_progress_noise("msiexec failed"));
    }

    #[test]
    fn msiexec_command_lines() {
        let args: Vec<String> = [
            "/i",
            r"C:\Windows\Temp\testlab-agent\a.msi",
            "/qn",
            "TENANT=t.example",
            "GROUP=Lab Group",
            r"C:\Program Files\x.log",
            "ONLYSTARTONBOOT=1",
        ]
        .map(String::from)
        .to_vec();
        let line = msi_command_line(&args);
        // msiexec wants PROP="a b", never "PROP=a b" (that hangs on its usage dialog).
        assert_eq!(
            line,
            r#"/i C:\Windows\Temp\testlab-agent\a.msi /qn TENANT=t.example GROUP="Lab Group" "C:\Program Files\x.log" ONLYSTARTONBOOT=1"#
        );
        let script = run_script(MSIEXEC, &format!("{line} NAME=o'brien"), None);
        assert!(script.contains("NAME=o''brien"));
        assert_eq!(
            run_script_command_line(&script).unwrap(),
            format!("{line} NAME=o'brien")
        );
        assert_eq!(
            crate::agent::tokenize(&line).unwrap(),
            args,
            "the line splits back into the same words"
        );
    }

    fn words(s: &str) -> Vec<String> {
        crate::agent::tokenize(s).unwrap()
    }

    #[test]
    fn msiexec_command_lines_that_would_hang_are_refused() {
        let ok = [
            &crate::agent::WINDOWS_DEFAULT_COMMAND["msiexec ".len()..],
            r#"/i "{installer}" /quiet /norestart TENANT="{tenant}" DEVREGCODE={code}"#,
            r#"-i "{installer}" -qn /log "{log}""#,
            r#"/package "{installer}" /passive "GROUP=Lab Group""#,
            r#"/i "{installer}" /qn /L*V+ "{log}" ONLYSTARTONBOOT=1"#,
        ];
        for c in ok {
            assert_eq!(check_msiexec_args(&words(c)), Ok(()), "{c}");
        }
        let bad = [
            (r#"/i "{installer}" /qn /silent"#, "no /silent option"),
            (r#"/i "{installer}" /qn foo"#, "\"foo\" is neither"),
            (r#"/i "{installer}" /qn /l*v"#, "/l*v needs a file"),
            (
                r#"/i "{installer}" /qn /l*v /norestart"#,
                "/l*v needs a file",
            ),
            (r#"/i "{installer}" TENANT=x"#, "no quiet switch"),
            (r#"/i "{installer}" /qn+"#, "waits for a click"),
            (r#"/i "{installer}" /qb"#, "waits for a click"),
            ("/qn TENANT=x", "no /i"),
            ("/i", "/i needs a file"),
            ("/i a.msi /i b.msi /qn", "more than one package"),
            (r#"/x "{installer}" /qn"#, "isn't an install"),
            (
                r#"/i "{installer}" /qn /forcerestart"#,
                "restarts the machine",
            ),
            (r#"/i "{installer}" /qn 1TENANT=x"#, "neither an option"),
        ];
        for (c, why) in bad {
            let e = check_msiexec_args(&words(c)).unwrap_err();
            assert!(e.contains(why), "{c}: {e}");
        }
        assert_eq!(
            msiexec_log(&words(r#"/i x /qn /l*v "C:\a b\i.log""#)),
            Some(r"C:\a b\i.log")
        );
        assert_eq!(msiexec_log(&words("/i x /qn")), None);
    }

    #[test]
    fn usage_dialog_watchdog() {
        let s = run_script(
            MSIEXEC,
            "/i x.msi /qn /l*v C:\\l.log",
            Some(r"C:\o'k\l.log"),
        );
        assert!(s.contains(r"$log = 'C:\o''k\l.log'"), "{s}");
        assert!(s.contains(&format!("AddSeconds({USAGE_DIALOG_WAIT_SECS})")));
        assert!(s.contains("$p.Kill()") && s.contains("exit 1639"), "{s}");
        // The fake guest (and tests) still find the command line in it.
        assert_eq!(
            run_script_command_line(&s).unwrap(),
            "/i x.msi /qn /l*v C:\\l.log"
        );
        let plain = run_script(MSIEXEC, "/i x.msi /qn", None);
        assert!(plain.contains("$p.WaitForExit()") && !plain.contains("1639"));
        let (m, h) = msi_exit(1639).unwrap_err();
        assert!(
            m.contains("couldn't read the command line") && h.contains("Agent profiles"),
            "{m} {h}"
        );
    }

    #[test]
    fn extras_are_added_unless_the_command_sets_them() {
        let args: Vec<String> = vec!["/i".into(), "x.msi".into(), "group=Mine".into()];
        assert_eq!(
            msi_extras(&args, Some("Lab Group"), Some("p.example:8080"), true),
            vec![
                "PROXY=p.example:8080".to_owned(),
                "ONLYSTARTONBOOT=1".to_owned()
            ]
        );
        assert_eq!(
            msi_extras(&[], Some("Lab Group"), None, false),
            vec!["GROUP=Lab Group".to_owned()]
        );
        assert!(msi_extras(&[], None, None, false).is_empty());
    }

    #[test]
    fn manager_and_agent_services() {
        let svc = |name: &str, display: &str, status: &str| Service {
            name: name.into(),
            display: display.into(),
            status: status.into(),
        };
        let mut s = Status {
            product: Some("ControlUp Agent Manager".into()),
            services: vec![svc(
                "ControlUp Agent Manager",
                "ControlUp Agent Manager",
                "Running",
            )],
            ..Default::default()
        };
        assert!(s.running());
        assert!(s.agent_summary().contains("after the device registers"));
        s.services
            .push(svc("cuAgent", "ControlUp Agent", "Stopped"));
        // The manager decides "running"; the agent's own state is reported alongside.
        assert!(s.running());
        assert!(s.agent_summary().contains("installed but not running"));
        s.services[1].status = "Running".into();
        assert!(s.agent_summary().contains("installed and running"));
    }
}
