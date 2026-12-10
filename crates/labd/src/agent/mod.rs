//! ControlUp agent management: profiles (tenant, sealed registration code, per-OS
//! install method), the per-machine agent state and guided checklists, and the Windows,
//! Linux and macOS install/uninstall/check/collect-logs jobs (see [`jobs`], [`windows`],
//! [`linux`], [`macos`]).
//!
//! Secrets: the registration code is sealed in the database (`crate::secrets`) and only
//! opened inside a job (to fill in the install command or macOS config file) or by the
//! audited, admin-only reveal endpoint. The tenant is treated as sensitive too: members
//! never see it, and both are scrubbed from every job log line, error and collected log file.

pub mod installer;
pub mod jobs;
pub mod linux;
pub mod logs;
pub mod macos;
pub mod windows;

use std::path::PathBuf;
use std::str::FromStr;

use lab_core::{
    AgentLogsInfo, AgentMethod, AgentOsMethod, AgentOsMethodInput, AgentOsMethods, AgentProfile,
    AgentState, GuidedStep, InstallerSource, LabError, LabResult, Machine, MachineAgent, OsFamily,
};
use sqlx::FromRow;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::db::{self, Db, fmt_ts, now, parse_ts};
use crate::error::internal;
use crate::secrets::SecretBox;

/// The snapshot an install takes first, so testing is "revert → install → inspect".
pub const BEFORE_AGENT_SNAPSHOT: &str = "before-agent";
pub const BEFORE_AGENT_DESCRIPTION: &str = "Taken by Testlab right before installing the agent";

/// Windows default: ControlUp's documented silent install (docs/controlup-agent-install.md),
/// plus a verbose log for "Collect logs". The code and tenant are each one quoted argument.
pub const WINDOWS_DEFAULT_COMMAND: &str =
    r#"msiexec /i "{installer}" /qn DEVREGCODE="{code}" TENANT="{tenant}" ALLUSERS=1 /l*v "{log}""#;

/// Linux default: ControlUp's install script (docs/controlup-agent-install.md), run with
/// /bin/sh as root through the guest agent (so no sudo).
pub const LINUX_DEFAULT_COMMAND: &str = linux::DEFAULT_COMMAND;

/// macOS default: ControlUp's `.pkg` installer (`docs/controlup-agent-install.md`), with
/// credentials passed via `/tmp/ControlUpEdgeDX.json` (`0600`) rather than process arguments.
pub const MACOS_DEFAULT_COMMAND: &str = macos::DEFAULT_COMMAND;

/// The default install command for an OS.
pub fn default_command(os: &OsFamily) -> &'static str {
    match os {
        OsFamily::Windows => WINDOWS_DEFAULT_COMMAND,
        OsFamily::Linux => LINUX_DEFAULT_COMMAND,
        OsFamily::MacOs => MACOS_DEFAULT_COMMAND,
    }
}

/// ControlUp's official downloads (the "download latest" default per OS).
pub const WINDOWS_DOWNLOAD_URL: &str = "https://downloads.sip.controlup.com/agentmanagersetup.msi";
pub const LINUX_DOWNLOAD_URL: &str = "https://downloads.sip.controlup.com/sip-install-v2.sh";
pub const MAC_DOWNLOAD_URL: &str =
    "https://downloads.sip.controlup.com/ControlUp%20Agent%20Manager.pkg";

pub const PLACEHOLDERS: &[&str] = &["{installer}", "{tenant}", "{code}", "{log}"];

pub const NO_STEPS: &str = "An admin hasn't written the steps for this system yet.";

const MAX_STEPS: usize = 50;
const MAX_STEP_LEN: usize = 4000;
const MAX_COMMAND_LEN: usize = 2000;

pub fn os_key(os: &OsFamily) -> &'static str {
    match os {
        OsFamily::Windows => "windows",
        OsFamily::Linux => "linux",
        OsFamily::MacOs => "mac_os",
    }
}

pub fn os_label(os: &OsFamily) -> &'static str {
    match os {
        OsFamily::Windows => "Windows",
        OsFamily::Linux => "Linux",
        OsFamily::MacOs => "macOS",
    }
}

pub fn parse_os(s: &str) -> LabResult<OsFamily> {
    match s {
        "windows" => Ok(OsFamily::Windows),
        "linux" => Ok(OsFamily::Linux),
        "mac_os" => Ok(OsFamily::MacOs),
        _ => Err(LabError::invalid(
            format!("\"{s}\" isn't an operating system Testlab knows"),
            Some("Use windows, linux or mac_os."),
        )),
    }
}

/// What a new profile uses for an OS (ADR-0002 #5, #13).
pub fn default_method(os: &OsFamily) -> AgentOsMethod {
    let (method, command) = match os {
        OsFamily::Windows => (AgentMethod::Automatic, WINDOWS_DEFAULT_COMMAND.to_owned()),
        // Linux and macOS: automatic is supported and opt-in; turning it on fills in
        // [`LINUX_DEFAULT_COMMAND`] or [`MACOS_DEFAULT_COMMAND`].
        OsFamily::Linux | OsFamily::MacOs => (AgentMethod::Off, String::new()),
    };
    let download_url = match os {
        OsFamily::Windows => WINDOWS_DOWNLOAD_URL,
        OsFamily::Linux => LINUX_DOWNLOAD_URL,
        OsFamily::MacOs => MAC_DOWNLOAD_URL,
    };
    AgentOsMethod {
        method,
        source: InstallerSource::Download,
        download_url: download_url.to_owned(),
        installer: None,
        command,
        steps: vec![],
    }
}

