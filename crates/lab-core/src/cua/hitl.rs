//! Human-in-the-loop (HITL) takeover/approval gates and vault-backed secret typing contracts.

use time::OffsetDateTime;
use uuid::Uuid;

api_type! {
    /// Lifecycle state of a human-in-the-loop (HITL) takeover or approval gate.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum HitlStatus {
        /// Waiting for a human operator to take over or resolve via the web UI.
        #[default]
        Pending,
        /// Approved or resolved by a human operator; agent input may resume.
        Approved,
        /// Explicitly denied by a human operator.
        Denied,
        /// Timed out or cancelled before a human resolved it.
        Expired,
    }

    /// `POST /api/machines/{id}/hitl`: pause agent input and request human takeover or approval.
    pub struct HitlRequest {
        /// Why human assistance or approval is needed (e.g. `"2FA prompt"`, `"CAPTCHA"`).
        pub reason: String,
        /// Optional concise summary of the gated action awaiting human approval.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub action_summary: Option<String>,
    }

    /// Stateful pollable HITL takeover / approval record.
    ///
    /// Per ADR-0006, `console_url` is strictly a human web UI deep-link (`/machines/{id}`),
    /// never a Bearer-usable console stream URL.
    pub struct HitlApproval {
        /// Unique approval identifier used for stateless polling.
        pub id: Uuid,
        /// Target machine identifier.
        pub machine_id: Uuid,
        /// Current lifecycle state (`pending`, `approved`, `denied`, `expired`).
        pub status: HitlStatus,
        /// Human-readable reason supplied when the gate was opened.
        pub reason: String,
        /// Human web UI deep-link (e.g. `/machines/{id}`); requires human session auth.
        pub console_url: String,
        /// When this HITL request was created (RFC 3339).
        #[ts(type = "string")]
        #[schema(value_type = String)]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        /// When a human resolved (or the server expired) this gate (RFC 3339).
        #[ts(type = "string | null")]
        #[schema(value_type = Option<String>)]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub resolved_at: Option<OffsetDateTime>,
        /// Login of the human operator who resolved this gate, if resolved by a person.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub resolved_by: Option<String>,
    }

    /// `POST /api/machines/{id}/type-secret`: inject an admin-managed vault/pack secret into a
    /// running guest without exposing plaintext to the caller, audit logs, or `.guac` recordings.
    pub struct GuestTypeSecretRequest {
        /// Logical secret reference (e.g. `pack:<slug>/<key>` or `runbook:<slug>/<key>`).
        pub secret_ref: String,
        /// Press `Enter` after injecting the secret (default `false`).
        #[serde(default)]
        #[ts(as = "Option<bool>", optional)]
        pub submit_enter: bool,
        /// Optional intent narrative recorded in trajectory logs (never contains secret plaintext).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub intent: Option<String>,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hitl_and_type_secret_serde_round_trip() {
        let approval = HitlApproval {
            id: Uuid::nil(),
            machine_id: Uuid::nil(),
            status: HitlStatus::Pending,
            reason: "MFA challenge".into(),
            console_url: "/machines/00000000-0000-0000-0000-000000000000".into(),
            created_at: OffsetDateTime::UNIX_EPOCH,
            resolved_at: None,
            resolved_by: None,
        };
        let json = serde_json::to_string(&approval).unwrap();
        let back: HitlApproval = serde_json::from_str(&json).unwrap();
        assert_eq!(back, approval);

        let secret_req: GuestTypeSecretRequest =
            serde_json::from_str(r#"{"secret_ref":"pack:app/password"}"#).unwrap();
        assert!(!secret_req.submit_enter);
        assert!(secret_req.intent.is_none());
    }
}
