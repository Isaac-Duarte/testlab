//! macOS guest specifics: where things go in the guest, the `/tmp/ControlUpEdgeDX.json`
//! registration config, the shell scripts that install the `.pkg`, read the agent's state,
//! collect its logs, and remove it. Everything runs through the guest agent (`tart exec` of
//! `/bin/sh -c <script>`) without a terminal, using passwordless `sudo`.
//!
//! What ControlUp's macOS installer expects (see `docs/controlup-agent-install.md`):
//! 1. `/tmp/ControlUpEdgeDX.json` (mode `0600`) holding `Tenant`, `Device Registration Code`,
//!    and optionally `Device Group`.
//! 2. `sudo installer -pkg "<path>.pkg" -target /` to install ControlUp Agent Manager (which
//!    registers with the tenant and installs the Edge DX agent).
//! 3. Both `/tmp/ControlUpEdgeDX.json` and the `.pkg` are deleted immediately after the
//!    installer finishes (even on failure).

pub(super) mod jobs;
pub mod scripts;
pub mod status;

#[cfg(test)]
mod tests;

use lab_core::{LabError, LabResult};

pub use scripts::{
    cleanup_config_script, cleanup_stage_script, parse_staged, prepare_script, run_script,
    run_script_command, secure_config_script, stage_logs_script, status_script, uninstall_script,
};
pub use status::{LaunchDaemon, MacOsStatus, MacPackage, is_pkg_id};

/// Folder in the guest for the installer and its output logs.
pub const GUEST_DIR: &str = "/var/tmp/testlab-agent";
/// `{log}` placeholder in a macOS command: for installers that write a log file of their own.
pub const INSTALL_LOG: &str = "/var/tmp/testlab-agent/install.log";
/// Everything the install command prints (stdout and stderr), written by the run wrapper.
pub const INSTALL_OUTPUT: &str = "/var/tmp/testlab-agent/install-output.log";
pub const UNINSTALL_LOG: &str = "/var/tmp/testlab-agent/uninstall.log";
/// Where "Collect logs" stages copies before pulling them.
pub const STAGE_DIR: &str = "/var/tmp/testlab-logs";
/// Registration config read by the ControlUp macOS `.pkg` installer. Mode `0600`, deleted
/// immediately after installation finishes.
pub const CONFIG_JSON_PATH: &str = "/tmp/ControlUpEdgeDX.json";
pub const SH: &str = "/bin/sh";
/// Packages, daemons, and log paths belonging to the ControlUp agent (extended regex,
/// case-insensitive; Apple system items `com.apple.*` are excluded separately).
pub const MATCH: &str = "controlup|avacee|sip";
/// Fallback product name when a daemon or app folder is present without a `pkgutil` receipt.
pub const DEFAULT_PRODUCT: &str = "ControlUp Agent Manager";

/// ControlUp's documented silent macOS package install (`docs/controlup-agent-install.md`).
pub const DEFAULT_COMMAND: &str = r#"sudo installer -pkg "{installer}" -target /"#;

pub(super) const PATH: &str =
    "PATH=/usr/local/sbin:/usr/local/bin:/opt/homebrew/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Markers on the first line of each script (tests and fake guests recognize them).
pub const PREPARE_MARKER: &str = "# testlab: macos agent prepare";
pub const SECURE_CONFIG_MARKER: &str = "# testlab: macos agent config secure";
pub const CLEANUP_CONFIG_MARKER: &str = "# testlab: macos agent config cleanup";
pub const RUN_MARKER: &str = "# testlab: macos agent install";
pub const STATUS_MARKER: &str = "# testlab: macos agent status";
pub const UNINSTALL_MARKER: &str = "# testlab: macos agent uninstall";
pub const STAGE_MARKER: &str = "# testlab: macos agent logs stage";
pub const CLEANUP_MARKER: &str = "# testlab: macos agent logs cleanup";

/// `/bin/sh -c <script> sh <args...>`: the args become `$1...` (never interpolated into
/// the script text).
pub fn sh_args(script: &str, args: &[String]) -> Vec<String> {
    let mut v = vec!["-c".to_owned(), script.to_owned(), "sh".to_owned()];
    v.extend(args.iter().cloned());
    v
}

