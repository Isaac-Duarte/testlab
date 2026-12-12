//! Intent-annotated JSONL trajectory event schema and headless recording contracts paired with `.guac` session recordings.

use time::OffsetDateTime;
use uuid::Uuid;

use crate::ConsoleProtocol;

api_type! {
    /// One append-only JSONL trajectory event synchronized with a `.guac` session recording.
    pub struct TrajectoryEvent {
        /// Monotonic 1-based sequence number within the recording session.
        pub seq: u64,
        /// Unix epoch timestamp in milliseconds when the event occurred.
        pub ts_ms: i64,
        /// Milliseconds elapsed since `.guac` recording start (for synchronized replay).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub guac_offset_ms: Option<u64>,
        /// Acting user login or non-secret token prefix (never raw token secrets).
        pub actor: String,
        /// Tool or API operation name (e.g. `"guest_act"`, `"guest_mouse"`, `"guest_exec"`).
        pub tool: String,
        /// Optional caller-supplied intent narrative explaining why this step was taken.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub intent: Option<String>,
        /// Secret-redacted argument summary (never contains passwords, keystrokes, or clipboard text).
        #[ts(type = "Record<string, unknown>")]
        #[schema(value_type = Object)]
        pub args_redacted: serde_json::Value,
        /// Whether the framebuffer visually settled after this step, when observed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub settled: Option<bool>,
        /// Fraction of pixels changed (`0.0..=1.0`), when visual settle was observed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub changed_ratio: Option<f32>,
        /// Pre-action perceptual frame hash (e.g. hex `dHash`), when captured.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub pre_hash: Option<String>,
        /// Post-action perceptual frame hash (e.g. hex `dHash`), when captured.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub post_hash: Option<String>,
        /// Error message if the step failed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub error: Option<String>,
    }

    /// Optional request body for `POST /api/machines/{id}/recordings/headless/start`.
    #[derive(Default)]
    pub struct StartHeadlessRecordingRequest {
        /// Preferred console protocol (defaults to VNC in read-only watch order).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub protocol: Option<ConsoleProtocol>,
    }

    /// Response body for `POST /api/machines/{id}/recordings/headless/start`.
    pub struct StartHeadlessRecordingResponse {
        /// Identifier of the newly started `.guac` recording (also used for trajectory queries).
        pub recording_id: Uuid,
        /// Target machine identifier.
        pub machine_id: Uuid,
        /// Negotiated console protocol.
        pub protocol: ConsoleProtocol,
        /// Start timestamp (`RFC 3339`).
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub started_at: OffsetDateTime,
    }

    /// Response body for `POST /api/machines/{id}/recordings/headless/stop`.
    pub struct StopHeadlessRecordingResponse {
        /// `true` if an active headless recording was stopped, `false` if none was running.
        pub stopped: bool,
        /// Identifier of the stopped recording, if one was running.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub recording_id: Option<Uuid>,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trajectory_event_jsonl_round_trip() {
        let ev = TrajectoryEvent {
            seq: 1,
            ts_ms: 1_733_961_600_000,
            guac_offset_ms: Some(1250),
            actor: "lab_1a2b3c4d".into(),
            tool: "guest_act".into(),
            intent: Some("submit sign-in dialog".into()),
            args_redacted: serde_json::json!({ "steps": 3 }),
            settled: Some(true),
            changed_ratio: Some(0.12),
            pre_hash: Some("0123456789abcdef".into()),
            post_hash: Some("fedcba9876543210".into()),
            error: None,
        };
        let line = serde_json::to_string(&ev).unwrap();
        assert!(!line.contains('\n'));
        let decoded: TrajectoryEvent = serde_json::from_str(&line).unwrap();
        assert_eq!(decoded, ev);

        let start_req = StartHeadlessRecordingRequest::default();
        let start_req_val = serde_json::to_value(&start_req).unwrap();
        assert!(start_req_val.get("protocol").is_none());

        let start_resp = StartHeadlessRecordingResponse {
            recording_id: Uuid::nil(),
            machine_id: Uuid::nil(),
            protocol: ConsoleProtocol::Vnc,
            started_at: OffsetDateTime::UNIX_EPOCH,
        };
        let start_resp_json = serde_json::to_string(&start_resp).unwrap();
        assert_eq!(
            serde_json::from_str::<StartHeadlessRecordingResponse>(&start_resp_json).unwrap(),
            start_resp
        );

        let stop_resp = StopHeadlessRecordingResponse {
            stopped: false,
            recording_id: None,
        };
        let stop_resp_val = serde_json::to_value(&stop_resp).unwrap();
        assert!(stop_resp_val.get("recording_id").is_none());
        assert_eq!(
            serde_json::from_value::<StopHeadlessRecordingResponse>(stop_resp_val).unwrap(),
            stop_resp
        );
    }
}
