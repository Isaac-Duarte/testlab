//! Tart CLI JSON schema parsers, VNC URL parser, Apple Virtualization.framework error
//! classifiers, and snapshot clone naming helpers.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use lab_core::MachineState;
use serde::{Deserialize, Deserializer};

use crate::RpcError;

/// Separator used for offline APFS copy-on-write snapshot clone VM names (`<vm>--snap--<name>`).
pub const SNAP_SEPARATOR: &str = "--snap--";

/// Build the backing Tart VM name for a snapshot clone.
pub fn snap_vm_name(backend_ref: &str, snap_name: &str) -> String {
    format!("{backend_ref}{SNAP_SEPARATOR}{snap_name}")
}

/// Whether a Tart VM name is an internal Testlab APFS snapshot clone (excluded from `list()`).
pub fn is_snapshot_clone(vm_name: &str) -> bool {
    vm_name.contains(SNAP_SEPARATOR)
}

/// Deserialize Tart's `Size` field, which is a JSON number in `tart list --format json`
/// and a decimal string (`"19.000"`) in `tart get --format json` (Tart #1241).
fn deserialize_flexible_size_gb<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum NumOrStr {
        Float(f64),
        Int(u64),
        Str(String),
    }

    let opt = Option::<NumOrStr>::deserialize(deserializer)?;
    match opt {
        None => Ok(None),
        Some(NumOrStr::Float(f)) if f.is_finite() && f >= 0.0 => Ok(Some(f)),
        Some(NumOrStr::Float(f)) => Err(serde::de::Error::custom(format!("invalid size_gb: {f}"))),
        Some(NumOrStr::Int(i)) => Ok(Some(i as f64)),
        Some(NumOrStr::Str(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                let parsed = trimmed.parse::<f64>().map_err(serde::de::Error::custom)?;
                if parsed.is_finite() && parsed >= 0.0 {
                    Ok(Some(parsed))
                } else {
                    Err(serde::de::Error::custom(format!(
                        "invalid size_gb: {trimmed:?}"
                    )))
                }
            }
        }
    }
}

/// One row from `tart list --format json`.
#[derive(Debug, Clone, Deserialize)]
pub struct TartListEntry {
    #[serde(rename = "Source", default)]
    pub source: String,
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "Disk", default)]
    pub disk_gb: u64,
    #[serde(
        rename = "Size",
        default,
        deserialize_with = "deserialize_flexible_size_gb"
    )]
    pub size_gb: Option<f64>,
    #[serde(rename = "State", default)]
    pub state: String,
    #[serde(rename = "Running", default)]
    pub running: bool,
}

/// Output of `tart get <name> --format json`.
#[derive(Debug, Clone, Deserialize)]
pub struct TartGetInfo {
    #[serde(rename = "CPU", default)]
    pub cpu: u32,
    #[serde(rename = "Memory", default)]
    pub memory_mib: u64,
    #[serde(rename = "Disk", default)]
    pub disk_gb: u64,
    #[serde(
        rename = "Size",
        default,
        deserialize_with = "deserialize_flexible_size_gb"
    )]
    pub size_gb: Option<f64>,
    #[serde(rename = "Display", default)]
    pub display: String,
    #[serde(rename = "Running", default)]
    pub running: bool,
    #[serde(rename = "State", default)]
    pub state: String,
    #[serde(rename = "OS", default)]
    pub os: String,
}

/// Parse the VNC listener URL printed by `tart run --no-graphics --vnc[-experimental]`:
/// `VNC server is running at vnc://:<passphrase>@127.0.0.1:<port>`.
///
/// Returns `Some((loopback_addr, passphrase))`. Callers must never log the passphrase.
pub(super) fn parse_vnc_url_addr(line: &str) -> Option<(SocketAddr, String)> {
    let idx = line.find("vnc://")?;
    let rest = &line[idx + "vnc://".len()..];
    let url_tok = rest.split_whitespace().next()?;
    let (creds, host_port) = url_tok.rsplit_once('@')?;
    let password = creds.split_once(':').map_or(creds, |(_, pw)| pw);
    let (host, port_str) = host_port.rsplit_once(':')?;
    let ip = match host {
        "127.0.0.1" | "localhost" => IpAddr::V4(Ipv4Addr::LOCALHOST),
        "::1" | "[::1]" => IpAddr::V6(Ipv6Addr::LOCALHOST),
        _ => return None,
    };
    let port = port_str.trim_end_matches('/').parse::<u16>().ok()?;
    if port == 0 {
        return None;
    }
    Some((SocketAddr::new(ip, port), password.to_owned()))
}

