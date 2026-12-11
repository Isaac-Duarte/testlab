//! Secret AAD builders, defense-in-depth UTF-8 + UTF-16LE scrubbing, and ANSI stripping.

use std::collections::HashSet;

use lab_core::{LabError, StructuredHealthResult, json_value_to_env_string};
use uuid::Uuid;

use crate::images::store as image_store;
use crate::secrets::{redact, redact_bytes, redact_error};
use crate::state::AppState;

/// Purpose-bound AEAD AAD for one sealed pack profile secret (`pack_profile_secrets`).
pub fn pack_secret_aad(profile_id: Uuid, param_key: &str) -> String {
    format!("pack_secret:{profile_id}:{param_key}")
}

/// Purpose-bound AEAD AAD for one sealed runbook secret (`runbook_secrets`).
pub fn runbook_secret_aad(script_id: Uuid, param_key: &str) -> String {
    format!("runbook_secret:{script_id}:{param_key}")
}

/// Known secret and `scrub = true` values to strip from job logs, errors, structured health
/// payloads, `MANIFEST.txt`, and collected log bundles (UTF-8 and UTF-16LE).
#[derive(Clone, Default)]
pub struct Scrub {
    values: Vec<String>,
}

impl std::fmt::Debug for Scrub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scrub")
            .field("count", &self.values.len())
            .finish()
    }
}

impl Scrub {
    /// Build a scrubber from an explicit list of values (deduplicated, sorted longest-first,
    /// skipping values shorter than 3 trimmed characters).
    pub fn from_values(raw: impl IntoIterator<Item = String>) -> Self {
        let mut seen = HashSet::new();
        let mut values: Vec<String> = raw
            .into_iter()
            .filter(|s| s.trim().len() >= 3)
            .filter(|s| seen.insert(s.clone()))
            .collect();
        // Scrub longest secrets first so a shorter secret that is a substring of a longer one
        // cannot break matching of the longer secret.
        values.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        Self { values }
    }

    /// Borrow all scrubbable values as `&str` slices.
    pub fn values(&self) -> Vec<&str> {
        self.values.iter().map(String::as_str).collect()
    }

    /// Add one extra runtime value (e.g. a newly passed secret) while keeping longest-first order.
    pub fn push(&mut self, value: String) {
        if value.trim().len() < 3 || self.values.contains(&value) {
            return;
        }
        self.values.push(value);
        self.values
            .sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    }

    /// Scrub UTF-8 text.
    pub fn text(&self, text: &str) -> String {
        let refs = self.values();
        redact(text, &refs)
    }

    /// Scrub a [`LabError`]'s message and hint.
    pub fn err(&self, err: LabError) -> LabError {
        let refs = self.values();
        redact_error(err, &refs)
    }

    /// Scrub raw file bytes in both UTF-8 and UTF-16LE (returns replacement count).
    pub fn bytes(&self, data: &mut Vec<u8>) -> usize {
        let refs = self.values();
        redact_bytes(data, &refs)
    }

    /// Recursively scrub every JSON string value (and object keys) in place.
    pub fn json_value(&self, val: &mut serde_json::Value) {
        let refs = self.values();
        if refs.is_empty() {
            return;
        }
        scrub_json_inner(val, &refs);
    }

    /// Scrub every text and JSON field inside a [`StructuredHealthResult`].
    pub fn structured_health(&self, res: &mut StructuredHealthResult) {
        if let Some(v) = res.version.as_mut() {
            *v = self.text(v);
        }
        if let Some(s) = res.summary.as_mut() {
            *s = self.text(s);
        }
        if let Some(d) = res.details.as_mut() {
            self.json_value(d);
        }
        for check in &mut res.checks {
            check.name = self.text(&check.name);
            if let Some(detail) = check.detail.as_mut() {
                *detail = self.text(detail);
            }
        }
    }
}