pub fn default_methods() -> AgentOsMethods {
    AgentOsMethods {
        windows: default_method(&OsFamily::Windows),
        linux: default_method(&OsFamily::Linux),
        mac_os: default_method(&OsFamily::MacOs),
    }
}

pub fn method_for<'a>(m: &'a AgentOsMethods, os: &OsFamily) -> &'a AgentOsMethod {
    match os {
        OsFamily::Windows => &m.windows,
        OsFamily::Linux => &m.linux,
        OsFamily::MacOs => &m.mac_os,
    }
}

pub fn method_for_mut<'a>(m: &'a mut AgentOsMethods, os: &OsFamily) -> &'a mut AgentOsMethod {
    match os {
        OsFamily::Windows => &mut m.windows,
        OsFamily::Linux => &mut m.linux,
        OsFamily::MacOs => &mut m.mac_os,
    }
}

// ---------- validation ----------

pub fn validate_profile_name(raw: &str) -> LabResult<String> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > 64 || name.chars().any(char::is_control) {
        return Err(LabError::invalid(
            "A profile name needs 1 to 64 characters",
            Some("Like \"Lab tenant\" or \"Verbose logging\"."),
        ));
    }
    Ok(name.to_owned())
}

/// Tenant and code go into a command line, so they must be one plain word.
pub fn validate_credential(what: &str, raw: &str) -> LabResult<String> {
    let v = raw.trim();
    let ok = !v.is_empty()
        && v.len() <= 256
        && v.chars()
            .all(|c| c.is_ascii_graphic() && !"\"'`$%^&|<>;".contains(c));
    if !ok {
        return Err(LabError::invalid(
            format!("That {what} doesn't look right"),
            Some(&format!(
                "Paste the {what} exactly as ControlUp shows it: no spaces or quotes, up to 256 characters."
            )),
        ));
    }
    Ok(v.to_owned())
}

/// The tenant: any plain host name, exactly as the ControlUp console shows it.
pub fn validate_tenant(raw: &str) -> LabResult<String> {
    let v = raw.trim().to_ascii_lowercase();
    let ok = !v.is_empty()
        && v.len() <= 253
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
        && !v.starts_with(['.', '-'])
        && !v.ends_with(['.', '-']);
    if !ok {
        return Err(LabError::invalid(
            "That tenant doesn't look right",
            Some(
                "Paste the tenant exactly as the ControlUp console shows it, without spaces, quotes or https://.",
            ),
        ));
    }
    Ok(v)
}

/// Optional profile fields: `None` = not given; `Some("")` = clear.
#[expect(
    clippy::option_option,
    reason = "tri-state PATCH semantics: absent (None), clear (Some(None)), or set (Some(Some(val)))"
)]
fn optional(raw: Option<&str>) -> Option<Option<String>> {
    raw.map(|v| {
        let v = v.trim();
        (!v.is_empty()).then(|| v.to_owned())
    })
}

/// The device group: free text (it can have spaces), but no quotes or control characters
/// since it goes into a command line.
pub fn validate_group(raw: Option<&str>) -> LabResult<Option<Option<String>>> {
    let Some(v) = optional(raw) else {
        return Ok(None);
    };
    if let Some(g) = &v
        && (g.chars().count() > 128
            || g.chars()
                .any(|c| c.is_control() || "\"'`$%^&|<>;".contains(c)))
    {
        return Err(LabError::invalid(
            "That device group name can't be used",
            Some(
                "Use up to 128 characters without quotes or any of $ % ^ & | < > ; ` (spaces are fine).",
            ),
        ));
    }
    Ok(Some(v))
}

/// Proxy: host:port (no scheme).
pub fn validate_proxy(raw: Option<&str>) -> LabResult<Option<Option<String>>> {
    let Some(v) = optional(raw) else {
        return Ok(None);
    };
    if let Some(p) = &v {
        let ok = p.rsplit_once(':').is_some_and(|(host, port)| {
            !host.is_empty()
                && host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-.[]:".contains(c))
                && port.parse::<u16>().is_ok_and(|n| n > 0)
        });
        if !ok {
            return Err(LabError::invalid(
                format!("\"{p}\" isn't a proxy Testlab can use"),
                Some("Use host:port, like proxy.example.com:8080 (no http://)."),
            ));
        }
    }
    Ok(Some(v))
}

/// Linux proxy test IP (-x): an IP address.
pub fn validate_proxy_test_ip(raw: Option<&str>) -> LabResult<Option<Option<String>>> {
    let Some(v) = optional(raw) else {
        return Ok(None);
    };
    if let Some(ip) = &v
        && ip.parse::<std::net::IpAddr>().is_err()
    {
        return Err(LabError::invalid(
            format!("\"{ip}\" isn't an IP address"),
            Some(
                "The proxy test IP is an address such as 192.0.2.10; leave it empty if you don't need it.",
            ),
        ));
    }
    Ok(Some(v))
}

/// A proxy test IP only means something with a proxy.
pub fn check_proxy_pair(proxy: Option<&str>, test_ip: Option<&str>) -> LabResult<()> {
    if test_ip.is_some() && proxy.is_none() {
        return Err(LabError::invalid(
            "A proxy test IP needs a proxy",
            Some("Fill in the proxy (host:port) too, or clear the proxy test IP."),
        ));
    }
    Ok(())
}

pub fn validate_download_url(os: &OsFamily, raw: &str) -> LabResult<String> {
    validate_download_url_with_policy(*os, raw, false)
}

