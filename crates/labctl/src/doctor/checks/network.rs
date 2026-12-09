//! Networking readiness checks: libvirt default NAT network, Docker `DOCKER-USER` forwarding
//! rules for `virbr0`, and Tailscale tailnet connectivity.

use super::{fail, pass, warn};
use crate::doctor::parse::{self, Distro};
use crate::doctor::{CheckResult, Cmd, Facts};

pub fn libvirt_network(f: &Facts, libvirt_ok: bool) -> CheckResult {
    const ID: &str = "libvirt-network";
    const T: &str = "Default VM network";
    let virsh = "sudo virsh -c qemu:///system";
    if let Some(out) = f.virsh_net_info.success() {
        return match parse::virsh_net_info(out) {
            Some(n) if n.active && n.autostart => pass(
                ID,
                T,
                format!(
                    "The 'default' NAT network is active and starts at boot (bridge {}).",
                    n.bridge.as_deref().unwrap_or("virbr0")
                ),
            ),
            Some(n) if !n.active => fail(
                ID,
                T,
                "The 'default' network isn't running, so new VMs would have no network.",
                if n.autostart {
                    format!("{virsh} net-start default")
                } else {
                    format!("{virsh} net-start default && {virsh} net-autostart default")
                },
            ),
            Some(_) => warn(
                ID,
                T,
                "The 'default' network is running but won't start again after a reboot.",
                format!("{virsh} net-autostart default"),
            ),
            None => warn(
                ID,
                T,
                "Couldn't understand the output of `virsh net-info default`.",
                format!(
                    "Run `{virsh} net-info default` and check that Active and Autostart are both yes"
                ),
            ),
        };
    }
    if !libvirt_ok {
        return warn(
            ID,
            T,
            "Skipped: libvirt isn't reachable (see the libvirt check).",
            "Fix the libvirt check, then run labctl doctor again",
        );
    }
    let text = f.virsh_net_info.text().to_ascii_lowercase();
    if text.contains("not found") || text.contains("no network with matching name") {
        fail(
            ID,
            T,
            "There's no libvirt network called 'default', so new VMs would have no network.",
            match f.distro {
                // Arch ships the definition in /etc (net-undefine deletes it; reinstalling restores it).
                Distro::Arch => format!(
                    "sudo pacman -S libvirt && sudo systemctl restart libvirtd && {virsh} net-start default && {virsh} net-autostart default"
                ),
                _ => format!(
                    "{virsh} net-define /usr/share/libvirt/networks/default.xml && {virsh} net-start default && {virsh} net-autostart default"
                ),
            },
        )
    } else {
        warn(
            ID,
            T,
            format!(
                "Couldn't check the 'default' network: {}",
                f.virsh_net_info.first_error_line()
            ),
            format!("Run `{virsh} net-info default` to see what's wrong"),
        )
    }
}

pub fn docker_forward(f: &Facts) -> CheckResult {
    const ID: &str = "docker-forward";
    const T: &str = "Docker vs VM networking";
    if f.docker_bin.is_none() {
        return pass(
            ID,
            T,
            "Docker isn't installed, so it can't block VM network traffic.",
        );
    }
    let add_rules = "sudo iptables -I DOCKER-USER -i virbr0 -j ACCEPT && sudo iptables -I DOCKER-USER -o virbr0 -j ACCEPT";
    let hook_ok = f
        .libvirt_hook
        .as_deref()
        .is_some_and(|h| h.contains("DOCKER-USER") && h.contains("virbr0"));
    let rules = f.iptables_docker_user.success();
    let rules_ok = rules.is_some_and(|r| parse::iptables_allows_iface(r, "virbr0"));
    let policy = f
        .iptables_forward
        .success()
        .and_then(|r| parse::iptables_policy(r, "FORWARD"));
    let unreadable = parse::needs_root(&f.iptables_docker_user.text())
        || matches!(f.iptables_docker_user, Cmd::NotFound);

    if rules_ok {
        let hook = if hook_ok {
            ", and the libvirt hook keeps it that way after reboots"
        } else {
            ""
        };
        return pass(
            ID,
            T,
            format!("Docker's firewall (DOCKER-USER) lets VM traffic on virbr0 through{hook}."),
        );
    }
    if policy.as_deref() == Some("ACCEPT") {
        return pass(
            ID,
            T,
            "The firewall's FORWARD policy is ACCEPT, so Docker isn't blocking VM traffic.",
        );
    }
    if hook_ok {
        if rules.is_some() {
            // Readable, hook present, rules missing: the network started before the hook existed.
            return warn(
                ID,
                T,
                "The libvirt hook is installed, but its DOCKER-USER rules aren't loaded yet, so VMs may have no internet.",
                add_rules,
            );
        }
        return pass(
            ID,
            T,
            "The libvirt hook (/etc/libvirt/hooks/network) lets VM traffic through Docker's firewall each time the network starts. Run `sudo labctl doctor` to verify the live rules.",
        );
    }
    if unreadable {
        return warn(
            ID,
            T,
            "Docker is installed and its firewall can silently block VM internet access, but checking the rules needs root.",
            "Run `sudo labctl doctor` for this check",
        );
    }
    fail(
        ID,
        T,
        "Docker's firewall drops forwarded traffic, so VMs get an IP address but no internet.",
        format!(
            "{add_rules}; to keep them across reboots and Docker restarts, run deploy/install.sh (it installs testlab-docker-user.service)"
        ),
    )
}

