//! In-process event bus feeding `GET /api/events` (Server-Sent Events).

use tokio::sync::broadcast;

pub use lab_core::Event;

/// Metadata attached to an internal [`Event::MachineDeleted`] envelope so SSE filtering can
/// enforce visibility, API token `machine_prefix`, and imported-VM isolation without changing
/// the wire DTO.
#[derive(Clone, Debug)]
pub struct DeletedMachineMeta {
    pub name: String,
    pub imported: bool,
    pub owner_id: uuid::Uuid,
    pub visibility: lab_core::MachineVisibility,
    pub group_id: Option<uuid::Uuid>,
    pub shared_user_ids: Vec<uuid::Uuid>,
}

/// Internal broadcast envelope carrying an [`Event`] and optional server-side filter metadata.
#[derive(Clone, Debug)]
pub struct EventEnvelope {
    pub event: Event,
    pub deleted_machine: Option<DeletedMachineMeta>,
}

#[derive(Clone)]
pub struct EventBus {
    tx: broadcast::Sender<EventEnvelope>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new(1024)
    }
}

impl EventBus {
    pub fn new(capacity: usize) -> Self {
        Self {
            tx: broadcast::channel(capacity).0,
        }
    }

    pub fn send(&self, event: Event) {
        // No subscribers is fine.
        let _ = self.tx.send(EventEnvelope {
            event,
            deleted_machine: None,
        });
    }

    /// Broadcast [`Event::MachineDeleted`] along with visibility and deleted machine metadata
    /// so SSE subscribers only receive deletions for machines they could see.
    pub fn send_machine_deleted(&self, m: &lab_core::Machine) {
        let _ = self.tx.send(EventEnvelope {
            event: Event::MachineDeleted { id: m.id },
            deleted_machine: Some(DeletedMachineMeta {
                name: m.name.clone(),
                imported: m.imported,
                owner_id: m.owner_id,
                visibility: m.visibility,
                group_id: m.group_id,
                shared_user_ids: m.shares.iter().map(|s| s.user_id).collect(),
            }),
        });
    }

    pub fn subscribe(&self) -> broadcast::Receiver<EventEnvelope> {
        self.tx.subscribe()
    }
}
