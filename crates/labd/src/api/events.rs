//! `GET /api/events`: Server-Sent Events. Each message's data is an [`Event`] JSON object
//! with a `type` field (`job`, `machine`, `machine_deleted`, `resync`) and a `data` body.
//! Everyone sees every machine (ADR-0002 #2); members only get job events for jobs they
//! can see (see [`can_view_job`]).

use std::convert::Infallible;
use std::pin::Pin;
use std::task::{Context, Poll};

use axum::extract::State;
use axum::http::{HeaderName, HeaderValue};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::{Stream, StreamExt};
use tokio::sync::OwnedSemaphorePermit;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;

use super::jobs::{can_view_job, check_job_token_access};
use crate::auth::{AuthMethod, CurrentUser};
use crate::events::{DeletedMachineMeta, Event};
use crate::hardening::service_unavailable_json;
use crate::state::AppState;

/// Wrapper holding a concurrency semaphore permit for the exact lifetime of an SSE stream.
struct PermitStream<S> {
    inner: Pin<Box<S>>,
    _permit: OwnedSemaphorePermit,
}

impl<S: Stream> Stream for PermitStream<S> {
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

fn can_view_deleted_machine(user: &CurrentUser, meta: Option<&DeletedMachineMeta>) -> bool {
    let AuthMethod::ApiToken(claims) = user.auth_method() else {
        return true;
    };
    let Some(meta) = meta else {
        // Without deleted-machine metadata we cannot verify non-imported or prefix ownership;
        // fail closed for API tokens.
        return false;
    };
    if meta.imported {
        return false;
    }
    if let Some(prefix) = &claims.machine_prefix
        && !meta.name.starts_with(prefix)
    {
        return false;
    }
    true
}

#[utoipa::path(get, path = "/api/events", tag = "events",
    responses((status = 200, content_type = "text/event-stream", body = Event,
        description = "Stream of `data: {\"type\": ..., \"data\": ...}` messages")))]
pub async fn events(State(st): State<AppState>, user: CurrentUser) -> Response {
    let Ok(permit) = st.sse_concurrency.clone().try_acquire_owned() else {
        return service_unavailable_json(
            "Too many active event streams",
            "Close unused Testlab tabs or try again shortly.",
        );
    };
    let rx = st.events.subscribe();
    let shutdown_token = st.shutdown.clone();
    let revoked_fut = user
        .session_id()
        .map(|sid| st.session_revocations.watch_revoked(user.0.id, sid));
    let stop = async move {
        if let Some(revoked) = revoked_fut {
            tokio::select! {
                () = shutdown_token.cancelled() => {}
                () = revoked => {}
            }
        } else {
            shutdown_token.cancelled().await;
        }
    };
    let stream = BroadcastStream::new(rx)
        .then(move |item| {
            let user = user.clone();
            let st = st.clone();
            async move {
                match item {
                    // Derived fields (idle countdown) as of now, like GET /api/machines.
                    // Respect API token machine_prefix / non-imported isolation.
                    Ok(env) => match env.event {
                        Event::Machine(mut m) => {
                            if user.check_machine_prefix(&m).is_err() {
                                return None;
                            }
                            crate::lifecycle::decorate(&st, &mut m);
                            Some(Event::Machine(m))
                        }
                        Event::MachineDeleted { id } => {
                            if can_view_deleted_machine(&user, env.deleted_machine.as_ref()) {
                                Some(Event::MachineDeleted { id })
                            } else {
                                None
                            }
                        }
                        Event::Job(j) => {
                            if !can_view_job(&user, &j) {
                                return None;
                            }
                            if check_job_token_access(&st, &user, &j).await.is_err() {
                                return None;
                            }
                            Some(Event::Job(j))
                        }
                        Event::Resync => Some(Event::Resync),
                    },
                    Err(BroadcastStreamRecvError::Lagged(_)) => Some(Event::Resync),
                }
            }
        })
        .filter_map(|e| async move {
            let e = e?;
            let json = serde_json::to_string(&e).ok()?;
            Some(Ok::<_, Infallible>(SseEvent::default().data(json)))
        })
        .take_until(stop);
    let stream = PermitStream {
        inner: Box::pin(stream),
        _permit: permit,
    };
    let mut resp = Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response();
    resp.headers_mut().insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    resp
}
