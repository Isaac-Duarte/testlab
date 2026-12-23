//! `GET /api/events`: Server-Sent Events. Each message's data is an [`Event`] JSON object
//! with a `type` field (`job`, `machine`, `machine_deleted`, `resync`) and a `data` body.
//! Everyone sees every machine (ADR-0002 #2); members only get job events for jobs they
//! can see (see [`crate::api::jobs::can_view_job_async`]).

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

use super::jobs::{can_view_job_async, check_job_token_access};
use crate::auth::{AuthMethod, CurrentUser};
use crate::events::{DeletedMachineMeta, Event};
use crate::hardening::service_unavailable_json;
use crate::services::machines::{can_view_machine, decorate_for_user};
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
    let Some(meta) = meta else {
        // Without deleted-machine metadata we cannot verify visibility or token prefix;
        // fail closed unless operator/admin with a human session.
        return user.is_operator_or_admin()
            && !matches!(user.auth_method(), AuthMethod::ApiToken(_));
    };
    if let AuthMethod::ApiToken(claims) = user.auth_method() {
        if meta.imported {
            return false;
        }
        if let Some(prefix) = &claims.machine_prefix
            && !meta.name.starts_with(prefix)
        {
            return false;
        }
    }
    if user.is_operator_or_admin() || meta.owner_id == user.0.id {
        return true;
    }
    if meta.visibility == lab_core::MachineVisibility::Everyone {
        return true;
    }
    if meta.visibility == lab_core::MachineVisibility::Group
        && meta.group_id.is_some_and(|gid| user.in_group(gid))
    {
        return true;
    }
    meta.shared_user_ids.contains(&user.0.id)
}

/// Stream live machine and job updates over Server-Sent Events (filtered by caller permissions and token prefix).
#[utoipa::path(get, path = "/events", tag = "events", responses((status = 200, content_type = "text/event-stream", body = Event, description = "Stream of `data: {\"type\": ..., \"data\": ...}` messages")))]
pub async fn events(State(st): State<AppState>, user: CurrentUser) -> Response {
    let Ok(permit) = st.sse_concurrency.clone().try_acquire_owned() else {
        return service_unavailable_json(
            "Too many active event streams",
            "Close unused Testlab tabs or try again shortly.",
        );
    };
    let rx = st.events.subscribe();
    let shutdown_token = st.shutdown.clone();
    let revoked = crate::auth::watch_auth_revoked(&st, &user);
    let stop = async move {
        tokio::select! {
            () = shutdown_token.cancelled() => {}
            () = revoked => {}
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
                            if user.check_machine_prefix(&m).is_err()
                                || !can_view_machine(&user, &m)
                            {
                                return None;
                            }
                            decorate_for_user(&st, &user, &mut m);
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
                            if !can_view_job_async(&st, &user, &j).await {
                                return None;
                            }
                            if check_job_token_access(&st, &user, &j).await.is_err() {
                                return None;
                            }
                            Some(Event::Job(j))
                        }
                        Event::Node(mut n) => {
                            crate::api::nodes::redact_node_info(
                                &mut n,
                                crate::wifi::has_fleet_domain_visibility(&user),
                            );
                            Some(Event::Node(n))
                        }
                        Event::NodeRollout(r) => Some(Event::NodeRollout(r)),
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use axum::extract::State;
    use lab_core::TokenScope;

    use super::*;
    use crate::auth::{AuthMethod, CurrentUser, TokenClaims};
    use crate::capacity::FixedProbe;
    use crate::config::Config;
    use crate::db::{self, TestDb};
    use crate::images::FakeImages;
    use crate::providers::NodeRegistry;
    use crate::secrets::SecretBox;
    use crate::state::Deps;
    use crate::test_support::{HeaderIdentity, roomy_host};

    #[tokio::test]
    async fn sse_stream_closes_on_local_session_disable_and_api_token_revoke() {
        let tdb = TestDb::create().await.unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let st = AppState::try_new(Deps {
            config: Config {
                data_dir: tmp.path().to_path_buf(),
                ..Config::default()
            },
            db: tdb.pool.clone(),
            nodes: Arc::new(NodeRegistry::new()),
            auth: Arc::new(HeaderIdentity),
            probe: Arc::new(FixedProbe::new(roomy_host())),
            images: Arc::new(FakeImages),
            secrets: Arc::new(SecretBox::ephemeral()),
        })
        .unwrap();

        let (user, _) = db::upsert_user(&tdb, "stream@example.com", "Stream User")
            .await
            .unwrap();

        // 1. LocalSession user SSE stream terminates promptly on `revoke_user`.
        let local_resp = events(
            State(st.clone()),
            CurrentUser::new(
                user.clone(),
                AuthMethod::LocalSession {
                    session_id: uuid::Uuid::new_v4(),
                },
            ),
        )
        .await;
        let mut local_body = local_resp.into_body().into_data_stream();
        st.session_revocations.revoke_user(user.id);
        tokio::time::timeout(Duration::from_secs(2), async {
            while local_body.next().await.is_some() {}
        })
        .await
        .expect("LocalSession SSE stream must close when user is disabled");

        // 2. API token SSE stream terminates promptly on `db::revoke_token`.
        let (tok, _) =
            db::create_token(&tdb, user.id, "events-tok", &[TokenScope::Read], None, None)
                .await
                .unwrap();
        let tok_resp = events(
            State(st.clone()),
            CurrentUser::new(
                user.clone(),
                AuthMethod::ApiToken(TokenClaims {
                    id: tok.id,
                    name: tok.name.clone(),
                    token_prefix: tok.token_prefix.clone(),
                    scopes: tok.scopes.clone(),
                    machine_prefix: None,
                    allowed_secret_refs: None,
                }),
            ),
        )
        .await;
        let mut tok_body = tok_resp.into_body().into_data_stream();
        assert!(db::revoke_token(&tdb, tok.id).await.unwrap());
        tokio::time::timeout(Duration::from_secs(2), async {
            while tok_body.next().await.is_some() {}
        })
        .await
        .expect("API token SSE stream must close when token is revoked");
    }
}