pub fn tailscale(f: &Facts) -> CheckResult {
    const ID: &str = "tailscale";
    const T: &str = "Tailscale";
    let c = &f.tailscale_status;
    let up = "sudo tailscale up";
    match c {
        Cmd::NotFound => fail(
            ID,
            T,
            "Tailscale isn't installed. The portal is reached over it, and labd uses it to identify users.",
            match f.distro {
                Distro::Arch => {
                    "sudo pacman -S --needed tailscale && sudo systemctl enable --now tailscaled && sudo tailscale up"
                        .to_owned()
                }
                _ => "curl -fsSL https://tailscale.com/install.sh | sh && sudo tailscale up"
                    .to_owned(),
            },
        ),
        Cmd::TimedOut => fail(
            ID,
            T,
            "`tailscale status` didn't answer within 5 seconds.",
            "sudo systemctl restart tailscaled",
        ),
        Cmd::SpawnError(e) => fail(
            ID,
            T,
            format!("Couldn't run tailscale: {e}."),
            "sudo systemctl enable --now tailscaled",
        ),
        Cmd::Exited { stdout, .. } => {
            // `tailscale status --json` prints JSON even when it exits non-zero.
            let Some(st) = parse::tailscale_status(stdout) else {
                let text = c.text().to_ascii_lowercase();
                return if text.contains("failed to connect")
                    || text.contains("doesn't appear to be running")
                    || text.contains("connection refused")
                {
                    fail(
                        ID,
                        T,
                        "tailscaled (the Tailscale service) isn't running.",
                        "sudo systemctl enable --now tailscaled",
                    )
                } else {
                    fail(
                        ID,
                        T,
                        format!("`tailscale status` failed: {}", c.first_error_line()),
                        "sudo systemctl restart tailscaled",
                    )
                };
            };
            match st.backend_state.as_str() {
                "Running" => {
                    let host = st
                        .self_node
                        .as_ref()
                        .map(|s| s.host_name.as_str())
                        .filter(|h| !h.is_empty())
                        .unwrap_or("this host");
                    let ip = st
                        .ips
                        .iter()
                        .flatten()
                        .next()
                        .map(|ip| format!(" ({ip})"))
                        .unwrap_or_default();
                    if f.tailscale_socket_present {
                        pass(
                            ID,
                            T,
                            format!(
                                "Connected to the tailnet as {host}{ip}; labd can identify users via {}.",
                                f.tailscale_socket.display()
                            ),
                        )
                    } else {
                        warn(
                            ID,
                            T,
                            format!(
                                "Tailscale is connected, but its LocalAPI socket {} is missing, so labd can't tell who is calling.",
                                f.tailscale_socket.display()
                            ),
                            "If tailscaled uses another socket, set tailscale_socket in /etc/labd/labd.toml; otherwise sudo systemctl restart tailscaled",
                        )
                    }
                }
                "NeedsLogin" => fail(ID, T, "This host isn't logged in to Tailscale.", up),
                "NeedsMachineAuth" => fail(
                    ID,
                    T,
                    "This host is waiting for an admin to approve it on the tailnet.",
                    "Approve it in the Tailscale admin console (Machines page)",
                ),
                "Stopped" => fail(ID, T, "Tailscale is installed but switched off.", up),
                other => warn(ID, T, format!("Tailscale is in state '{other}'."), up),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor::Status;
    use crate::doctor::checks::tests::{healthy, one};

    #[test]
    fn network_states() {
        let mut f = healthy();
        f.virsh_net_info = Cmd::ok("Name: default\nActive: no\nAutostart: no\n");
        let r = one(&f, "libvirt-network");
        assert_eq!(r.status, Status::Fail);
        assert!(r.fix.as_deref().unwrap().contains("net-start default"));
        assert!(r.fix.as_deref().unwrap().contains("net-autostart default"));
        f.virsh_net_info = Cmd::ok("Name: default\nActive: yes\nAutostart: no\n");
        let r = one(&f, "libvirt-network");
        assert_eq!(r.status, Status::Warn);
        assert_eq!(
            r.fix.as_deref(),
            Some("sudo virsh -c qemu:///system net-autostart default")
        );
        f.virsh_net_info = Cmd::err(
            1,
            "error: failed to get network 'default'\nerror: Network not found: no network with matching name 'default'",
        );
        let r = one(&f, "libvirt-network");
        assert_eq!(r.status, Status::Fail);
        assert!(
            r.fix
                .as_deref()
                .unwrap()
                .starts_with("sudo pacman -S libvirt")
        );
        f.distro = Distro::Debian;
        let r = one(&f, "libvirt-network");
        assert!(
            r.fix
                .as_deref()
                .unwrap()
                .contains("net-define /usr/share/libvirt/networks/default.xml")
        );
    }

    #[test]
    fn docker_forward_cases() {
        let root = Cmd::err(
            4,
            "iptables v1.8.13 (nf_tables): Could not fetch rule set generation id: Permission denied (you must be root)",
        );
        // Not root, hook installed → pass (unverified).
        let mut f = healthy();
        f.iptables_docker_user = root.clone();
        f.iptables_forward = root.clone();
        let r = one(&f, "docker-forward");
        assert_eq!(r.status, Status::Pass);
        assert!(r.detail.contains("sudo labctl doctor"));
        // Not root, no hook → warn: rerun with sudo.
        f.libvirt_hook = None;
        let r = one(&f, "docker-forward");
        assert_eq!(r.status, Status::Warn);
        assert_eq!(
            r.fix.as_deref(),
            Some("Run `sudo labctl doctor` for this check")
        );
        // Root, no hook, no rules, FORWARD DROP → fail.
        f.iptables_docker_user = Cmd::ok("-N DOCKER-USER\n-A DOCKER-USER -j RETURN\n");
        f.iptables_forward = Cmd::ok("-P FORWARD DROP\n");
        let r = one(&f, "docker-forward");
        assert_eq!(r.status, Status::Fail);
        assert!(r.fix.as_deref().unwrap().contains("-i virbr0 -j ACCEPT"));
        // Root, hook present but rules not loaded → warn.
        f.libvirt_hook = healthy().libvirt_hook;
        assert_eq!(one(&f, "docker-forward").status, Status::Warn);
        // FORWARD ACCEPT → nothing blocks.
        f.iptables_forward = Cmd::ok("-P FORWARD ACCEPT\n");
        assert_eq!(one(&f, "docker-forward").status, Status::Pass);
        // No docker at all → pass.
        let mut f = healthy();
        f.docker_bin = None;
        f.libvirt_hook = None;
        assert_eq!(one(&f, "docker-forward").status, Status::Pass);
    }

    #[test]
    fn tailscale_cases() {
        let mut f = healthy();
        f.tailscale_status = Cmd::Exited {
            code: Some(1),
            stdout: r#"{"BackendState":"NeedsLogin","TailscaleIPs":null,"Self":null}"#.into(),
            stderr: String::new(),
        };
        let r = one(&f, "tailscale");
        assert_eq!(r.status, Status::Fail);
        assert_eq!(r.fix.as_deref(), Some("sudo tailscale up"));
        f.tailscale_status = Cmd::err(
            1,
            "failed to connect to local tailscaled; it doesn't appear to be running",
        );
        assert_eq!(
            one(&f, "tailscale").fix.as_deref(),
            Some("sudo systemctl enable --now tailscaled")
        );
        let mut f = healthy();
        f.tailscale_socket_present = false;
        assert_eq!(one(&f, "tailscale").status, Status::Warn);
    }
}
