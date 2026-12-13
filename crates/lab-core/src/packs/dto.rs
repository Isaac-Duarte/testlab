//! HTTP API DTOs and profile, machine-pack, and runbook request/response payloads.

use std::collections::BTreeMap;

use time::OffsetDateTime;
use uuid::Uuid;

use crate::{OsFamily, Role};

use super::{
    ArtifactSource, HealthState, PackManifest, PackMode, PackSource, ResourceScope,
    ResourceVisibility, RunbookManifest, StructuredHealthResult,
};

api_type! {
    /// Cached or uploaded installer artifact attached to a pack (or profile override).
    #[derive(Eq)]
    pub struct PackArtifactInfo {
        pub id: Uuid,
        pub pack_id: Uuid,
        /// `None` for the pack default artifact; `Some(id)` for a profile-specific override.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub profile_id: Option<Uuid>,
        pub os: OsFamily,
        pub source: ArtifactSource,
        pub file_name: String,
        /// Lowercase hex SHA-256 digest of the artifact payload.
        pub sha256: String,
        pub size_bytes: u64,
        /// Download source URL when `source == download`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub download_url: Option<String>,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub fetched_at: OffsetDateTime,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
    }

    /// Full Software Pack record returned by `GET /api/packs/{id}`.
    pub struct SoftwarePack {
        pub id: Uuid,
        pub slug: String,
        pub name: String,
        pub description: String,
        pub version: String,
        pub category: String,
        pub source: PackSource,
        /// Validated manifest (script bodies stripped for non-admin callers).
        pub manifest: PackManifest,
        /// Pack-level cached/uploaded artifacts across OS families.
        #[serde(default)]
        pub artifacts: Vec<PackArtifactInfo>,
        /// Number of profiles bound to this pack.
        #[serde(default)]
        pub profile_count: u32,
        /// Number of machines with this pack recorded.
        #[serde(default)]
        pub machine_count: u32,
        /// Ownership scope (`global` or `user`).
        #[serde(default)]
        pub scope: ResourceScope,
        /// Owning user ID when `scope == user` (omitted for global packs).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub owner_id: Option<Uuid>,
        /// Display name or login of the owning user when `scope == user`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub owner_name: Option<String>,
        /// Audience visibility (`private`, `scoped`, or `everyone`).
        #[serde(default)]
        pub visibility: ResourceVisibility,
        /// Allowed user roles when `visibility == scoped`.
        #[serde(default)]
        pub allowed_roles: Vec<Role>,
        /// Allowed group IDs when `visibility == scoped`.
        #[serde(default)]
        pub allowed_group_ids: Vec<Uuid>,
        /// Directly shared user IDs when `visibility == scoped`.
        #[serde(default)]
        pub shared_user_ids: Vec<Uuid>,
        /// Whether the requesting caller can edit or delete this pack.
        #[serde(default)]
        pub can_edit: bool,
        /// Compute node placement labels required by machines installing this pack.
        #[serde(default)]
        pub required_node_labels: Vec<String>,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub updated_at: OffsetDateTime,
    }

    /// Compact Software Pack summary returned by `GET /api/packs`.
    #[derive(Eq)]
    pub struct SoftwarePackSummary {
        pub id: Uuid,
        pub slug: String,
        pub name: String,
        pub description: String,
        pub version: String,
        pub category: String,
        pub source: PackSource,
        /// OS families where `mode != off`.
        #[serde(default)]
        pub supported_os: Vec<OsFamily>,
        /// `true` when at least one required parameter has no default value.
        #[serde(default)]
        pub requires_profile: bool,
        #[serde(default)]
        pub profile_count: u32,
        #[serde(default)]
        pub machine_count: u32,
        /// Ownership scope (`global` or `user`).
        #[serde(default)]
        pub scope: ResourceScope,
        /// Owning user ID when `scope == user` (omitted for global packs).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub owner_id: Option<Uuid>,
        /// Display name or login of the owning user when `scope == user`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub owner_name: Option<String>,
        /// Audience visibility (`private`, `scoped`, or `everyone`).
        #[serde(default)]
        pub visibility: ResourceVisibility,
        /// Allowed user roles when `visibility == scoped`.
        #[serde(default)]
        pub allowed_roles: Vec<Role>,
        /// Allowed group IDs when `visibility == scoped`.
        #[serde(default)]
        pub allowed_group_ids: Vec<Uuid>,
        /// Directly shared user IDs when `visibility == scoped`.
        #[serde(default)]
        pub shared_user_ids: Vec<Uuid>,
        /// Whether the requesting caller can edit or delete this pack.
        #[serde(default)]
        pub can_edit: bool,
        /// Compute node placement labels required by machines installing this pack.
        #[serde(default)]
        pub required_node_labels: Vec<String>,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub updated_at: OffsetDateTime,
    }

    /// `POST /api/packs`: create a global (admin/operator) or personal user software pack.
    #[serde(deny_unknown_fields)]
    pub struct CreatePackRequest {
        pub manifest: PackManifest,
        /// Ownership scope (`global` for admin/operator, `user` for personal packs).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub scope: Option<ResourceScope>,
        /// Audience visibility (`everyone` default for global, `private` default for user).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub visibility: Option<ResourceVisibility>,
        /// Allowed roles when `visibility == scoped`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub allowed_roles: Option<Vec<Role>>,
        /// Allowed group IDs when `visibility == scoped`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub allowed_group_ids: Option<Vec<Uuid>>,
        /// Directly shared user IDs when `visibility == scoped`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub shared_user_ids: Option<Vec<Uuid>>,
    }

    /// `PATCH /api/packs/{id}`; omitted fields are unchanged.
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct UpdatePackRequest {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub manifest: Option<PackManifest>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub version: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub category: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub visibility: Option<ResourceVisibility>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub allowed_roles: Option<Vec<Role>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub allowed_group_ids: Option<Vec<Uuid>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub shared_user_ids: Option<Vec<Uuid>>,
    }

    /// Per-OS overrides stored on a [`PackProfile`].
    #[derive(Default, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct PackOsOverride {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub mode: Option<PackMode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub artifact_source: Option<ArtifactSource>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub download_url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub artifact_id: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub guided_steps: Option<Vec<String>>,
    }

    /// Per-OS profile override map stored in `pack_profiles.os_overrides_json`.
    #[derive(Default, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct PackOsOverrides {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub windows: Option<PackOsOverride>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub linux: Option<PackOsOverride>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub mac_os: Option<PackOsOverride>,
    }

    /// Environment or tenant binding for a [`SoftwarePack`] (`GET /api/pack-profiles`).
    ///
    /// Sealed secrets are never returned here; only `secret_keys_set` indicates which secret
    /// parameters currently have values stored.
    pub struct PackProfile {
        pub id: Uuid,
        pub pack_id: Uuid,
        pub pack_slug: String,
        pub name: String,
        /// Non-secret bound parameter values (members only see `member_visible = true` keys).
        #[serde(default)]
        #[ts(type = "Record<string, unknown>")]
        #[schema(value_type = Object)]
        pub params: BTreeMap<String, serde_json::Value>,
        /// Parameter keys whose sealed secret values are currently stored.
        #[serde(default)]
        pub secret_keys_set: Vec<String>,
        /// Per-parameter admin-authored Markdown help overrides.
        #[serde(default)]
        pub help_overrides: BTreeMap<String, String>,
        /// Per-OS mode, artifact, and guided-step overrides.
        #[serde(default)]
        pub os_overrides: PackOsOverrides,
        /// Profile-scoped artifact overrides, if any.
        #[serde(default)]
        pub artifacts: Vec<PackArtifactInfo>,
        /// Number of machines currently referencing this profile.
        #[serde(default)]
        pub machine_count: u32,
        /// Ownership scope (`global` or `user`).
        #[serde(default)]
        pub scope: ResourceScope,
        /// Owning user ID when `scope == user` (omitted for global profiles).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub owner_id: Option<Uuid>,
        /// Display name or login of the owning user when `scope == user`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub owner_name: Option<String>,
        /// Audience visibility (`private`, `scoped`, or `everyone`).
        #[serde(default)]
        pub visibility: ResourceVisibility,
        /// Allowed user roles when `visibility == scoped`.
        #[serde(default)]
        pub allowed_roles: Vec<Role>,
        /// Allowed group IDs when `visibility == scoped`.
        #[serde(default)]
        pub allowed_group_ids: Vec<Uuid>,
        /// Directly shared user IDs when `visibility == scoped`.
        #[serde(default)]
        pub shared_user_ids: Vec<Uuid>,
        /// Whether the requesting caller can edit or delete this profile.
        #[serde(default)]
        pub can_edit: bool,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub updated_at: OffsetDateTime,
    }
}