pub(crate) fn validate_download_url_with_policy(
    os: OsFamily,
    raw: &str,
    allow_private: bool,
) -> LabResult<String> {
    let v = raw.trim();
    crate::ssrf::validate_url_syntax(v, allow_private).map_err(|e| {
        let example = match os {
            OsFamily::Windows => WINDOWS_DOWNLOAD_URL,
            OsFamily::Linux => LINUX_DOWNLOAD_URL,
            OsFamily::MacOs => MAC_DOWNLOAD_URL,
        };
        LabError::invalid(
            format!("Invalid {} download address: {e}", os_label(&os)),
            Some(&format!(
                "Use an https:// URL on a public host. Example: {example}"
            )),
        )
    })?;
    Ok(v.to_owned())
}

fn validate_command(os: OsFamily, cmd: &str) -> LabResult<String> {
    let cmd = cmd.trim();
    let label = os_label(&os);
    let example = match os {
        OsFamily::Linux => LINUX_DEFAULT_COMMAND,
        OsFamily::MacOs => MACOS_DEFAULT_COMMAND,
        OsFamily::Windows => WINDOWS_DEFAULT_COMMAND,
    };
    if cmd.is_empty() || cmd.len() > MAX_COMMAND_LEN || cmd.contains(['\n', '\r']) {
        return Err(LabError::invalid(
            format!(
                "The {label} install command must be one line of up to {MAX_COMMAND_LEN} characters"
            ),
            Some(&format!("Example: {example}")),
        ));
    }
    if !cmd.contains("{installer}") {
        return Err(LabError::invalid(
            format!("The {label} install command doesn't use {{installer}}"),
            Some(&match os {
                OsFamily::Linux => "Put {installer} where the installer path goes: /bin/sh \"{installer}\" -t ...".to_owned(),
                OsFamily::MacOs => "Put {installer} where the installer path goes: sudo installer -pkg \"{installer}\" -target /".to_owned(),
                OsFamily::Windows => "Put {installer} where the installer path goes: msiexec /i \"{installer}\" /qn ...".to_owned(),
            }),
        ));
    }
    // Unknown {placeholders} are almost certainly typos.
    let mut rest = cmd;
    while let Some(i) = rest.find('{') {
        let after = &rest[i..];
        let end = after.find('}').map_or(after.len(), |j| j + 1);
        let ph = &after[..end];
        if !PLACEHOLDERS.contains(&ph) {
            return Err(LabError::invalid(
                format!("The {label} install command has an unknown placeholder {ph}"),
                Some("Use only {installer}, {tenant}, {code} and {log}."),
            ));
        }
        rest = &after[end..];
    }
    let words = tokenize(cmd)?;
    check_msiexec_template(&os, &words)?;
    check_linux_template(&os, &words)?;
    check_macos_template(&os, &words)?;
    Ok(cmd.to_owned())
}

/// A macOS command runs without a shell; one that runs `installer` must pass `-pkg` and
/// `-target`.
pub fn check_macos_template(os: &OsFamily, words: &[String]) -> LabResult<()> {
    if *os != OsFamily::MacOs {
        return Ok(());
    }
    macos::check_command(words).map_err(|why| {
        LabError::invalid(
            format!("The macOS install command won't work: {why}"),
            Some(&format!("The default is: {MACOS_DEFAULT_COMMAND}")),
        )
    })
}

/// A Linux command runs without a shell; one that runs ControlUp's install script must pass
/// the tenant and code with options the script knows.
pub fn check_linux_template(os: &OsFamily, words: &[String]) -> LabResult<()> {
    if *os != OsFamily::Linux {
        return Ok(());
    }
    linux::check_command(words).map_err(|why| {
        LabError::invalid(
            format!("The Linux install command won't work: {why}"),
            Some(&format!("The default is: {LINUX_DEFAULT_COMMAND}")),
        )
    })
}

/// A Windows command that runs msiexec must be one msiexec can read; otherwise it shows its
/// help dialog and the install hangs until the job's timeout.
pub fn check_msiexec_template(os: &OsFamily, words: &[String]) -> LabResult<()> {
    if *os != OsFamily::Windows || words.is_empty() {
        return Ok(());
    }
    if windows::resolve_program(&words[0]) != windows::MSIEXEC {
        return Ok(());
    }
    windows::check_msiexec_args(&words[1..]).map_err(|why| {
        LabError::invalid(
            format!("The Windows install command won't work with msiexec: {why}"),
            Some(&format!(
                "msiexec shows its help dialog and waits when it can't read its command line, so the install would hang. The default is: {WINDOWS_DEFAULT_COMMAND}"
            )),
        )
    })
}

fn validate_steps(os: OsFamily, steps: &[String]) -> LabResult<Vec<String>> {
    if steps.len() > MAX_STEPS {
        return Err(LabError::invalid(
            format!(
                "{} guided steps is too many (the limit is {MAX_STEPS})",
                steps.len()
            ),
            Some("Combine steps, or link to a longer page."),
        ));
    }
    let mut out = Vec::with_capacity(steps.len());
    for (i, s) in steps.iter().enumerate() {
        let s = s.trim();
        if s.is_empty() || s.chars().count() > MAX_STEP_LEN {
            return Err(LabError::invalid(
                format!(
                    "{} step {} must have between 1 and {MAX_STEP_LEN} characters",
                    os_label(&os),
                    i + 1
                ),
                Some("Remove empty steps, or shorten long ones."),
            ));
        }
        out.push(s.to_owned());
    }
    Ok(out)
}

/// Apply a create/update input to one OS's method (keeps the installer).
pub fn apply_input(
    current: &AgentOsMethod,
    os: &OsFamily,
    input: &AgentOsMethodInput,
) -> LabResult<AgentOsMethod> {
    apply_input_with_policy(current, *os, input, false)
}

