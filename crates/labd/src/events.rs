//! In-process event bus feeding `GET /api/events` (Server-Sent Events).

use tokio::sync::broadcast;

pub use lab_core::Event;

/// Metadata attached to an internal [`Event::MachineDeleted`] envelope so SSE filtering can
/// enforce API token `machine_prefix` and imported-VM isolation without changing the wire DTO.
#[derive(Clone, Debug)]
pub struct DeletedMachineMeta {
    pub name: String,
    pub imported: bool,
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

    /// Broadcast [`Event::MachineDeleted`] along with the deleted machine's name and imported
    /// flag so SSE subscribers can filter it per API token `machine_prefix` and imported rules.
    pub fn send_machine_deleted(&self, m: &lab_core::Machine) {
        let _ = self.tx.send(EventEnvelope {
            event: Event::MachineDeleted { id: m.id },
            deleted_machine: Some(DeletedMachineMeta {
                name: m.name.clone(),
                imported: m.imported,
            }),
        });
    }

    pub fn subscribe(&self) -> broadcast::Receiver<EventEnvelope> {
        self.tx.subscribe()
    }
}
