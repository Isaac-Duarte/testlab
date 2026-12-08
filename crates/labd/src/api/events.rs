//! `GET /api/events`: Server-Sent Events. Each message's data is an [`Event`] JSON object
//! with a `type` field (`job`, `machine`, `machine_deleted`, `resync`) and a `data` body.
//! Members only receive events for jobs/machines they can see.

use std::convert::Infallible;

use axum::extract::State;
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use futures_util::{Stream, StreamExt};
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;

use super::jobs::can_view_job;
use super::machines::load_visible;
use crate::auth::CurrentUser;
use crate::events::Event;
use crate::state::AppState;

async fn visible(st: &AppState, user: &CurrentUser, e: &Event) -> bool {
    if user.is_admin() {
        return true;
    }
    match e {
        Event::Job(j) => can_view_job(st, user, j).await.unwrap_or(false),
        Event::Machine(m) => m.owner_id == user.0.id || load_visible(st, user, m.id).await.is_ok(),
        // Only an id; the client ignores ids it doesn't know.
        Event::MachineDeleted { .. } | Event::Resync => true,
    }
}

#[utoipa::path(get, path = "/api/events", tag = "events",
    responses((status = 200, content_type = "text/event-stream", body = Event,
        description = "Stream of `data: {\"type\": ..., \"data\": ...}` messages")))]
pub async fn events(
    State(st): State<AppState>,
    user: CurrentUser,
) -> Sse<impl Stream<Item = Result<SseEvent, Infallible>>> {
    let rx = st.events.subscribe();
    let shutdown = st.shutdown.clone().cancelled_owned();
    let stream = BroadcastStream::new(rx)
        .then(move |item| {
            let (st, user) = (st.clone(), user.clone());
            async move {
                match item {
                    Ok(e) if visible(&st, &user, &e).await => Some(e),
                    Ok(_) => None,
                    Err(BroadcastStreamRecvError::Lagged(_)) => Some(Event::Resync),
                }
            }
        })
        .filter_map(|e| async move {
            let e = e?;
            let json = serde_json::to_string(&e).ok()?;
            Some(Ok(SseEvent::default().data(json)))
        })
        .take_until(shutdown);
    Sse::new(stream).keep_alive(KeepAlive::default())
}