/// Parse the VNC listener URL printed by `tart run --no-graphics --vnc[-experimental]`:
/// `VNC server is running at vnc://:<passphrase>@127.0.0.1:<port>`.
///
/// Returns `Some((port, passphrase))`. Callers must never log the passphrase.
pub fn parse_vnc_url_line(line: &str) -> Option<(u16, String)> {
    parse_vnc_url_addr(line).map(|(addr, pw)| (addr.port(), pw))
}

/// Whether `tart` stderr indicates a missing VM / snapshot.
pub(super) fn is_not_found_stderr(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("does not exist") || lower.contains("not found")
}

/// Detect Apple Virtualization.framework's 2-VM hard limit error in `tart run` stderr.
pub fn is_vm_limit_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("vzerrorvirtualmachinelimitexceeded")
        || lower.contains("maximum number of virtual machines")
        || (lower.contains("vzerrordomain") && lower.contains("code: 6"))
        || (lower.contains("vzerrordomain") && lower.contains("code=6"))
}

pub(super) fn map_tart_state(state: &str, running: bool) -> MachineState {
    match state.trim().to_ascii_lowercase().as_str() {
        "running" => MachineState::Running,
        "stopped" => MachineState::Stopped,
        "suspended" => MachineState::Hibernated,
        _ if running => MachineState::Running,
        _ => MachineState::Stopped,
    }
}

/// Validate that a VM name or snapshot identifier contains no path traversal, leading `-`
/// (preventing CLI flag injection into `tart`), or unsafe characters.
pub fn validate_safe_ident(value: &str, label: &str) -> Result<(), RpcError> {
    let ok = !value.is_empty()
        && value.len() <= 128
        && !value.starts_with('.')
        && !value.starts_with('-')
        && !value.contains("..")
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
    if !ok {
        return Err(RpcError::invalid(
            format!("Invalid {label}: {value:?}"),
            None,
        ));
    }
    Ok(())
}

/// Validate a user-facing VM identifier: enforces [`validate_safe_ident`] AND rejects internal
/// `--snap--` snapshot clone names so snapshot clones cannot be booted, resized, or mutated directly.
pub fn validate_vm_ident(value: &str, label: &str) -> Result<(), RpcError> {
    validate_safe_ident(value, label)?;
    if is_snapshot_clone(value) {
        return Err(RpcError::invalid(
            format!("{label} {value:?} must not contain reserved snapshot separator"),
            None,
        ));
    }
    Ok(())
}

