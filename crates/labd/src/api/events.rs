//! `GET /api/events`: Server-Sent Events. Each message's data is an [`Event`] JSON object
//! with a `type` field (`job`, `machine`, `machine_deleted`, `resync`) and a `data` body.
//! Everyone sees every machine (ADR-0002 #2); members only get job events for jobs they
//! can see (see [`can_view_job`]).

use std::convert::Infallible;

use axum::extract::State;
use axum::http::{HeaderName, HeaderValue};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;

use super::jobs::can_view_job;
use crate::auth::CurrentUser;
use crate::events::Event;
use crate::state::AppState;

fn visible(user: &CurrentUser, e: &Event) -> bool {
    match e {
        Event::Job(j) => can_view_job(user, j),
        Event::Machine(_) | Event::MachineDeleted { .. } | Event::Resync => true,
    }
}

#[utoipa::path(get, path = "/api/events", tag = "events",
    responses((status = 200, content_type = "text/event-stream", body = Event,
        description = "Stream of `data: {\"type\": ..., \"data\": ...}` messages")))]
pub async fn events(State(st): State<AppState>, user: CurrentUser) -> Response {
    let rx = st.events.subscribe();
    let shutdown = st.shutdown.clone().cancelled_owned();
    let stream = BroadcastStream::new(rx)
        .then(move |item| {
            let user = user.clone();
            let st = st.clone();
            async move {
                match item {
                    // Derived fields (idle countdown) as of now, like GET /api/machines.
                    // Respect API token machine_prefix / non-imported isolation.
                    Ok(Event::Machine(mut m)) => {
                        if user.check_machine_prefix(&m).is_err() {
                            return None;
                        }
                        crate::lifecycle::decorate(&st, &mut m);
                        Some(Event::Machine(m))
                    }
                    Ok(e) if visible(&user, &e) => Some(e),
                    Ok(_) => None,
                    Err(BroadcastStreamRecvError::Lagged(_)) => Some(Event::Resync),
                }
            }
        })
        .filter_map(|e| async move {
            let e = e?;
            let json = serde_json::to_string(&e).ok()?;
            Some(Ok::<_, Infallible>(SseEvent::default().data(json)))
        })
        .take_until(shutdown);
    let mut resp = Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response();
    resp.headers_mut().insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    resp
}
