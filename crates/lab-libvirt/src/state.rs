//! Mapping libvirt domain states and reasons to [`MachineState`].

use lab_core::{LabResult, MachineState};
use virt::domain::{
    Domain, DomainPausedReason, DomainState, DomainStateEnum, DomainStateReason,
    DomainStateReasonEnum,
};
use virt::enumutil::Enum;

use crate::error::from_virt;

/// Map a libvirt domain state and reason pair to the provider-agnostic [`MachineState`].
pub fn map_state(state: DomainStateEnum, reason: DomainStateReasonEnum) -> MachineState {
    match state {
        Enum::Known(DomainState::Running) | Enum::Known(DomainState::Blocked) => {
            MachineState::Running
        }
        Enum::Known(DomainState::Paused) => match reason {
            Enum::Known(DomainStateReason::Paused(Enum::Known(DomainPausedReason::StartingUp))) => {
                MachineState::Starting
            }
            Enum::Known(DomainStateReason::Paused(Enum::Known(
                DomainPausedReason::ShuttingDown,
            ))) => MachineState::Stopping,
            _ => MachineState::Paused,
        },
        Enum::Known(DomainState::PMSuspended) => MachineState::Paused,
        Enum::Known(DomainState::Shutdown) => MachineState::Stopping,
        Enum::Known(DomainState::Shutoff) => MachineState::Stopped,
        Enum::Known(DomainState::Crashed) => MachineState::Error,
        Enum::Known(DomainState::NoState) | Enum::Unknown(_) => MachineState::Unknown,
    }
}

/// Query `dom`'s current state from libvirt and convert it to [`MachineState`].
pub(crate) fn domain_state(dom: &Domain, name: &str) -> LabResult<MachineState> {
    let (s, r) = dom
        .state()
        .map_err(|e| from_virt(e, &format!("read the state of '{name}'")))?;
    Ok(map_state(s, r))
}

#[cfg(test)]
mod tests {
    use super::*;
    use virt::domain::{DomainShutoffReason, DomainShutoffReasonEnum};

    #[test]
    fn state_mapping() {
        use Enum::Known as k;
        use virt::domain::DomainRunningReason as RR;
        assert_eq!(
            map_state(
                k(DomainState::Running),
                k(DomainStateReason::Running(k(RR::Booted)))
            ),
            MachineState::Running
        );
        assert_eq!(
            map_state(k(DomainState::Blocked), Enum::Unknown(0)),
            MachineState::Running
        );
        let shutoff: DomainShutoffReasonEnum = k(DomainShutoffReason::Destroyed);
        assert_eq!(
            map_state(
                k(DomainState::Shutoff),
                k(DomainStateReason::Shutoff(shutoff))
            ),
            MachineState::Stopped
        );
        assert_eq!(
            map_state(
                k(DomainState::Paused),
                k(DomainStateReason::Paused(k(DomainPausedReason::User)))
            ),
            MachineState::Paused
        );
        assert_eq!(
            map_state(
                k(DomainState::Paused),
                k(DomainStateReason::Paused(k(DomainPausedReason::StartingUp)))
            ),
            MachineState::Starting
        );
        assert_eq!(
            map_state(k(DomainState::Shutdown), Enum::Unknown(0)),
            MachineState::Stopping
        );
        assert_eq!(
            map_state(k(DomainState::Crashed), Enum::Unknown(0)),
            MachineState::Error
        );
        assert_eq!(
            map_state(k(DomainState::PMSuspended), Enum::Unknown(0)),
            MachineState::Paused
        );
        assert_eq!(
            map_state(k(DomainState::NoState), Enum::Unknown(0)),
            MachineState::Unknown
        );
        assert_eq!(
            map_state(Enum::Unknown(99), Enum::Unknown(0)),
            MachineState::Unknown
        );
    }
}