api_type_no_debug! {
    /// `POST /api/pack-profiles`: create a global (admin/operator) or personal user pack profile.
    #[serde(deny_unknown_fields)]
    pub struct CreatePackProfileRequest {
        pub pack_id: Uuid,
        pub name: String,
        /// Non-secret parameter values keyed by `ParamDef::key`.
        #[serde(default)]
        #[ts(type = "Record<string, unknown>")]
        #[schema(value_type = Object)]
        pub params: BTreeMap<String, serde_json::Value>,
        /// Plaintext secret values keyed by `ParamDef::key` (sealed individually with AEAD).
        #[serde(default)]
        pub secrets: BTreeMap<String, String>,
        /// Optional per-parameter org Markdown help overrides.
        #[serde(default)]
        pub help_overrides: BTreeMap<String, String>,
        /// Optional per-OS mode/artifact/guided overrides.
        #[serde(default)]
        pub os_overrides: PackOsOverrides,
        /// Ownership scope (`global` for admin/operator, `user` for personal profiles).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub scope: Option<ResourceScope>,
        /// Audience visibility (`everyone` default for global, `private` default for user).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub visibility: Option<ResourceVisibility>,
        /// Allowed roles when `visibility == scoped`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub allowed_roles: Option<Vec<Role>>,
        /// Allowed group IDs when `visibility == scoped`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub allowed_group_ids: Option<Vec<Uuid>>,
        /// Directly shared user IDs when `visibility == scoped`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub shared_user_ids: Option<Vec<Uuid>>,
    }

    /// `PATCH /api/pack-profiles/{id}`; omitted fields are unchanged.
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct UpdatePackProfileRequest {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(type = "Record<string, unknown>", optional)]
        #[schema(value_type = Option<Object>)]
        pub params: Option<BTreeMap<String, serde_json::Value>>,
        /// Secret keys to set or rotate (omitted keys keep their existing sealed values).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub secrets: Option<BTreeMap<String, String>>,
        /// Secret parameter keys to delete from `pack_profile_secrets`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(as = "Option<Vec<String>>", optional)]
        pub clear_secrets: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub help_overrides: Option<BTreeMap<String, String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub os_overrides: Option<PackOsOverrides>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub visibility: Option<ResourceVisibility>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub allowed_roles: Option<Vec<Role>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub allowed_group_ids: Option<Vec<Uuid>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub shared_user_ids: Option<Vec<Uuid>>,
    }

    /// Response of `POST /api/pack-profiles/{id}/secrets/{key}/reveal` (admin human session only; audited).
    #[derive(Eq)]
    pub struct RevealPackSecretResponse {
        pub param_key: String,
        pub value: String,
    }
}

