//! In-process event bus feeding `GET /api/events` (Server-Sent Events).

use lab_core::{Job, Machine};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use utoipa::ToSchema;
use uuid::Uuid;

/// One SSE message. Serialized as `{"type": "job", "data": {...Job}}` etc.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum Event {
    /// A job was created or changed (state, message, progress).
    Job(Job),
    /// A machine was created or its state/IP/metadata changed.
    Machine(Machine),
    /// A machine row was removed.
    MachineDeleted { id: Uuid },
    /// This client fell behind and missed events: refetch everything.
    Resync,
}

#[derive(Clone)]
pub struct EventBus {
    tx: broadcast::Sender<Event>,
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

    pub fn send(&self, e: Event) {
        // No subscribers is fine.
        let _ = self.tx.send(e);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
    }
}
