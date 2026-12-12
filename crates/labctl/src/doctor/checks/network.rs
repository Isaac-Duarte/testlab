//! Controller ingress and authentication network checks: Cloudflare Access JWKS reachability and
//! `cloudflared` tunnel readiness.

use super::{fail, pass, warn};
use crate::doctor::parse;
use crate::doctor::{CheckResult, Cmd, Facts};

pub fn cloudflare(f: &Facts) -> CheckResult {
    const ID: &str = "cloudflare";
    const T: &str = "Cloudflare Access & Tunnel";

    let Some(domain) = f.cf_team_domain.as_deref() else {
        if let Some(ref err) = f.config_error {
            return warn(
                ID,
                T,
                format!(
                    "Skipped Cloudflare Access check because labd config couldn't be read ({err})."
                ),
                "Run `sudo labctl doctor` or grant read access to labd.toml",
            );
        }
        return warn(
            ID,
            T,
            "auth.cloudflare_access isn't configured in /etc/labd/labd.toml; browser sessions won't authenticate.",
            "Add [auth.cloudflare_access] (team_domain, aud, allowed_emails) to /etc/labd/labd.toml",
        );
    };

    match &f.cf_jwks {
        Some(crate::doctor::LabdProbe::Http { status: 200, body })
            if parse::has_jwks_keys(body) => {}
        Some(crate::doctor::LabdProbe::Http { status, .. }) => {
            return fail(
                ID,
                T,
                format!(
                    "Cloudflare Access JWKS at https://{domain}/cdn-cgi/access/certs answered HTTP {status} (expected 200 with signing keys)."
                ),
                "Check auth.cloudflare_access.team_domain in /etc/labd/labd.toml",
            );
        }
        Some(crate::doctor::LabdProbe::Unreachable(e)) => {
            return fail(
                ID,
                T,
                format!(
                    "Couldn't reach Cloudflare Access JWKS at https://{domain}/cdn-cgi/access/certs ({e})."
                ),
                "Check outbound HTTPS and DNS from this host, and verify team_domain in /etc/labd/labd.toml",
            );
        }
        None => {
            return warn(
                ID,
                T,
                format!("Cloudflare Access team domain {domain} wasn't probed."),
                "Re-run `labctl doctor` to verify JWKS reachability",
            );
        }
    }

    let tunnel_active = matches!(
        &f.cloudflared_service,
        Cmd::Exited { code: Some(0), stdout, .. } if stdout.trim() == "active"
    );
    if tunnel_active {
        pass(
            ID,
            T,
            format!(
                "Cloudflare Access JWKS reachable ({domain}) and cloudflared tunnel is active."
            ),
        )
    } else if f.cloudflared_bin.is_some() {
        warn(
            ID,
            T,
            format!(
                "Cloudflare Access JWKS reachable ({domain}), but cloudflared-testlab.service isn't active (expected if using Caddy or another ingress)."
            ),
            "sudo systemctl enable --now cloudflared-testlab (or ignore if using --expose caddy|none)",
        )
    } else {
        warn(
            ID,
            T,
            format!(
                "Cloudflare Access JWKS reachable ({domain}), but cloudflared isn't installed (expected if using Caddy or another ingress)."
            ),
            "Install cloudflared and run `sudo deploy/install.sh --tunnel-token-file ...` (or ignore if using --expose caddy|none)",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor::Status;
    use crate::doctor::checks::tests::{healthy, one};

    #[test]
    fn cloudflare_cases() {
        let mut f = healthy();
        f.cf_team_domain = None;
        let r = one(&f, "cloudflare");
        assert_eq!(r.status, Status::Warn);

        let mut f = healthy();
        f.cf_jwks = Some(crate::doctor::LabdProbe::Unreachable("dns failed".into()));
        let r = one(&f, "cloudflare");
        assert_eq!(r.status, Status::Fail);

        let mut f = healthy();
        f.cloudflared_service = Cmd::err(3, "inactive");
        let r = one(&f, "cloudflare");
        assert_eq!(r.status, Status::Warn);
    }
}