/// Redact any `vnc://...` URLs (which embed plaintext passphrases) before debug logging.
pub(super) fn redact_vnc_urls(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(idx) = rest.find("vnc://") {
        out.push_str(&rest[..idx]);
        out.push_str("vnc://[REDACTED]");
        let after = &rest[idx + "vnc://".len()..];
        let tok_len = after.find(char::is_whitespace).unwrap_or(after.len());
        rest = &after[tok_len..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tart_list_and_get_flexible_size_schema_quirk() {
        // Tart #1241: `Size` is a JSON number in `tart list`...
        let list_json = r#"[
            {"Source":"oci","Name":"ghcr.io/cirruslabs/macos-tahoe-base:latest","Disk":50,"Size":18,"State":"stopped","Running":false},
            {"Source":"local","Name":"tl-alice-mac-1a2b","Disk":50,"Size":19,"State":"running","Running":true}
        ]"#;
        let entries: Vec<TartListEntry> = serde_json::from_str(list_json).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].size_gb, Some(19.0));
        assert!(entries[1].running);

        // ...and a decimal string in `tart get`.
        let get_json = r#"{
            "CPU": 4,
            "Memory": 8192,
            "Disk": 50,
            "Size": "19.125",
            "Display": "1440x900",
            "Running": true,
            "State": "running",
            "OS": "macos"
        }"#;
        let info: TartGetInfo = serde_json::from_str(get_json).unwrap();
        assert_eq!(info.cpu, 4);
        assert_eq!(info.memory_mib, 8192);
        assert_eq!(info.size_gb, Some(19.125));
        assert_eq!(info.os, "macos");
        // Non-finite or negative Size strings are rejected.
        assert!(serde_json::from_str::<TartGetInfo>(r#"{"Size":"NaN"}"#).is_err());
        assert!(serde_json::from_str::<TartGetInfo>(r#"{"Size":"inf"}"#).is_err());
    }

    #[test]
    fn parses_vnc_url_from_tart_run_stdout() {
        let line = "VNC server is running at vnc://:alpha-bravo-charlie-delta@127.0.0.1:59123";
        let (port, pw) = parse_vnc_url_line(line).unwrap();
        assert_eq!(port, 59123);
        assert_eq!(pw, "alpha-bravo-charlie-delta");

        // Preserves IPv6 loopback address family.
        let (v6_addr, v6_pw) = parse_vnc_url_addr("vnc://:pw@[::1]:59124").unwrap();
        assert_eq!(v6_addr, "[::1]:59124".parse::<SocketAddr>().unwrap());
        assert_eq!(v6_pw, "pw");

        assert!(parse_vnc_url_line("Waiting for VM...").is_none());
        // Reject non-loopback hosts.
        assert!(parse_vnc_url_line("vnc://:pass@192.168.1.5:5900").is_none());
    }

    #[test]
    fn recognizes_apple_vm_limit_errors() {
        assert!(is_vm_limit_error(
            "Error Domain=VZErrorDomain Code=6 \"The maximum number of virtual machines are already running.\""
        ));
        assert!(is_vm_limit_error("VZErrorVirtualMachineLimitExceeded"));
        assert!(!is_vm_limit_error("network timeout"));
    }

    #[test]
    fn snapshot_clone_naming_helpers() {
        let snap = snap_vm_name("tl-alice-mac-1234", "clean");
        assert_eq!(snap, "tl-alice-mac-1234--snap--clean");
        assert!(is_snapshot_clone(&snap));
        assert!(!is_snapshot_clone("tl-alice-mac-1234"));
    }

    #[test]
    fn maps_tart_states_including_suspended_as_hibernated() {
        assert_eq!(map_tart_state("running", true), MachineState::Running);
        assert_eq!(map_tart_state("stopped", false), MachineState::Stopped);
        assert_eq!(map_tart_state("suspended", false), MachineState::Hibernated);
        assert_eq!(
            map_tart_state("  SUSPENDED ", false),
            MachineState::Hibernated
        );
        assert_eq!(map_tart_state("", true), MachineState::Running);
        assert_eq!(map_tart_state("", false), MachineState::Stopped);
    }

    #[test]
    fn validate_safe_and_vm_ident_reject_flags_traversal_and_snapshot_clones() {
        assert!(validate_safe_ident("tl-mac-1", "VM name").is_ok());
        assert!(validate_safe_ident("-f", "VM name").is_err());
        assert!(validate_safe_ident("--help", "VM name").is_err());
        assert!(validate_safe_ident(".hidden", "VM name").is_err());
        assert!(validate_safe_ident("a..b", "VM name").is_err());
        assert!(validate_safe_ident("", "VM name").is_err());

        assert!(validate_vm_ident("tl-mac-1", "VM name").is_ok());
        assert!(validate_vm_ident("tl-mac-1--snap--clean", "VM name").is_err());
    }

    #[test]
    fn redact_vnc_urls_strips_embedded_passphrases() {
        let raw = "VNC server at vnc://:super-secret-pw@127.0.0.1:59123 ready";
        let redacted = redact_vnc_urls(raw);
        assert!(!redacted.contains("super-secret-pw"), "{redacted}");
        assert!(redacted.contains("vnc://[REDACTED]"), "{redacted}");
        assert!(redacted.ends_with(" ready"), "{redacted}");
    }
}
