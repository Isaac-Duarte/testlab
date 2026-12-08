//! Windows specifics: where things go in the guest, the PowerShell that reads the agent's
//! state, and what msiexec's exit codes mean.
//!
//! The ControlUp agent installs as the MSI product "ControlUp Agent Manager" (product code
//! and version from the Uninstall registry key) with a Windows service of the same display
//! name (found by `*ControlUp*` on name or display name, so a renamed service still shows).

use serde::Deserialize;

/// Folder in the guest for the installer and the installer's logs.
pub const GUEST_DIR: &str = r"C:\Windows\Temp\testlab-agent";
pub const INSTALL_LOG: &str = r"C:\Windows\Temp\testlab-agent\install.log";
pub const UNINSTALL_LOG: &str = r"C:\Windows\Temp\testlab-agent\uninstall.log";
/// Where "Collect logs" stages copies before pulling them.
pub const STAGE_DIR: &str = r"C:\Windows\Temp\testlab-logs";
pub const MSIEXEC: &str = r"C:\Windows\System32\msiexec.exe";
/// Registry DisplayName pattern of the agent's MSI product.
pub const PRODUCT_PATTERN: &str = "ControlUp*";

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
$p = Get-ItemProperty $keys | Where-Object {{ $_.DisplayName -like '{PRODUCT_PATTERN}' }} | Select-Object -First 1
$s = @(Get-Service | Where-Object {{ $_.Name -like '*ControlUp*' -or $_.DisplayName -like '*ControlUp*' }} |
  ForEach-Object {{ [ordered]@{{ name = $_.Name; display = $_.DisplayName; status = "$($_.Status)" }} }})
$o = [ordered]@{{ product = $p.DisplayName; version = $p.DisplayVersion; product_code = $p.PSChildName; services = $s }}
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
    #[serde(default, deserialize_with = "one_or_many")]
    pub services: Vec<Service>,
}

/// PowerShell 5 turns a one-element array into a bare object (and an empty one into null).
fn one_or_many<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<Service>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        Many(Vec<Service>),
        One(Service),
        None(()),
    }
    Ok(match Option::<OneOrMany>::deserialize(d)? {
        Some(OneOrMany::Many(v)) => v,
        Some(OneOrMany::One(s)) => vec![s],
        _ => vec![],
    })
}

impl Status {
    pub fn parse(stdout: &str) -> Option<Status> {
        let line = stdout
            .lines()
            .rev()
            .find(|l| l.trim_start().starts_with('{'))?;
        serde_json::from_str(line.trim()).ok()
    }

    pub fn installed(&self) -> bool {
        self.product.as_deref().is_some_and(|p| !p.is_empty())
    }

    pub fn running(&self) -> bool {
        !self.services.is_empty() && self.services.iter().all(|s| s.status == "Running")
    }

    /// Product codes look like `{GUID}`; anything else isn't one we'll pass to msiexec /x.
    pub fn msi_product_code(&self) -> Option<&str> {
        self.product_code.as_deref().filter(|c| {
            c.len() == 38
                && c.starts_with('{')
                && c.ends_with('}')
                && c[1..37]
                    .chars()
                    .all(|ch| ch.is_ascii_hexdigit() || ch == '-')
        })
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
            "msiexec rejected the command line",
            "Check the silent-install command on the Agent profiles page (quotes, property names).",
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
    format!("Remove-Item -Recurse -Force -ErrorAction SilentlyContinue '{STAGE_DIR}'\n'ok'\n")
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
}
