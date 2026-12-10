//! Translation from a `lab-core` [`ConsoleEndpoint`] into a `guacd` [`ConnectionConfig`].
//!
//! VNC, RDP, and SSH are mapped to their `guacd` protocol plugin parameters. Protocols that
//! do not flow through `guacd` (SPICE and WebRTC) are rejected upfront with
//! [`GuacError::Unsupported`] and an actionable hint.

use lab_core::{ConsoleEndpoint, ConsoleProtocol};

use crate::error::{GuacError, GuacResult};
use crate::handshake::ConnectionConfig;

/// Shown when a machine's only display is SPICE: the official guacd image (1.6.0) is built
/// without the SPICE plugin.
pub const SPICE_HINT: &str = "This machine's display uses SPICE; switch it to VNC.";
pub const WEBRTC_HINT: &str = "This machine streams its desktop directly; open it from its page.";

/// Whether guacd (as deployed) can show this kind of console.
pub fn supported(protocol: ConsoleProtocol) -> bool {
    matches!(
        protocol,
        ConsoleProtocol::Vnc | ConsoleProtocol::Rdp | ConsoleProtocol::Ssh
    )
}

/// The guacd connection for `ep` (interactive).
pub fn connection_config(ep: &ConsoleEndpoint) -> GuacResult<ConnectionConfig> {
    connection_config_with_options(ep, false)
}

/// The guacd connection for `ep`, optionally in read-only watch mode (`read-only=true`).
pub fn connection_config_with_options(
    ep: &ConsoleEndpoint,
    read_only: bool,
) -> GuacResult<ConnectionConfig> {
    let base = |proto: &str| {
        ConnectionConfig::new(proto)
            .set("hostname", ep.host.clone())
            .set("port", ep.port.to_string())
    };
    let with_creds = |mut c: ConnectionConfig| {
        if let Some(u) = &ep.username {
            c = c.set("username", u.clone());
        }
        if let Some(p) = &ep.password {
            c = c.set("password", p.clone());
        }
        c
    };
    let cfg = match ep.protocol {
        ConsoleProtocol::Vnc => {
            let mut c = base("vnc");
            if let Some(p) = &ep.password {
                c = c.set("password", p.clone());
            }
            c
        }
        ConsoleProtocol::Rdp => with_creds(base("rdp"))
            .set("ignore-cert", "true")
            .set("security", "any")
            .set("resize-method", "display-update")
            .set("enable-drive", "false"),
        ConsoleProtocol::Ssh => with_creds(base("ssh")),
        ConsoleProtocol::Spice => {
            return Err(GuacError::Unsupported {
                what: "SPICE",
                hint: SPICE_HINT,
            });
        }
        ConsoleProtocol::Webrtc => {
            return Err(GuacError::Unsupported {
                what: "WebRTC",
                hint: WEBRTC_HINT,
            });
        }
    };
    Ok(cfg.read_only(read_only))
}

/// Build a `guacd` config that joins an active `guacd` session by its connection id.
pub fn join_config(connection_id: impl Into<String>, read_only: bool) -> ConnectionConfig {
    ConnectionConfig::join(connection_id, read_only)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lab_core::ConsoleScope;

    fn ep(protocol: ConsoleProtocol, user: Option<&str>, pass: Option<&str>) -> ConsoleEndpoint {
        ConsoleEndpoint {
            protocol,
            scope: ConsoleScope::HostLoopback,
            host: "10.0.0.5".into(),
            port: 4000,
            username: user.map(Into::into),
            password: pass.map(Into::into),
        }
    }

    fn params(c: &ConnectionConfig) -> Vec<(&str, &str)> {
        c.params
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect()
    }

    #[test]
    fn vnc() {
        let c = connection_config(&ep(ConsoleProtocol::Vnc, Some("ignored"), Some("pw"))).unwrap();
        assert_eq!(c.protocol, "vnc");
        assert_eq!(
            params(&c),
            [
                ("hostname", "10.0.0.5"),
                ("password", "pw"),
                ("port", "4000")
            ]
        );
        let c = connection_config(&ep(ConsoleProtocol::Vnc, None, None)).unwrap();
        assert_eq!(params(&c), [("hostname", "10.0.0.5"), ("port", "4000")]);
    }

    #[test]
    fn rdp() {
        let c = connection_config(&ep(ConsoleProtocol::Rdp, Some("lab"), Some("pw"))).unwrap();
        assert_eq!(c.protocol, "rdp");
        assert_eq!(
            params(&c),
            [
                ("enable-drive", "false"),
                ("hostname", "10.0.0.5"),
                ("ignore-cert", "true"),
                ("password", "pw"),
                ("port", "4000"),
                ("resize-method", "display-update"),
                ("security", "any"),
                ("username", "lab"),
            ]
        );
    }

    #[test]
    fn ssh() {
        let c = connection_config(&ep(ConsoleProtocol::Ssh, Some("root"), None)).unwrap();
        assert_eq!(c.protocol, "ssh");
        assert_eq!(
            params(&c),
            [
                ("hostname", "10.0.0.5"),
                ("port", "4000"),
                ("username", "root")
            ]
        );
    }

    #[test]
    fn spice_and_webrtc_are_unsupported() {
        let e = connection_config(&ep(ConsoleProtocol::Spice, None, None)).unwrap_err();
        assert_eq!(e.hint(), SPICE_HINT);
        assert_eq!(
            e.to_string(),
            "SPICE consoles can't be shown in the browser"
        );
        assert!(connection_config(&ep(ConsoleProtocol::Webrtc, None, None)).is_err());
        assert!(!supported(ConsoleProtocol::Spice));
        assert!(supported(ConsoleProtocol::Vnc));
    }

    #[test]
    fn read_only_and_join_configs() {
        let vnc = connection_config_with_options(&ep(ConsoleProtocol::Vnc, None, Some("pw")), true)
            .unwrap();
        assert_eq!(
            params(&vnc),
            [
                ("hostname", "10.0.0.5"),
                ("password", "pw"),
                ("port", "4000"),
                ("read-only", "true"),
            ]
        );
        let rdp = connection_config_with_options(
            &ep(ConsoleProtocol::Rdp, Some("lab"), Some("pw")),
            true,
        )
        .unwrap();
        assert_eq!(
            rdp.params.get("read-only").map(String::as_str),
            Some("true")
        );

        let j = join_config("$abc-123", true);
        assert!(j.is_join());
        assert_eq!(j.protocol, "$abc-123");
        assert_eq!(params(&j), [("read-only", "true")]);
    }
}
