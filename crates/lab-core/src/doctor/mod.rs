//! Pure host-readiness doctor report types, text rendering, and text parsers.
//!
//! Shared between `labctl` (controller/host doctor) and worker nodes (`lab-node doctor`) with
//! zero CLI, filesystem, or OS-probing dependencies.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub mod parse;
pub mod report;

pub use report::{exit_code, glyph, render_text, summary};

/// Outcome of one doctor check. Ordered by severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Pass,
    Warn,
    Fail,
}

/// One line of a doctor report. This is the stable `--json` schema:
/// `{ "id": "kvm", "title": "KVM device", "status": "pass"|"warn"|"fail", "detail": "...", "fix": "..."|null }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    /// Stable machine-readable id (never renamed; the web wizard keys on it).
    pub id: String,
    /// Short human title.
    pub title: String,
    pub status: Status,
    /// One plain-English sentence or two: what we found and why it matters.
    pub detail: String,
    /// For warn/fail: the exact command or step that fixes it. Always `None` on pass.
    pub fix: Option<String>,
}

/// The Secure Boot NVRAM template new Windows machines start from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecureBootVars {
    /// A firmware descriptor lists a template with Microsoft's keys enrolled.
    Distro(PathBuf),
    /// Only an empty template (setup mode): `labd` enrolls Microsoft's keys into a copy in
    /// `<data_dir>/firmware` when it starts; `made` is that copy if it exists already.
    Testlab {
        template: PathBuf,
        made: Option<PathBuf>,
    },
    /// No Secure Boot firmware descriptor.
    Missing,
}
