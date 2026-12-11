//! Human authentication, session, invite, TOTP 2FA, and offboarding API DTOs.
//!
//! Kept in a dedicated module so auth contracts stay decoupled from core machine/node models.

use time::OffsetDateTime;
use uuid::Uuid;

use crate::model::{Role, User};

api_type! {
    /// Purpose of a single-use token stored in `user_invites`.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum InvitePurpose {
        /// Invite a new user to create a local account.
        Invite,
        /// Single-use password reset link issued by an admin or host CLI.
        PasswordReset,
    }

    /// Public auth capabilities returned by `GET /api/auth/status` (no secrets).
    pub struct AuthStatusResponse {
        /// Active human authentication modes configured on this server (e.g. `local`, `oidc`, `cloudflare_access`, `dev`).
        pub modes: Vec<String>,
        /// Whether built-in invite-only local password auth is enabled.
        pub local_enabled: bool,
        /// Whether OIDC login is configured.
        pub oidc_enabled: bool,
        /// Optional human-friendly label for the OIDC button (e.g. `"Authentik"`, `"Okta"`).
        #[serde(default)]
        #[ts(optional)]
        pub oidc_provider_name: Option<String>,
        /// Whether Cloudflare Access JWT authentication is configured.
        pub cloudflare_access_enabled: bool,
        /// `true` when zero users exist in the database and a one-time bootstrap token is required.
        pub bootstrap_required: bool,
        /// `true` when plain-HTTP LAN cookie mode is explicitly enabled.
        pub allow_insecure_lan_cookie: bool,
    }

    /// `POST /api/auth/bootstrap` — first-boot admin creation using the single-use startup token.
    pub struct BootstrapRequest {
        /// One-time bootstrap token printed at startup (delivered via `#token=...` fragment).
        pub token: String,
        /// Admin email / login address.
        pub email: String,
        /// Optional display name (defaults to email local-part).
        #[serde(default)]
        #[ts(optional)]
        pub display_name: Option<String>,
        /// Initial password (minimum 12 characters).
        pub password: String,
    }

    /// `POST /api/auth/login` — local email/password sign-in.
    pub struct LoginRequest {
        pub email: String,
        pub password: String,
    }

    /// Response of `POST /api/auth/login` and `POST /api/auth/totp/verify`.
    pub struct LoginResponse {
        /// Authenticated user once login is complete (`None` while awaiting TOTP verification).
        #[serde(default)]
        #[ts(optional)]
        pub user: Option<User>,
        /// `true` when the user must complete a second factor via `POST /api/auth/totp/verify`.
        pub totp_required: bool,
        /// Short-lived pre-2FA challenge token (only valid at `POST /api/auth/totp/verify`;
        /// cannot satisfy any protected `/api/*` endpoint).
        #[serde(default)]
        #[ts(optional)]
        pub challenge_token: Option<String>,
    }

    /// `POST /api/auth/totp/verify` — second-factor completion using a 6-digit TOTP or recovery code.
    pub struct TotpVerifyRequest {
        pub challenge_token: String,
        /// 6-digit RFC 6238 TOTP code or single-use recovery code.
        pub code: String,
    }

    /// `POST /api/auth/totp/setup` — enrollment secret and `otpauth://` URI for client-side QR rendering.
    pub struct TotpSetupResponse {
        /// Unpadded Base32 secret (RFC 4648) for manual entry.
        pub secret_base32: String,
        /// Standard `otpauth://totp/...` URI for client-side QR rendering.
        pub otpauth_uri: String,
    }

    /// `POST /api/auth/totp/confirm` — confirm enrollment with a live TOTP code.
    pub struct TotpConfirmRequest {
        pub code: String,
    }

    /// Response of `POST /api/auth/totp/confirm` — one-time plaintext recovery codes.
    pub struct TotpConfirmResponse {
        pub recovery_codes: Vec<String>,
    }

    /// `POST /api/auth/totp/disable` — disable TOTP 2FA on the current account.
    pub struct TotpDisableRequest {
        pub password: String,
        /// Valid 6-digit TOTP code or recovery code.
        pub code: String,
    }

    /// `POST /api/auth/password` — change the signed-in user's password (revokes other sessions).
    pub struct ChangePasswordRequest {
        pub current_password: String,
        pub new_password: String,
    }

    /// `POST /api/auth/invites` — admin creates a single-use invite or password-reset link.
    pub struct CreateInviteRequest {
        pub email: String,
        #[serde(default = "default_member_role")]
        pub role: Role,
        #[serde(default = "default_invite_purpose")]
        pub purpose: InvitePurpose,
        /// Lifetime in hours (default 72, range 1..=720).
        #[serde(default)]
        #[ts(optional)]
        pub expires_in_hours: Option<u32>,
    }

    /// Metadata of an invite or password-reset record (never contains the raw token).
    pub struct UserInvite {
        pub id: Uuid,
        pub email: String,
        pub role: Role,
        pub purpose: InvitePurpose,
        pub created_by: Uuid,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub expires_at: OffsetDateTime,
        #[ts(type = "string | null")]
        #[schema(value_type = Option<String>)]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub used_at: Option<OffsetDateTime>,
    }

    /// Response of `POST /api/auth/invites` — returns the single-use token once, formatted as a fragment.
    pub struct CreateInviteResponse {
        pub invite: UserInvite,
        /// Raw single-use token (shown once).
        pub token: String,
        /// Safe URL path + fragment (`/#token=...` or `/invite#token=...`) — never a logged path segment.
        pub invite_url: String,
    }

    /// `POST /api/auth/invites/accept` — accept a single-use invite token via POST JSON body.
    pub struct AcceptInviteRequest {
        pub token: String,
        #[serde(default)]
        #[ts(optional)]
        pub display_name: Option<String>,
        pub password: String,
    }

    /// `POST /api/auth/password-reset/confirm` — redeem a single-use password-reset token.
    pub struct ResetPasswordRequest {
        pub token: String,
        pub new_password: String,
    }

    /// `POST /api/users/{id}/disable` / `enable` payload.
    pub struct SetUserDisabledRequest {
        pub disabled: bool,
    }

    /// Active browser session metadata for `GET /api/auth/sessions`.
    pub struct AuthSessionInfo {
        pub id: Uuid,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub expires_at: OffsetDateTime,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub last_seen_at: OffsetDateTime,
        pub current: bool,
    }

    /// Security summary for a user (`GET /api/auth/me/security` or admin inspection).
    pub struct UserSecurityStatus {
        pub user_id: Uuid,
        pub has_password: bool,
        pub totp_enabled: bool,
        pub recovery_codes_remaining: u32,
        #[ts(type = "string | null")]
        #[schema(value_type = Option<String>)]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub disabled_at: Option<OffsetDateTime>,
    }
}

const fn default_member_role() -> Role {
    Role::Member
}

const fn default_invite_purpose() -> InvitePurpose {
    InvitePurpose::Invite
}
