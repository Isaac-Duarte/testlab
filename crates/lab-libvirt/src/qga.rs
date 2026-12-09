//! QEMU guest agent transport over libvirt's `virDomainQemuAgentCommand`.
//!
//! Bridges the pure QGA protocol logic in [`crate::agent`] to a live libvirt [`Domain`],
//! translating missing/disconnected agent errors into an actionable hint.

use lab_core::{LabError, LabResult};
use serde_json::Value;
use virt::domain::Domain;

use crate::agent;
use crate::error::from_virt;

/// [`agent::AgentTransport`] backed by a running libvirt [`Domain`].
pub(crate) struct DomainAgent<'a> {
    pub(crate) dom: &'a Domain,
    pub(crate) timeout_secs: i32,
}

impl agent::AgentTransport for DomainAgent<'_> {
    fn call(&self, execute: &str, arguments: Option<Value>) -> LabResult<Value> {
        let cmd = agent::command_json(execute, arguments);
        let reply = self
            .dom
            .qemu_agent_command(&cmd, self.timeout_secs, 0)
            .map_err(|e| {
                // libvirt reports "agent not configured" as OperationInvalid and
                // "not connected" as AgentUnresponsive; both mean the guest agent is absent.
                let m = e.message().to_owned();
                if m.contains("guest agent is not") || m.contains("agent is not connected") {
                    LabError::backend(
                        format!("the QEMU guest agent is not running in this VM ({m})"),
                        Some(agent::AGENT_HINT),
                    )
                } else {
                    from_virt(&e, &format!("run {execute} in the guest"))
                }
            })?;
        agent::parse_reply(execute, &reply)
    }
}
