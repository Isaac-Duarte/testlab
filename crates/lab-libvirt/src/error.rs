//! Mapping libvirt errors to [`LabError`]s with newcomer-friendly hints.

use lab_core::LabError;
use virt::enumutil::Enum;
use virt::error::{Error as VirtError, ErrorNumber};

use crate::agent::AGENT_HINT;

pub const CONNECT_HINT: &str = "Make sure libvirt is running (`systemctl status libvirtd`) and \
    that the user running labd is in the 'libvirt' group (log out and back in after adding it).";

const GENERIC_HINT: &str = "See `journalctl -u libvirtd` on the host for details, or ask an admin.";

/// Convert a libvirt error. `what` describes the attempted action, e.g. "start tl-x".
pub(crate) fn from_virt(e: &VirtError, what: &str) -> LabError {
    let msg = format!("could not {what}: {}", e.message());
    let Enum::Known(code) = e.code() else {
        return LabError::backend(msg, Some(GENERIC_HINT));
    };
    match code {
        ErrorNumber::NoDomain => LabError::not_found("machine"),
        ErrorNumber::NoDomainSnapshot => LabError::not_found("snapshot"),
        ErrorNumber::AgentUnresponsive | ErrorNumber::AgentUnsynced => LabError::backend(
            format!("the guest agent inside the VM is not running ({what})"),
            Some(AGENT_HINT),
        ),
        ErrorNumber::AgentCommandTimeout => LabError::backend(
            format!("the guest agent did not answer in time ({what})"),
            Some("The VM may be busy or still booting. Wait a minute and try again."),
        ),
        ErrorNumber::AgentCommandFailed => LabError::backend(
            msg,
            Some("The guest refused the request: check the path or command exists inside the VM."),
        ),
        ErrorNumber::OperationInvalid => {
            let m = e.message();
            let hint = if m.contains("not running") {
                "Start the machine first."
            } else if m.contains("already running") || m.contains("is already active") {
                "The machine is already running."
            } else if m.contains("guest agent is not configured") {
                "This VM has no guest-agent channel; add one in virt-manager (Add Hardware > Channel > org.qemu.guest_agent.0)."
            } else {
                "The machine is not in a state that allows this right now; refresh and try again."
            };
            LabError::invalid(msg, Some(hint))
        }
        ErrorNumber::NoConnect
        | ErrorNumber::InvalidConn
        | ErrorNumber::AuthFailed
        | ErrorNumber::AuthUnavailable
        | ErrorNumber::AccessDenied
        | ErrorNumber::OperationDenied
        | ErrorNumber::Rpc => LabError::backend(msg, Some(CONNECT_HINT)),
        ErrorNumber::DomExist => LabError::invalid(
            msg,
            Some("A machine with that name already exists; pick another name."),
        ),
        ErrorNumber::NoNetwork => LabError::invalid(
            msg,
            Some("Create the libvirt network or pick an existing one (`virsh net-list --all`)."),
        ),
        ErrorNumber::OperationUnsupported | ErrorNumber::ConfigUnsupported => LabError::backend(
            msg,
            Some("This VM's configuration doesn't support that operation."),
        ),
        ErrorNumber::OperationTimeout | ErrorNumber::ResourceBusy => LabError::backend(
            msg,
            Some("libvirt is busy with another job on this machine; try again in a moment."),
        ),
        _ => {
            let m = e.message();
            if m.contains("Cannot allocate memory") {
                LabError::Capacity {
                    message: msg,
                    hint: Some("Stop another machine or pick a smaller size.".into()),
                }
            } else if m.contains("No space left on device") || m.contains("ENOSPC") {
                LabError::Capacity {
                    message: msg,
                    hint: Some("Free disk space on the host and try again.".into()),
                }
            } else {
                LabError::backend(msg, Some(GENERIC_HINT))
            }
        }
    }
}