struct RedactedSecretMap<'a>(&'a BTreeMap<String, String>);

impl std::fmt::Debug for RedactedSecretMap<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut map = f.debug_map();
        for key in self.0.keys() {
            map.entry(key, &"[REDACTED]");
        }
        map.finish()
    }
}

impl std::fmt::Debug for CreatePackProfileRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreatePackProfileRequest")
            .field("pack_id", &self.pack_id)
            .field("name", &self.name)
            .field("params", &self.params)
            .field("secrets", &RedactedSecretMap(&self.secrets))
            .field("help_overrides", &self.help_overrides)
            .field("os_overrides", &self.os_overrides)
            .field("scope", &self.scope)
            .field("visibility", &self.visibility)
            .field("allowed_roles", &self.allowed_roles)
            .field("allowed_group_ids", &self.allowed_group_ids)
            .field("shared_user_ids", &self.shared_user_ids)
            .finish()
    }
}

impl std::fmt::Debug for UpdatePackProfileRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdatePackProfileRequest")
            .field("name", &self.name)
            .field("params", &self.params)
            .field("secrets", &self.secrets.as_ref().map(RedactedSecretMap))
            .field("clear_secrets", &self.clear_secrets)
            .field("help_overrides", &self.help_overrides)
            .field("os_overrides", &self.os_overrides)
            .field("visibility", &self.visibility)
            .field("allowed_roles", &self.allowed_roles)
            .field("allowed_group_ids", &self.allowed_group_ids)
            .field("shared_user_ids", &self.shared_user_ids)
            .finish()
    }
}