/// The script of a `/bin/sh -c` call and its positional arguments (tests, fake guest).
pub fn script_of<'a>(program: &str, args: &'a [String]) -> Option<(&'a str, &'a [String])> {
    if program != SH || args.len() < 3 || args[0] != "-c" {
        return None;
    }
    Some((args[1].as_str(), &args[3..]))
}

/// Build the `/tmp/ControlUpEdgeDX.json` payload for the ControlUp macOS `.pkg` installer.
///
/// Holds secrets (`tenant`, `code`): never log the returned string.
pub fn config_json(tenant: &str, code: &str, group: Option<&str>) -> LabResult<String> {
    let mut map = serde_json::Map::new();
    map.insert(
        "Tenant".to_owned(),
        serde_json::Value::String(tenant.to_owned()),
    );
    map.insert(
        "Device Registration Code".to_owned(),
        serde_json::Value::String(code.to_owned()),
    );
    if let Some(g) = group.map(str::trim).filter(|g| !g.is_empty()) {
        map.insert(
            "Device Group".to_owned(),
            serde_json::Value::String(g.to_owned()),
        );
    }
    serde_json::to_string(&serde_json::Value::Object(map))
        .map_err(|e| LabError::Other(format!("encode macOS agent config JSON: {e}").into()))
}

/// Does this command invoke macOS's `installer` tool (with or without leading `sudo`/`env`)?
pub fn runs_installer(words: &[String]) -> Option<usize> {
    for (i, w) in words.iter().enumerate() {
        let base = w.rsplit('/').next().unwrap_or(w);
        if base == "sudo" || base == "env" {
            continue;
        }
        return (base == "installer").then_some(i);
    }
    None
}

/// Check a macOS install command (its words, placeholders in place). It runs without a shell,
/// so shell operators are refused; when it runs `installer`, `-pkg` and `-target` must both
/// be present with values.
pub fn check_command(words: &[String]) -> Result<(), String> {
    for w in words {
        if matches!(
            w.as_str(),
            "|" | "||" | "&&" | ";" | "&" | ">" | ">>" | "<" | "2>&1" | "2>"
        ) || w.contains("$(")
            || w.contains('`')
            || w.ends_with(';')
        {
            return Err(format!(
                "it runs without a shell, so \"{w}\" doesn't work; use one command"
            ));
        }
    }
    let Some(pos) = runs_installer(words) else {
        return Ok(());
    };
    let opts = &words[pos + 1..];
    let mut has_pkg = false;
    let mut has_target = false;
    let mut i = 0;
    while i < opts.len() {
        match opts[i].as_str() {
            "-pkg" | "-package" => match opts.get(i + 1) {
                Some(v) if !v.is_empty() && !v.starts_with('-') => {
                    has_pkg = true;
                    i += 2;
                }
                _ => return Err("-pkg needs a package path after it".to_owned()),
            },
            "-target" => match opts.get(i + 1) {
                Some(v) if !v.is_empty() && !v.starts_with('-') => {
                    has_target = true;
                    i += 2;
                }
                _ => return Err("-target needs a target volume after it (e.g. /)".to_owned()),
            },
            _ => i += 1,
        }
    }
    if !has_pkg {
        return Err("it doesn't pass -pkg \"{installer}\"".to_owned());
    }
    if !has_target {
        return Err("it doesn't pass -target /".to_owned());
    }
    Ok(())
}

/// Turn a macOS `installer` command's exit code into plain words. `Ok(())` = installed.
pub fn install_exit(code: i32) -> Result<(), (String, &'static str)> {
    let fail = |what: &str, hint: &'static str| Err((format!("{what} (exit code {code})"), hint));
    match code {
        0 => Ok(()),
        124 | 137 | 143 => fail(
            "The installer was stopped before it finished",
            "Try again; use Collect logs and read install-output.log if it happens again.",
        ),
        125 => fail(
            "Couldn't open the installer's folder in the machine",
            "Check the machine has finished starting, then try again.",
        ),
        126 => fail(
            "The installer couldn't be run",
            "Check the macOS install command and package file on the Agent profiles page.",
        ),
        127 => fail(
            "A program in the install command isn't in the machine",
            "Check the first word of the macOS install command on the Agent profiles page.",
        ),
        _ => fail(
            "The macOS package installer failed",
            "Use Collect logs and read install-output.log for the reason.",
        ),
    }
}