pub(crate) fn apply_input_with_policy(
    current: &AgentOsMethod,
    os: OsFamily,
    input: &AgentOsMethodInput,
    allow_private_downloads: bool,
) -> LabResult<AgentOsMethod> {
    let prefix = crate::db::enc(&os)?;
    apply_input_checked(current, os, input, allow_private_downloads).map_err(|e| {
        let field = e.field().map(str::to_owned);
        e.on_field(&format!(
            "{prefix}.{}",
            field.as_deref().unwrap_or("method")
        ))
    })
}

/// [`apply_input`]; validation errors name the method's field (`command`, `steps`, ...).
fn apply_input_checked(
    current: &AgentOsMethod,
    os: OsFamily,
    input: &AgentOsMethodInput,
    allow_private_downloads: bool,
) -> LabResult<AgentOsMethod> {
    let mut m = current.clone();
    m.method = input.method;
    if let Some(src) = input.source {
        m.source = src;
    }
    if let Some(u) = &input.download_url {
        m.download_url.clone_from(u);
    }
    if m.source == InstallerSource::Download {
        if m.download_url.trim().is_empty() {
            m.download_url = default_method(&os).download_url;
        }
        if m.download_url.trim().is_empty() {
            return Err(LabError::invalid(
                format!("{} has no download address", os_label(&os)),
                Some("Fill in where to download the installer, or upload one instead."),
            )
            .on_field("download_url"));
        }
        m.download_url =
            validate_download_url_with_policy(os, &m.download_url, allow_private_downloads)
                .map_err(|e| e.on_field("download_url"))?;
    }
    if let Some(c) = &input.command {
        m.command.clone_from(c);
    }
    if let Some(s) = &input.steps {
        m.steps = validate_steps(os, s).map_err(|e| e.on_field("steps"))?;
    }
    if m.method == AgentMethod::Automatic {
        if m.command.trim().is_empty() {
            default_command(&os).clone_into(&mut m.command);
        }
        m.command = validate_command(os, &m.command).map_err(|e| e.on_field("command"))?;
    } else if !m.command.trim().is_empty() {
        // Kept (not used) so switching back to automatic restores it; still checked.
        m.command = validate_command(os, &m.command).map_err(|e| e.on_field("command"))?;
    }
    Ok(m)
}

// ---------- command templates ----------

/// Split a command line into words: whitespace separates, double quotes group (and are
/// removed). No escapes: Windows paths keep their backslashes.
pub fn tokenize(cmd: &str) -> LabResult<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut quoted = false;
    for c in cmd.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                in_word = true;
            }
            c if c.is_whitespace() && !quoted => {
                if in_word {
                    out.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            c => {
                cur.push(c);
                in_word = true;
            }
        }
    }
    if quoted {
        return Err(LabError::invalid(
            "The install command has an unmatched quote (\")",
            Some("Close every quote: msiexec /i \"{installer}\" ..."),
        ));
    }
    if in_word {
        out.push(cur);
    }
    if out.is_empty() {
        return Err(LabError::invalid("The install command is empty", None));
    }
    Ok(out)
}

/// The values that fill a template's placeholders.
pub struct TemplateValues<'a> {
    pub installer: &'a str,
    pub tenant: &'a str,
    pub code: &'a str,
    pub log: &'a str,
}

/// `(program, args)` with the placeholders filled in. Holds secrets: never log it as is
/// (see [`crate::secrets::redact`]).
pub fn render(template: &str, v: &TemplateValues) -> LabResult<(String, Vec<String>)> {
    let words = tokenize(template)?;
    let mut words: Vec<String> = words
        .into_iter()
        .map(|w| {
            w.replace("{installer}", v.installer)
                .replace("{tenant}", v.tenant)
                .replace("{code}", v.code)
                .replace("{log}", v.log)
        })
        .collect();
    let program = words.remove(0);
    Ok((program, words))
}