impl std::fmt::Debug for RevealPackSecretResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RevealPackSecretResponse")
            .field("param_key", &self.param_key)
            .field("value", &"[REDACTED]")
            .finish()
    }
}

api_type! {
    /// Most recent collected diagnostic log zip for a machine pack.
    #[derive(Eq)]
    pub struct PackLogsInfo {
        pub job_id: Uuid,
        pub size_bytes: u64,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub collected_at: OffsetDateTime,
        /// Relative URL to download the scrubbed zip bundle.
        pub download_url: String,
    }

    /// One guided checklist step and its completion metadata for a machine pack.
    #[derive(Eq)]
    pub struct PackGuidedStepState {
        /// Zero-based step index.
        pub index: u32,
        /// Markdown instruction text.
        pub text: String,
        pub done: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub done_by: Option<String>,
        #[ts(type = "string | null")]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub done_at: Option<OffsetDateTime>,
    }

    /// Compact per-pack status embedded on machine listings and cards.
    #[derive(Eq)]
    pub struct MachinePackSummary {
        pub pack_id: Uuid,
        pub pack_slug: String,
        pub pack_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub profile_id: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub profile_name: Option<String>,
        pub state: HealthState,
        pub healthy: bool,
        #[serde(default)]
        pub deferred_start: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub version: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub summary: Option<String>,
        #[ts(type = "string | null")]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub checked_at: Option<OffsetDateTime>,
    }

    /// Full per-pack state on one machine (`GET /api/machines/{id}/packs`).
    pub struct MachinePackDetail {
        pub machine_id: Uuid,
        pub pack_id: Uuid,
        pub pack_slug: String,
        pub pack_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub profile_id: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub profile_name: Option<String>,
        pub os: OsFamily,
        pub mode: PackMode,
        pub state: HealthState,
        pub healthy: bool,
        #[serde(default)]
        pub deferred_start: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub version: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub summary: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub health: Option<StructuredHealthResult>,
        /// Install-time options used for this installation.
        #[serde(default)]
        #[ts(type = "Record<string, unknown>")]
        #[schema(value_type = Object)]
        pub options: BTreeMap<String, serde_json::Value>,
        /// Guided checklist steps (empty unless `mode == guided`).
        #[serde(default)]
        pub steps: Vec<PackGuidedStepState>,
        #[ts(type = "string | null")]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub installed_at: Option<OffsetDateTime>,
        #[ts(type = "string | null")]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub checked_at: Option<OffsetDateTime>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub logs: Option<PackLogsInfo>,
        /// `true` when the machine's `clean` snapshot already contains this pack.
        #[serde(default)]
        pub in_clean_snapshot: bool,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub updated_at: OffsetDateTime,
    }

    /// Pack installation selection passed in `CreateMachineRequest.packs`.
    #[serde(deny_unknown_fields)]
    pub struct MachinePackInstallSpec {
        pub pack_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub profile_id: Option<Uuid>,
        #[serde(default)]
        #[ts(type = "Record<string, unknown>")]
        #[schema(value_type = Object)]
        pub options: BTreeMap<String, serde_json::Value>,
    }

    /// `POST /api/machines/{id}/packs/{pack_id}/install`.
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct InstallPackRequest {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub profile_id: Option<Uuid>,
        #[serde(default)]
        #[ts(type = "Record<string, unknown>")]
        #[schema(value_type = Object)]
        pub options: BTreeMap<String, serde_json::Value>,
    }

    /// `POST /api/machines/{id}/packs/{pack_id}/actions/{action_slug}`.
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct RunPackActionRequest {
        #[serde(default)]
        #[ts(type = "Record<string, unknown>")]
        #[schema(value_type = Object)]
        pub params: BTreeMap<String, serde_json::Value>,
    }

    /// `POST /api/machines/{id}/packs/{pack_id}/guided-step`: tick or untick one guided step.
    #[serde(deny_unknown_fields)]
    pub struct GuidedStepTickRequest {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub profile_id: Option<Uuid>,
        /// Zero-based step index.
        pub step_index: u32,
        pub done: bool,
    }

    /// `POST /api/machines/{id}/packs/{pack_id}/guided-complete`: mark all guided steps done.
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct GuidedPackCompleteRequest {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub profile_id: Option<Uuid>,
    }

    /// One pack baked into a custom base image (`images.baked_packs_json`).
    #[derive(Eq)]
    pub struct BakedPackInfo {
        pub pack_id: Uuid,
        pub pack_slug: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub profile_id: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub version: Option<String>,
        /// `true` when `pre_image_generalize` or deferred-start prepared this pack for unique clone registration.
        #[serde(default)]
        pub ready_for_clones: bool,
    }

    /// One pack's recorded state inside a snapshot (`snapshot_meta.packs_snapshot_json`).
    #[derive(Eq)]
    pub struct SnapshotPackState {
        pub pack_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub profile_id: Option<Uuid>,
        pub state: HealthState,
        pub healthy: bool,
        #[serde(default)]
        pub deferred_start: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub version: Option<String>,
    }

    /// Public API representation of a standalone Runbook Script (`GET /api/runbooks`).
    pub struct RunbookScript {
        pub id: Uuid,
        pub slug: String,
        pub name: String,
        pub description: String,
        pub category: String,
        pub source: PackSource,
        /// Validated manifest (script bodies stripped for non-editing callers).
        pub manifest: RunbookManifest,
        /// Secret parameter keys currently configured in `runbook_secrets`.
        #[serde(default)]
        pub secret_keys_set: Vec<String>,
        /// Ownership scope (`global` or `user`).
        #[serde(default)]
        pub scope: ResourceScope,
        /// Owning user ID when `scope == user` (omitted for global runbooks).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub owner_id: Option<Uuid>,
        /// Display name or login of the owning user when `scope == user`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub owner_name: Option<String>,
        /// Audience visibility (`private`, `scoped`, or `everyone`).
        #[serde(default)]
        pub visibility: ResourceVisibility,
        /// Allowed user roles when `visibility == scoped`.
        #[serde(default)]
        pub allowed_roles: Vec<Role>,
        /// Allowed group IDs when `visibility == scoped`.
        #[serde(default)]
        pub allowed_group_ids: Vec<Uuid>,
        /// Directly shared user IDs when `visibility == scoped`.
        #[serde(default)]
        pub shared_user_ids: Vec<Uuid>,
        /// Whether the requesting caller can edit or delete this runbook.
        #[serde(default)]
        pub can_edit: bool,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub updated_at: OffsetDateTime,
    }

    /// Compact summary representation of a standalone Runbook Script.
    #[derive(Eq)]
    pub struct RunbookSummary {
        pub id: Uuid,
        pub slug: String,
        pub name: String,
        pub description: String,
        pub category: String,
        pub source: PackSource,
        /// OS families supported by this runbook.
        #[serde(default)]
        pub supported_os: Vec<OsFamily>,
        #[serde(default)]
        pub safety_snapshot: bool,
        #[serde(default)]
        pub confirm: bool,
        #[serde(default)]
        pub collect_bundle: bool,
        #[serde(default)]
        pub secret_keys_set: Vec<String>,
        /// Ownership scope (`global` or `user`).
        #[serde(default)]
        pub scope: ResourceScope,
        /// Owning user ID when `scope == user` (omitted for global runbooks).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub owner_id: Option<Uuid>,
        /// Display name or login of the owning user when `scope == user`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub owner_name: Option<String>,
        /// Audience visibility (`private`, `scoped`, or `everyone`).
        #[serde(default)]
        pub visibility: ResourceVisibility,
        /// Allowed user roles when `visibility == scoped`.
        #[serde(default)]
        pub allowed_roles: Vec<Role>,
        /// Allowed group IDs when `visibility == scoped`.
        #[serde(default)]
        pub allowed_group_ids: Vec<Uuid>,
        /// Directly shared user IDs when `visibility == scoped`.
        #[serde(default)]
        pub shared_user_ids: Vec<Uuid>,
        /// Whether the requesting caller can edit or delete this runbook.
        #[serde(default)]
        pub can_edit: bool,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub updated_at: OffsetDateTime,
    }
}

