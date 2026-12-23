//! Console endpoint selection, guest credential injection, and request validation.

use lab_core::{
    ConsoleEndpoint, ConsoleProtocol, LabError, LabResult, Machine, OpenConsoleRequest, OsFamily,
};
use lab_guac::GuacError;

pub(super) fn label(p: ConsoleProtocol) -> &'static str {
    match p {
        ConsoleProtocol::Vnc => "VNC",
        ConsoleProtocol::Spice => "SPICE",
        ConsoleProtocol::Rdp => "RDP",
        ConsoleProtocol::Ssh => "SSH",
        ConsoleProtocol::Webrtc => "WebRTC",
    }
}

fn has_rdp_credentials(ep: &ConsoleEndpoint) -> bool {
    ep.username.as_deref().is_some_and(|u| !u.is_empty())
        && ep.password.as_deref().is_some_and(|p| !p.is_empty())
}

/// Pick the console to open.
///
/// Requested protocol: that one, if the machine has it. Otherwise:
/// - When `read_only` is true (watching live without joining an existing session), prefers
///   VNC first even on Windows so watching an AI/MCP run never kicks the active local console
///   session off into an RDP session.
/// - Otherwise Windows prefers RDP when the guest has an IP (an RDP endpoint exists) and RDP
///   credentials are configured, then VNC; everything else gets its graphical display (VNC,
///   then SPICE), with SSH as the last resort for headless Linux. SPICE can't go through
///   guacd 1.6, hence the hint.
pub fn pick_endpoint(
    m: &Machine,
    endpoints: &[ConsoleEndpoint],
    requested: Option<ConsoleProtocol>,
    read_only: bool,
) -> LabResult<ConsoleEndpoint> {
    let find = |p: ConsoleProtocol| endpoints.iter().find(|e| e.protocol == p);
    let picked = if let Some(p) = requested {
        find(p).ok_or_else(|| {
            let available: Vec<_> = endpoints
                .iter()
                .filter(|e| lab_guac::supported(e.protocol))
                .map(|e| label(e.protocol))
                .collect();
            let hint = if available.is_empty() {
                "Wait until it has finished starting, then try again.".to_owned()
            } else {
                format!("Open it with {} instead.", available.join(" or "))
            };
            LabError::Conflict {
                message: format!("{} has no {} console right now", m.name, label(p)),
                hint: Some(hint),
            }
        })?
    } else if read_only {
        let rdp = endpoints
            .iter()
            .find(|e| e.protocol == ConsoleProtocol::Rdp && has_rdp_credentials(e));
        find(ConsoleProtocol::Vnc)
            .or_else(|| find(ConsoleProtocol::Spice))
            .or(rdp)
            .or_else(|| find(ConsoleProtocol::Ssh))
            .ok_or_else(|| {
                LabError::conflict(
                    format!("{} has no console that can be shown right now", m.name),
                    Some("Wait until it has finished starting, then try again."),
                )
            })?
    } else {
        let rdp = endpoints
            .iter()
            .find(|e| e.protocol == ConsoleProtocol::Rdp && has_rdp_credentials(e));
        let order: &[ConsoleProtocol] = match m.os {
            OsFamily::Linux => &[
                ConsoleProtocol::Vnc,
                ConsoleProtocol::Spice,
                ConsoleProtocol::Ssh,
            ],
            OsFamily::Windows | OsFamily::MacOs => &[ConsoleProtocol::Vnc, ConsoleProtocol::Spice],
        };
        let rdp = rdp.filter(|_| m.os == OsFamily::Windows);
        rdp.or_else(|| order.iter().find_map(|p| find(*p)))
            .ok_or_else(|| {
                LabError::conflict(
                    format!("{} has no console that can be shown right now", m.name),
                    Some("Wait until it has finished starting, then try again."),
                )
            })?
    };
    // Rejects what guacd can't show (SPICE, WebRTC), with a specific hint.
    if let Err(e @ GuacError::Unsupported { .. }) =
        lab_guac::connection_config_with_options(picked, read_only)
    {
        return Err(LabError::unsupported_with_hint(e.to_string(), e.hint()));
    }
    Ok(picked.clone())
}

/// Fill in the guest's account on RDP/SSH endpoints that don't carry credentials yet.
pub fn add_guest_credentials(endpoints: &mut [ConsoleEndpoint], username: &str, password: &str) {
    for ep in endpoints.iter_mut().filter(|e| {
        matches!(e.protocol, ConsoleProtocol::Rdp | ConsoleProtocol::Ssh) && e.username.is_none()
    }) {
        ep.username = Some(username.to_owned());
        ep.password = Some(password.to_owned());
    }
}