/// How a rendered command line reads in a log (quotes words with spaces).
pub fn display_command(program: &str, args: &[String]) -> String {
    std::iter::once(program)
        .chain(args.iter().map(String::as_str))
        .map(|w| {
            if w.contains(' ') {
                format!("\"{w}\"")
            } else {
                w.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------- files ----------

pub fn agent_dir(data_dir: &std::path::Path) -> PathBuf {
    data_dir.join("agent")
}

pub fn installer_dir(data_dir: &std::path::Path, profile: Uuid, os: &OsFamily) -> PathBuf {
    agent_dir(data_dir)
        .join("profiles")
        .join(profile.to_string())
        .join(os_key(os))
}

pub fn installer_path(
    data_dir: &std::path::Path,
    profile: Uuid,
    os: &OsFamily,
    file_name: &str,
) -> PathBuf {
    installer_dir(data_dir, profile, os).join(file_name)
}

pub fn logs_dir(data_dir: &std::path::Path, machine: Uuid) -> PathBuf {
    agent_dir(data_dir).join("logs").join(machine.to_string())
}

pub fn logs_zip(data_dir: &std::path::Path, machine: Uuid, job: Uuid) -> PathBuf {
    logs_dir(data_dir, machine).join(format!("{job}.zip"))
}

pub fn validate_file_name(raw: &str) -> LabResult<String> {
    let n = raw.trim();
    let ok = !n.is_empty()
        && n.len() <= 128
        && !n.starts_with('.')
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
    if !ok {
        return Err(LabError::invalid(
            format!("\"{n}\" isn't a usable installer file name"),
            Some(
                "Rename the file to letters, numbers, dots, dashes and underscores only, like agentmanagersetup.msi.",
            ),
        ));
    }
    Ok(n.to_owned())
}

// ---------- profiles (SQLite) ----------

/// A stored profile. `code_sealed` is the encrypted registration code.
#[derive(Clone)]
pub struct ProfileRecord {
    pub id: Uuid,
    pub name: String,
    pub tenant: String,
    pub code_sealed: String,
    pub group: Option<String>,
    pub proxy: Option<String>,
    pub proxy_test_ip: Option<String>,
    pub methods: AgentOsMethods,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
    pub updated_by: Option<String>,
}

impl std::fmt::Debug for ProfileRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProfileRecord")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("tenant", &"<redacted>")
            .field("code_sealed", &"<redacted>")
            .finish_non_exhaustive()
    }
}

pub fn code_purpose(profile: Uuid) -> String {
    format!("agent_code:{profile}")
}

impl ProfileRecord {
    pub fn open_code(&self, sb: &SecretBox) -> LabResult<String> {
        sb.open(&code_purpose(self.id), &self.code_sealed)
            .map_err(|e| match e {
                LabError::Conflict { hint, .. } => LabError::Conflict {
                    message: format!(
                        "The registration code of profile \"{}\" can't be decrypted",
                        self.name
                    ),
                    hint: hint.map(|h| {
                        format!("{h} An admin can enter the code again on the Agent profiles page.")
                    }),
                },
                e => e,
            })
    }

    /// The API view: admins see everything but the code; members see names, methods and
    /// guided steps (not secret: members follow them), not the tenant, installer or command.
    pub fn to_api(&self, admin: bool, machines: u32) -> AgentProfile {
        let strip = |m: &AgentOsMethod| AgentOsMethod {
            method: m.method,
            source: m.source,
            download_url: String::new(),
            installer: None,
            command: String::new(),
            steps: m.steps.clone(),
        };
        AgentProfile {
            id: self.id,
            name: self.name.clone(),
            tenant: admin.then(|| self.tenant.clone()),
            code_set: !self.code_sealed.is_empty(),
            group: self.group.clone().filter(|_| admin),
            proxy: self.proxy.clone().filter(|_| admin),
            proxy_test_ip: self.proxy_test_ip.clone().filter(|_| admin),
            methods: if admin {
                self.methods.clone()
            } else {
                AgentOsMethods {
                    windows: strip(&self.methods.windows),
                    linux: strip(&self.methods.linux),
                    mac_os: strip(&self.methods.mac_os),
                }
            },
            machines,
            created_at: self.created_at,
            updated_at: self.updated_at,
            updated_by: self.updated_by.clone(),
        }
    }
}

#[derive(FromRow)]
struct ProfileRow {
    id: String,
    name: String,
    tenant: String,
    code_sealed: String,
    device_group: Option<String>,
    proxy: Option<String>,
    proxy_test_ip: Option<String>,
    methods_json: String,
    created_at: String,
    updated_at: String,
    updated_by: Option<String>,
}

impl TryFrom<ProfileRow> for ProfileRecord {
    type Error = LabError;
    fn try_from(r: ProfileRow) -> LabResult<Self> {
        Ok(Self {
            id: Uuid::from_str(&r.id).map_err(internal)?,
            name: r.name,
            tenant: r.tenant,
            code_sealed: r.code_sealed,
            group: r.device_group,
            proxy: r.proxy,
            proxy_test_ip: r.proxy_test_ip,
            methods: serde_json::from_str(&r.methods_json).map_err(internal)?,
            created_at: parse_ts(&r.created_at)?,
            updated_at: parse_ts(&r.updated_at)?,
            updated_by: r.updated_by,
        })
    }
}

fn name_taken(name: &str) -> LabError {
    LabError::invalid(
        format!("There's already an agent profile called \"{name}\""),
        Some("Pick a different name."),
    )
}

pub async fn insert_profile(db: &Db, p: &ProfileRecord) -> LabResult<()> {
    let res = sqlx::query(
        "INSERT INTO agent_profiles (id, name, tenant, code_sealed, methods_json, created_at,
                                     updated_at, updated_by, device_group, proxy, proxy_test_ip)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
    )
    .bind(p.id.to_string())
    .bind(&p.name)
    .bind(&p.tenant)
    .bind(&p.code_sealed)
    .bind(serde_json::to_string(&p.methods).map_err(internal)?)
    .bind(fmt_ts(p.created_at))
    .bind(fmt_ts(p.updated_at))
    .bind(&p.updated_by)
    .bind(&p.group)
    .bind(&p.proxy)
    .bind(&p.proxy_test_ip)
    .execute(db)
    .await;
    match res {
        Ok(_) => Ok(()),
        Err(sqlx::Error::Database(d)) if d.is_unique_violation() => Err(name_taken(&p.name)),
        Err(e) => Err(internal(e)),
    }
}

pub async fn update_profile(db: &Db, p: &ProfileRecord) -> LabResult<()> {
    let res = sqlx::query(
        "UPDATE agent_profiles SET name = ?2, tenant = ?3, code_sealed = ?4, methods_json = ?5,
                updated_at = ?6, updated_by = ?7, device_group = ?8, proxy = ?9,
                proxy_test_ip = ?10
         WHERE id = ?1",
    )
    .bind(p.id.to_string())
    .bind(&p.name)
    .bind(&p.tenant)
    .bind(&p.code_sealed)
    .bind(serde_json::to_string(&p.methods).map_err(internal)?)
    .bind(fmt_ts(p.updated_at))
    .bind(&p.updated_by)
    .bind(&p.group)
    .bind(&p.proxy)
    .bind(&p.proxy_test_ip)
    .execute(db)
    .await;
    match res {
        Ok(_) => Ok(()),
        Err(sqlx::Error::Database(d)) if d.is_unique_violation() => Err(name_taken(&p.name)),
        Err(e) => Err(internal(e)),
    }
}

/// Store a new installer for one OS without touching anything else in the profile.
pub async fn set_installer(
    db: &Db,
    profile: Uuid,
    os: &OsFamily,
    installer: lab_core::InstallerFile,
    source: InstallerSource,
) -> LabResult<ProfileRecord> {
    let mut p = require_profile(db, profile).await?;
    let m = method_for_mut(&mut p.methods, os);
    m.installer = Some(installer);
    m.source = source;
    sqlx::query("UPDATE agent_profiles SET methods_json = ?2 WHERE id = ?1")
        .bind(profile.to_string())
        .bind(serde_json::to_string(&p.methods).map_err(internal)?)
        .execute(db)
        .await
        .map_err(internal)?;
    Ok(p)
}

pub async fn list_profiles(db: &Db) -> LabResult<Vec<ProfileRecord>> {
    let rows: Vec<ProfileRow> =
        sqlx::query_as("SELECT * FROM agent_profiles ORDER BY name COLLATE NOCASE")
            .fetch_all(db)
            .await
            .map_err(internal)?;
    rows.into_iter().map(ProfileRecord::try_from).collect()
}

pub async fn get_profile(db: &Db, id: Uuid) -> LabResult<Option<ProfileRecord>> {
    let row: Option<ProfileRow> = sqlx::query_as("SELECT * FROM agent_profiles WHERE id = ?1")
        .bind(id.to_string())
        .fetch_optional(db)
        .await
        .map_err(internal)?;
    row.map(ProfileRecord::try_from).transpose()
}

pub async fn require_profile(db: &Db, id: Uuid) -> LabResult<ProfileRecord> {
    get_profile(db, id)
        .await?
        .ok_or_else(|| LabError::not_found("That agent profile"))
}

pub async fn delete_profile(db: &Db, id: Uuid) -> LabResult<()> {
    sqlx::query("UPDATE machines SET agent_profile_id = NULL WHERE agent_profile_id = ?1")
        .bind(id.to_string())
        .execute(db)
        .await
        .map_err(internal)?;
    sqlx::query("DELETE FROM agent_profiles WHERE id = ?1")
        .bind(id.to_string())
        .execute(db)
        .await
        .map_err(internal)?;
    Ok(())
}

/// Profile id → machines that use it.
pub async fn profile_usage(db: &Db) -> LabResult<std::collections::HashMap<String, u32>> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT agent_profile_id, COUNT(*) FROM machines
         WHERE agent_profile_id IS NOT NULL GROUP BY agent_profile_id",
    )
    .fetch_all(db)
    .await
    .map_err(internal)?;
    Ok(rows
        .into_iter()
        .map(|(k, n)| (k, n.max(0) as u32))
        .collect())
}