api_type_no_debug! {
    /// `POST /api/runbooks`: create a global (admin/operator) or personal user runbook script.
    #[serde(deny_unknown_fields)]
    pub struct CreateRunbookRequest {
        pub manifest: RunbookManifest,
        /// Plaintext secret values keyed by `ParamDef::key` (sealed individually with AEAD).
        #[serde(default)]
        pub secrets: BTreeMap<String, String>,
        /// Ownership scope (`global` for admin/operator, `user` for personal runbooks).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub scope: Option<ResourceScope>,
        /// Audience visibility (`everyone` default for global, `private` default for user).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub visibility: Option<ResourceVisibility>,
        /// Allowed roles when `visibility == scoped`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub allowed_roles: Option<Vec<Role>>,
        /// Allowed group IDs when `visibility == scoped`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub allowed_group_ids: Option<Vec<Uuid>>,
        /// Directly shared user IDs when `visibility == scoped`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub shared_user_ids: Option<Vec<Uuid>>,
    }

    /// `PATCH /api/runbooks/{id}`; omitted fields are unchanged.
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct UpdateRunbookRequest {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub manifest: Option<RunbookManifest>,
        /// Secret keys to set or rotate (omitted keys keep their existing sealed values).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub secrets: Option<BTreeMap<String, String>>,
        /// Secret parameter keys to delete from `runbook_secrets`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(as = "Option<Vec<String>>", optional)]
        pub clear_secrets: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub visibility: Option<ResourceVisibility>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub allowed_roles: Option<Vec<Role>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub allowed_group_ids: Option<Vec<Uuid>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub shared_user_ids: Option<Vec<Uuid>>,
    }
}