fn scrub_json_inner(val: &mut serde_json::Value, refs: &[&str]) {
    match val {
        serde_json::Value::String(s) => {
            *s = redact(s, refs);
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                scrub_json_inner(item, refs);
            }
        }
        serde_json::Value::Object(map) => {
            let old = std::mem::take(map);
            for (k, mut v) in old {
                scrub_json_inner(&mut v, refs);
                map.insert(redact(&k, refs), v);
            }
        }
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {}
    }
}

/// Collect every known scrubbable value across the server:
/// - All decrypted `pack_profile_secrets`
/// - All `pack_profiles.params_json` values whose `ParamDef::effective_scrub()` is `true`
/// - All decrypted `runbook_secrets`
/// - The target machine's `guest_password` (when `machine_id` is `Some`)
pub async fn all_secrets(st: &AppState, machine_id: Option<Uuid>) -> Scrub {
    let mut vals = Vec::new();

    // 1. All sealed pack profile secrets.
    if let Ok(rows) = super::store::list_all_profile_secrets_sealed(&st.db).await {
        for (profile_id, param_key, ciphertext) in rows {
            if let Ok(plain) = st
                .secrets
                .open(&pack_secret_aad(profile_id, &param_key), &ciphertext)
            {
                vals.push(plain);
            }
        }
    }

    // 2. All non-secret profile parameters marked `scrub = true` in their pack manifest.
    if let Ok(rows) = super::store::list_all_scrubbable_profile_param_values(&st.db).await {
        for v in rows {
            vals.push(json_value_to_env_string(&v));
        }
    }

    // 3. All sealed runbook secrets.
    if let Ok(rows) = super::store::list_all_runbook_secrets_sealed(&st.db).await {
        for (script_id, param_key, ciphertext) in rows {
            if let Ok(plain) = st
                .secrets
                .open(&runbook_secret_aad(script_id, &param_key), &ciphertext)
            {
                vals.push(plain);
            }
        }
    }

    // 4. Target machine's guest password (if known).
    if let Some(mid) = machine_id
        && let Ok(Some(guest)) = image_store::get_guest(&st.db, &st.secrets, mid).await
        && !guest.password.is_empty()
    {
        vals.push(guest.password);
    }

    Scrub::from_values(vals)
}

/// Remove ANSI CSI (`ESC [ ...`) and OSC (`ESC ] ...`) terminal escape sequences from `input`.
pub fn strip_ansi(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'[' => {
                    // CSI: ESC [ <params 0x30-0x3F>* <intermediates 0x20-0x2F>* <final 0x40-0x7E>
                    i += 2;
                    while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                    continue;
                }
                b']' => {
                    // OSC: ESC ] ... (BEL or ST = ESC \)
                    i += 2;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                    continue;
                }
                _ => {
                    i += 2;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_ansi_removes_csi_and_osc() {
        let colored = "\x1b[0;32mInstalled\x1b[0m \x1b]0;title\x07ok\x1b[1;31m!\x1b[0m";
        assert_eq!(strip_ansi(colored), "Installed ok!");
    }

    #[test]
    fn scrub_redacts_utf8_utf16le_and_json_longest_first() {
        let scrub = Scrub::from_values(vec![
            "ab".into(), // too short (< 3), skipped
            "SECRET".into(),
            "SECRET-LONGER-TOKEN".into(),
        ]);
        assert_eq!(
            scrub.text("tok=SECRET-LONGER-TOKEN and SECRET and ab"),
            "tok=<redacted> and <redacted> and ab"
        );
        let mut utf16: Vec<u8> = "val=SECRET-LONGER-TOKEN"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(scrub.bytes(&mut utf16), 1);
        let decoded = String::from_utf16(
            &utf16
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect::<Vec<_>>(),
        )
        .unwrap();
        assert_eq!(decoded, "val=<redacted>");

        let mut j = serde_json::json!({
            "summary": "token SECRET-LONGER-TOKEN",
            "nested": ["SECRET", 42, true]
        });
        scrub.json_value(&mut j);
        assert_eq!(j["summary"], "token <redacted>");
        assert_eq!(j["nested"][0], "<redacted>");
    }
}