pub(super) fn validate(req: &OpenConsoleRequest) -> LabResult<()> {
    if !(1..=8192).contains(&req.width) || !(1..=8192).contains(&req.height) {
        return Err(LabError::invalid(
            "The console size must be between 1 and 8192 pixels each way",
            Some("Send the browser window's size in device pixels."),
        ));
    }
    if !(48..=480).contains(&req.dpi) {
        return Err(LabError::invalid(
            "The console DPI must be between 48 and 480",
            Some("Send 96 for a normal screen (multiply by devicePixelRatio for HiDPI)."),
        ));
    }
    if let Some(tz) = &req.timezone
        && (tz.is_empty()
            || tz.len() > 64
            || !tz
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "/_+-".contains(c)))
    {
        return Err(LabError::invalid(
            format!("\"{tz}\" isn't a time zone"),
            Some("Send an IANA zone such as Europe/Berlin, or leave it out."),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use lab_core::{ConsoleScope, MachineState, ProviderKind, Resources};
    use uuid::Uuid;

    fn machine(os: OsFamily) -> Machine {
        Machine {
            id: Uuid::new_v4(),
            name: "m".into(),
            owner_id: Uuid::new_v4(),
            owner_login: "alice@example.com".into(),
            os,
            os_variant: "x".into(),
            provider: ProviderKind::Libvirt,
            node_id: "local".into(),
            node_name: "Local host".into(),
            backend_ref: "tl-x".into(),
            state: MachineState::Running,
            resources: Resources {
                vcpus: 1,
                memory_mib: 1024,
                disk_gib: 8,
            },
            packs: Vec::new(),
            ip_address: None,
            notes: String::new(),
            shared: false,
            imported: false,
            created_at: db::now(),
            expires_at: None,
            keep_running: false,
            last_activity_at: None,
            idle_stop_at: None,
            idle_stopped_hours: None,
            state_changed_at: db::now(),
            disk_used_gib: None,
            archive: None,
            network_condition: lab_core::NetworkCondition::default(),
            network_error: None,
            stats: None,
            active_consoles: Vec::new(),
            forked_from_machine_id: None,
            forked_from_machine_name: None,
            forked_from_snapshot: None,
            iso_boot: false,
            attached_media: Vec::new(),
            hardware: None,
            thermal: None,
            battery: None,
            wifi: None,
            visibility: lab_core::MachineVisibility::Private,
            group_id: None,
            group_name: None,
            tags: Vec::new(),
            shares: Vec::new(),
            can_control: true,
        }
    }

    fn ep(protocol: ConsoleProtocol, creds: bool) -> ConsoleEndpoint {
        ConsoleEndpoint {
            protocol,
            scope: match protocol {
                ConsoleProtocol::Rdp | ConsoleProtocol::Ssh => ConsoleScope::GuestNetwork,
                _ => ConsoleScope::HostLoopback,
            },
            host: "127.0.0.1".into(),
            port: 1,
            username: creds.then(|| "lab".into()),
            password: creds.then(|| "pw".into()),
        }
    }

    fn pick(
        os: OsFamily,
        eps: &[ConsoleEndpoint],
        req: Option<ConsoleProtocol>,
    ) -> ConsoleProtocol {
        match pick_endpoint(&machine(os), eps, req, false) {
            Ok(e) => e.protocol,
            Err(e) => panic!("{e:?}"),
        }
    }

    use ConsoleProtocol::*;

    #[test]
    fn windows_prefers_rdp_only_with_credentials() {
        let w = OsFamily::Windows;
        assert_eq!(pick(w, &[ep(Vnc, false), ep(Rdp, true)], None), Rdp);
        assert_eq!(pick(w, &[ep(Vnc, false), ep(Rdp, false)], None), Vnc);
        assert_eq!(pick(w, &[ep(Vnc, false)], None), Vnc);
        // Asked for explicitly: allowed even without stored credentials.
        assert_eq!(pick(w, &[ep(Vnc, false), ep(Rdp, false)], Some(Rdp)), Rdp);
        // Read-only watch prefers VNC over RDP even on Windows so watching AI/MCP runs doesn't
        // hijack the active desktop session.
        assert_eq!(
            pick_endpoint(&machine(w), &[ep(Vnc, false), ep(Rdp, true)], None, true)
                .unwrap()
                .protocol,
            Vnc
        );
    }

    #[test]
    fn linux_and_macos_get_the_display() {
        let l = OsFamily::Linux;
        assert_eq!(pick(l, &[ep(Ssh, false), ep(Vnc, false)], None), Vnc);
        assert_eq!(pick(l, &[ep(Ssh, false), ep(Vnc, false)], Some(Ssh)), Ssh);
        assert_eq!(pick(l, &[ep(Ssh, false)], None), Ssh, "headless server");
        assert_eq!(
            pick(OsFamily::MacOs, &[ep(Spice, false), ep(Vnc, false)], None),
            Vnc
        );
        // RDP credentials don't matter for non-Windows machines.
        assert_eq!(pick(l, &[ep(Rdp, true), ep(Vnc, false)], None), Vnc);
    }

    #[test]
    fn spice_only_is_unsupported_with_hint() {
        match pick_endpoint(&machine(OsFamily::Linux), &[ep(Spice, false)], None, false) {
            Err(LabError::Unsupported { action, hint }) => {
                assert_eq!(hint.as_deref(), Some(lab_guac::SPICE_HINT));
                assert!(action.contains("SPICE"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn missing_console_is_a_conflict_with_alternatives() {
        match pick_endpoint(
            &machine(OsFamily::Linux),
            &[ep(Vnc, false)],
            Some(Ssh),
            false,
        ) {
            Err(LabError::Conflict { hint, .. }) => {
                assert_eq!(hint.as_deref(), Some("Open it with VNC instead."));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            pick_endpoint(&machine(OsFamily::Linux), &[], None, false),
            Err(LabError::Conflict { .. })
        ));
    }
}