impl std::fmt::Debug for CreateRunbookRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreateRunbookRequest")
            .field("manifest", &self.manifest)
            .field("secrets", &RedactedSecretMap(&self.secrets))
            .field("scope", &self.scope)
            .field("visibility", &self.visibility)
            .field("allowed_roles", &self.allowed_roles)
            .field("allowed_group_ids", &self.allowed_group_ids)
            .field("shared_user_ids", &self.shared_user_ids)
            .finish()
    }
}

impl std::fmt::Debug for UpdateRunbookRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateRunbookRequest")
            .field("manifest", &self.manifest)
            .field("secrets", &self.secrets.as_ref().map(RedactedSecretMap))
            .field("clear_secrets", &self.clear_secrets)
            .field("visibility", &self.visibility)
            .field("allowed_roles", &self.allowed_roles)
            .field("allowed_group_ids", &self.allowed_group_ids)
            .field("shared_user_ids", &self.shared_user_ids)
            .finish()
    }
}

api_type! {
    /// `POST /api/machines/{id}/runbooks/{slug}/run`.
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct RunRunbookRequest {
        #[serde(default)]
        #[ts(type = "Record<string, unknown>")]
        #[schema(value_type = Object)]
        pub params: BTreeMap<String, serde_json::Value>,
    }

    /// Execution result of a standalone runbook script.
    pub struct RunbookRunResult {
        pub job_id: Uuid,
        pub exit_code: i32,
        /// Scrubbed standard output captured from the runbook.
        pub stdout: String,
        /// Scrubbed standard error captured from the runbook.
        pub stderr: String,
        /// `true` if `stdout` or `stderr` was truncated.
        #[serde(default)]
        pub truncated: bool,
        /// Optional parsed structured JSON written to `$LAB_RESULT_FILE`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(type = "unknown", optional)]
        #[schema(value_type = Option<Object>)]
        pub result: Option<serde_json::Value>,
        /// Relative download URL when the runbook produced a `$LAB_BUNDLE_DIR` diagnostic zip.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub bundle_url: Option<String>,
        /// Size of the diagnostic zip bundle in bytes, if one was captured.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub bundle_size_bytes: Option<u64>,
    }

    /// Query parameters for `PUT /api/packs/{id}/artifacts/{os}` and
    /// `PUT /api/pack-profiles/{id}/artifacts/{os}` (admin human session only).
    #[derive(Default, utoipa::IntoParams)]
    #[into_params(parameter_in = Query)]
    pub struct UploadPackArtifactQuery {
        /// Plain file name to keep for the uploaded artifact (e.g. `installer.msi`).
        pub file_name: String,
    }

    /// Optional JSON body for `POST /api/packs/{id}/artifacts/{os}/download` and
    /// `POST /api/pack-profiles/{id}/artifacts/{os}/download`.
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct DownloadPackArtifactRequest {
        /// Optional HTTPS download URL override (defaults to profile override or manifest `default_url`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub url: Option<String>,
    }

    /// Query parameters for raw TOML `POST /api/packs/import` and `POST /api/runbooks/import`.
    #[derive(Default, utoipa::IntoParams)]
    #[into_params(parameter_in = Query)]
    pub struct PackImportQuery {
        /// Ownership scope (`global` for admin/operator, `user` for personal imports).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub scope: Option<ResourceScope>,
        /// Audience visibility (`everyone` default for global, `private` default for user).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub visibility: Option<ResourceVisibility>,
    }

    /// JSON wrapper accepted by `POST /api/packs/import` and `POST /api/runbooks/import`
    /// (in addition to raw TOML bodies).
    #[serde(deny_unknown_fields)]
    pub struct ImportTomlRequest {
        /// Raw `.pack.toml` or `.runbook.toml` manifest document.
        pub toml: String,
        /// Optional ownership scope (`global` for admin/operator, `user` for personal imports).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub scope: Option<ResourceScope>,
        /// Optional audience visibility (`private`, `scoped`, or `everyone`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub visibility: Option<ResourceVisibility>,
        /// Optional allowed roles when `visibility == scoped`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub allowed_roles: Option<Vec<Role>>,
        /// Optional allowed group IDs when `visibility == scoped`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub allowed_group_ids: Option<Vec<Uuid>>,
        /// Optional directly shared user IDs when `visibility == scoped`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub shared_user_ids: Option<Vec<Uuid>>,
    }

    /// Response of `POST /api/packs/sync` (admin human session only).
    #[derive(Default, Eq)]
    pub struct PackSyncResponse {
        /// Pack slugs synced from `packs_dir`.
        #[serde(default)]
        pub synced_packs: Vec<String>,
        /// Runbook slugs synced from `packs_dir`.
        #[serde(default)]
        pub synced_runbooks: Vec<String>,
        /// Previously GitOps-managed pack slugs removed because their file is gone.
        #[serde(default)]
        pub removed_packs: Vec<String>,
        /// Previously GitOps-managed runbook slugs removed because their file is gone.
        #[serde(default)]
        pub removed_runbooks: Vec<String>,
    }
}

impl PackOsOverrides {
    /// Look up the profile override for `os`.
    pub const fn get(&self, os: OsFamily) -> Option<&PackOsOverride> {
        match os {
            OsFamily::Windows => self.windows.as_ref(),
            OsFamily::Linux => self.linux.as_ref(),
            OsFamily::MacOs => self.mac_os.as_ref(),
        }
    }
}