// ---------- per-machine agent details ----------

/// Record the outcome of an install/uninstall/check (already redacted).
pub async fn set_details(
    db: &Db,
    machine: Uuid,
    message: Option<&str>,
    service: Option<Option<&str>>,
) -> LabResult<()> {
    sqlx::query(
        "INSERT INTO machine_agent (machine_id, message, service, checked_at)
         VALUES (?1, ?2, ?4, ?5)
         ON CONFLICT(machine_id) DO UPDATE SET message = excluded.message,
             service = CASE WHEN ?3 THEN excluded.service ELSE machine_agent.service END,
             checked_at = excluded.checked_at",
    )
    .bind(machine.to_string())
    .bind(message)
    .bind(service.is_some())
    .bind(service.flatten())
    .bind(fmt_ts(now()))
    .execute(db)
    .await
    .map_err(internal)?;
    Ok(())
}

/// Remember (or forget) that the agent was installed to start on the next boot
/// (ONLYSTARTONBOOT=1). Cleared once the machine restarts through Testlab, or a status check
/// finds the agent (not just the Agent Manager) running.
pub async fn set_start_on_boot(db: &Db, machine: Uuid, on: bool) -> LabResult<()> {
    sqlx::query(
        "INSERT INTO machine_agent (machine_id, start_on_boot) VALUES (?1, ?2)
         ON CONFLICT(machine_id) DO UPDATE SET start_on_boot = excluded.start_on_boot",
    )
    .bind(machine.to_string())
    .bind(on)
    .execute(db)
    .await
    .map_err(internal)?;
    Ok(())
}

/// See [`set_start_on_boot`].
pub async fn start_on_boot(db: &Db, machine: Uuid) -> LabResult<bool> {
    Ok(details(db, machine).await?.start_on_boot)
}

pub async fn set_logs(db: &Db, machine: Uuid, job: Uuid, bytes: u64) -> LabResult<Option<Uuid>> {
    let old: Option<Option<String>> =
        sqlx::query_scalar("SELECT logs_job_id FROM machine_agent WHERE machine_id = ?1")
            .bind(machine.to_string())
            .fetch_optional(db)
            .await
            .map_err(internal)?;
    sqlx::query(
        "INSERT INTO machine_agent (machine_id, logs_job_id, logs_bytes, logs_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(machine_id) DO UPDATE SET logs_job_id = excluded.logs_job_id,
             logs_bytes = excluded.logs_bytes, logs_at = excluded.logs_at",
    )
    .bind(machine.to_string())
    .bind(job.to_string())
    .bind(bytes as i64)
    .bind(fmt_ts(now()))
    .execute(db)
    .await
    .map_err(internal)?;
    Ok(old.flatten().and_then(|s| Uuid::from_str(&s).ok()))
}

#[derive(FromRow, Default)]
struct DetailsRow {
    message: Option<String>,
    service: Option<String>,
    checked_at: Option<String>,
    logs_job_id: Option<String>,
    logs_bytes: Option<i64>,
    logs_at: Option<String>,
    start_on_boot: bool,
}

async fn details(db: &Db, machine: Uuid) -> LabResult<DetailsRow> {
    Ok(sqlx::query_as::<_, DetailsRow>(
        "SELECT message, service, checked_at, logs_job_id, logs_bytes, logs_at, start_on_boot
             FROM machine_agent WHERE machine_id = ?1",
    )
    .bind(machine.to_string())
    .fetch_optional(db)
    .await
    .map_err(internal)?
    .unwrap_or_default())
}

/// The newest logs zip's job id (to check a download request against).
pub async fn logs_job(db: &Db, machine: Uuid) -> LabResult<Option<Uuid>> {
    Ok(details(db, machine)
        .await?
        .logs_job_id
        .and_then(|s| Uuid::from_str(&s).ok()))
}

/// Ticked guided steps: index → (by, at).
pub async fn done_steps(
    db: &Db,
    machine: Uuid,
) -> LabResult<std::collections::HashMap<u32, (String, OffsetDateTime)>> {
    let rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT step_index, done_by, done_at FROM machine_agent_steps WHERE machine_id = ?1",
    )
    .bind(machine.to_string())
    .fetch_all(db)
    .await
    .map_err(internal)?;
    rows.into_iter()
        .map(|(i, by, at)| Ok((i as u32, (by, parse_ts(&at)?))))
        .collect()
}

pub async fn set_step(db: &Db, machine: Uuid, index: u32, done: Option<&str>) -> LabResult<()> {
    match done {
        Some(by) => {
            sqlx::query(
                "INSERT INTO machine_agent_steps (machine_id, step_index, done_by, done_at)
             VALUES (?1, ?2, ?3, ?4) ON CONFLICT DO NOTHING",
            )
            .bind(machine.to_string())
            .bind(i64::from(index))
            .bind(by)
            .bind(fmt_ts(now()))
            .execute(db)
            .await
        }
        None => {
            sqlx::query("DELETE FROM machine_agent_steps WHERE machine_id = ?1 AND step_index = ?2")
                .bind(machine.to_string())
                .bind(i64::from(index))
                .execute(db)
                .await
        }
    }
    .map_err(internal)?;
    Ok(())
}

pub async fn clear_steps(db: &Db, machine: Uuid) -> LabResult<()> {
    sqlx::query("DELETE FROM machine_agent_steps WHERE machine_id = ?1")
        .bind(machine.to_string())
        .execute(db)
        .await
        .map_err(internal)?;
    Ok(())
}

/// `GET /api/machines/{id}/agent`.
pub async fn machine_agent(db: &Db, m: &Machine) -> LabResult<MachineAgent> {
    let profile = match m.agent_profile_id {
        Some(id) => get_profile(db, id).await?,
        None => None,
    };
    let method = profile
        .as_ref()
        .map(|p| method_for(&p.methods, &m.os).clone());
    let steps = match &method {
        Some(mm) if mm.method == AgentMethod::Guided => {
            let done = done_steps(db, m.id).await?;
            mm.steps
                .iter()
                .enumerate()
                .map(|(i, text)| {
                    let d = done.get(&(i as u32));
                    GuidedStep {
                        text: text.clone(),
                        done: d.is_some(),
                        done_by: d.map(|(by, _)| by.clone()),
                        done_at: d.map(|(_, at)| *at),
                    }
                })
                .collect()
        }
        _ => vec![],
    };
    let d = details(db, m.id).await?;
    let logs = match (&d.logs_job_id, &d.logs_at) {
        (Some(j), Some(at)) => {
            let job_id = Uuid::from_str(j).map_err(internal)?;
            Some(AgentLogsInfo {
                job_id,
                size_bytes: d.logs_bytes.unwrap_or(0).max(0) as u64,
                created_at: parse_ts(at)?,
                download_url: format!("/api/machines/{}/agent/logs/{job_id}", m.id),
            })
        }
        _ => None,
    };
    Ok(MachineAgent {
        machine_id: m.id,
        os: m.os,
        state: m.agent_state,
        version: m.agent_version.clone(),
        profile_id: profile.as_ref().map(|p| p.id),
        profile_name: profile.as_ref().map(|p| p.name.clone()),
        method: method.map(|mm| mm.method).unwrap_or_default(),
        steps,
        message: d.message,
        service: d.service,
        checked_at: d.checked_at.as_deref().map(parse_ts).transpose()?,
        logs,
        starts_on_next_boot: d.start_on_boot && m.agent_state == AgentState::Installed,
        clean_has_agent: db::snapshot_agent_state(
            db,
            m.id,
            crate::services::machines::CLEAN_SNAPSHOT,
        )
        .await?
            == Some(AgentState::Installed),
    })
}

/// After going back to snapshot `snap`: restore the agent state recorded with it.
/// Snapshots taken outside Testlab leave the state alone, except the well-known
/// "clean" and "before-agent" ones, which predate the agent by definition.
pub async fn after_revert(db: &Db, machine: Uuid, snap: &str) -> LabResult<()> {
    let recorded = db::snapshot_agent_state(db, machine, snap).await?;
    let state = match recorded {
        Some(AgentState::Installing) => Some(AgentState::NotInstalled),
        Some(s) => Some(s),
        None if snap == BEFORE_AGENT_SNAPSHOT
            || snap == crate::services::machines::CLEAN_SNAPSHOT =>
        {
            Some(AgentState::NotInstalled)
        }
        None => None,
    };
    if let Some(s) = state {
        let version = (s == AgentState::NotInstalled).then_some(None);
        db::set_agent_state(db, machine, s, version).await?;
        if s == AgentState::NotInstalled {
            clear_steps(db, machine).await?;
            set_details(
                db,
                machine,
                Some(&format!(
                    "Went back to \"{snap}\": the agent isn't installed in that snapshot."
                )),
                Some(None),
            )
            .await?;
        }
    }
    Ok(())
}

/// After a restart nothing is installing any more.
pub async fn fail_interrupted_installs(db: &Db) -> LabResult<u64> {
    let res =
        sqlx::query("UPDATE machines SET agent_state = 'failed' WHERE agent_state = 'installing'")
            .execute(db)
            .await
            .map_err(internal)?;
    Ok(res.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenize_and_render() {
        let (p, a) = render(
            WINDOWS_DEFAULT_COMMAND,
            &TemplateValues {
                installer: r"C:\Windows\Temp\testlab-agent\agent setup.msi",
                tenant: "TEN",
                code: "C0DE",
                log: r"C:\Windows\Temp\testlab-agent\install.log",
            },
        )
        .unwrap();
        assert_eq!(p, "msiexec");
        assert_eq!(
            a,
            vec![
                "/i",
                r"C:\Windows\Temp\testlab-agent\agent setup.msi",
                "/qn",
                "DEVREGCODE=C0DE",
                "TENANT=TEN",
                "ALLUSERS=1",
                "/l*v",
                r"C:\Windows\Temp\testlab-agent\install.log",
            ]
        );
        assert!(
            display_command(&p, &a)
                .contains("\"C:\\Windows\\Temp\\testlab-agent\\agent setup.msi\"")
        );
        assert!(tokenize("a \"b").is_err());
        assert!(tokenize("   ").is_err());
    }

    #[test]
    fn command_validation() {
        let w = OsFamily::Windows;
        validate_command(w, WINDOWS_DEFAULT_COMMAND).unwrap();
        assert!(
            validate_command(w, "msiexec /qn").is_err(),
            "needs {{installer}}"
        );
        let e = validate_command(w, "msiexec /i {installer} {tenent}").unwrap_err();
        assert!(e.to_string().contains("{tenent}"));
        assert!(validate_command(w, "msiexec /i {installer}\nx").is_err());
        let l = OsFamily::Linux;
        validate_command(l, LINUX_DEFAULT_COMMAND).unwrap();
        validate_command(l, "dpkg -i {installer}").unwrap();
        let e = validate_command(l, "/bin/sh {installer} -t {tenant}").unwrap_err();
        assert!(e.to_string().contains("registration code"), "{e}");
        assert!(e.hint().unwrap().contains(LINUX_DEFAULT_COMMAND));
        assert!(validate_command(l, "dpkg -i {installer} && reboot").is_err());
        // The msiexec check is Windows-only, the script check Linux-only, the installer check macOS-only.
        validate_command(w, "/bin/sh {installer} -t {tenant}").unwrap();
        let m = OsFamily::MacOs;
        validate_command(m, MACOS_DEFAULT_COMMAND).unwrap();
        let e = validate_command(m, r#"sudo installer -pkg "{installer}""#).unwrap_err();
        assert!(e.to_string().contains("-target"), "{e}");
        assert!(e.hint().unwrap().contains(MACOS_DEFAULT_COMMAND));
        assert!(
            validate_command(
                m,
                r#"sudo installer -pkg "{installer}" -target / && reboot"#
            )
            .is_err()
        );
    }

    #[test]
    fn automatic_macos_gets_the_default_command() {
        let cur = default_method(&OsFamily::MacOs);
        assert_eq!(cur.method, AgentMethod::Off);
        let m = apply_input(
            &cur,
            &OsFamily::MacOs,
            &AgentOsMethodInput {
                method: AgentMethod::Automatic,
                source: None,
                download_url: None,
                command: None,
                steps: None,
            },
        )
        .unwrap();
        assert_eq!(m.command, MACOS_DEFAULT_COMMAND);
        assert_eq!(m.source, InstallerSource::Download);
        assert_eq!(m.download_url, MAC_DOWNLOAD_URL);
    }

    #[test]
    fn automatic_linux_gets_the_default_command() {
        let cur = default_method(&OsFamily::Linux);
        assert_eq!(cur.method, AgentMethod::Off);
        let m = apply_input(
            &cur,
            &OsFamily::Linux,
            &AgentOsMethodInput {
                method: AgentMethod::Automatic,
                source: None,
                download_url: None,
                command: None,
                steps: None,
            },
        )
        .unwrap();
        assert_eq!(m.command, LINUX_DEFAULT_COMMAND);
        assert_eq!(m.source, InstallerSource::Download);
        assert_eq!(m.download_url, LINUX_DOWNLOAD_URL);
    }

    #[test]
    fn credentials_and_names() {
        assert_eq!(validate_credential("code", " AbC-123 ").unwrap(), "AbC-123");
        for bad in ["", "a b", "a\"b", "x;y", "$(x)"] {
            assert!(validate_credential("code", bad).is_err(), "{bad}");
        }
        assert!(validate_file_name("agentmanagersetup.msi").is_ok());
        for bad in ["../x.msi", ".hidden", "a b.msi", "x/y"] {
            assert!(validate_file_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn defaults_follow_adr() {
        let d = default_methods();
        assert_eq!(d.windows.method, AgentMethod::Automatic);
        assert!(d.windows.command.contains("{installer}"));
        assert_eq!(d.linux.method, AgentMethod::Off);
        assert_eq!(d.mac_os.method, AgentMethod::Off);
    }
}
