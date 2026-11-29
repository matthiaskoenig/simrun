//! The routes of the edit sessions of the Editor: the browser opens nothing, the
//! command `simrun edit` opens a session, long-polls its requests and answers
//! them; a save or a run of the browser waits up to [`EDIT_WAIT_S`] for the
//! answer, `503` as soon as the session is no longer connected.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde_json::Value as Json;

use super::body;
use super::runs::WAIT_POLL_S;
use super::{ApiError, Service, blocking, json_response, ok};
use crate::auth::Identity;
use crate::edits::{
    EDIT_WAIT_S, EditError, EditResult, EditSession, EditState, OpenEdit, RequestKind,
    RequestOptions, RunBody, SaveBody,
};

/// The longest long poll of the command of an edit session.
pub const EDIT_POLL_MAX_S: i64 = 30;
/// The refusal of a request to a session whose command is not connected.
pub const NOT_CONNECTED: &str = "the machine of the session is not connected";

type Shared = State<Arc<Service>>;

fn internal(error: &EditError) -> ApiError {
    ApiError::internal(error)
}

impl Service {
    /// The session; 404 when unknown, 403 when `owned` and not the caller's.
    fn own_edit(
        &self,
        session_id: &str,
        caller: &Identity,
        owned: bool,
    ) -> Result<EditSession, ApiError> {
        let session = self.edits.read(session_id).map_err(|e| match e {
            EditError::Unknown(_) => {
                ApiError::new(404, format!("unknown edit session {session_id}"))
            }
            other => internal(&other),
        })?;
        if owned && session.owner != caller.owner {
            return Err(ApiError::new(
                403,
                "only the owner of the session may do this",
            ));
        }
        Ok(session)
    }
}

fn mutated(found: Result<EditSession, EditError>, session_id: &str) -> Result<Response, ApiError> {
    match found {
        Ok(session) => Ok(ok(&session)),
        Err(EditError::Unknown(_)) => Err(ApiError::new(
            404,
            format!("unknown edit session {session_id}"),
        )),
        Err(other) => Err(internal(&other)),
    }
}

pub(super) async fn open_edit(
    State(s): Shared,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Response, ApiError> {
    let found = body::decode(&bytes)?;
    let caller = s.caller(&headers)?;
    let request: OpenEdit = body::model("OpenEdit", found.as_ref())?;
    blocking(move || {
        let session = s.edits.open(&caller, request).map_err(|e| internal(&e))?;
        Ok(json_response(StatusCode::CREATED, &session))
    })
    .await
}

pub(super) async fn list_edits(State(s): Shared, headers: HeaderMap) -> Result<Response, ApiError> {
    let caller = s.caller(&headers)?;
    blocking(move || Ok(ok(&s.edits.list(&caller.owner)))).await
}

pub(super) async fn get_edit(
    State(s): Shared,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let caller = s.caller(&headers)?;
    blocking(move || Ok(ok(&s.own_edit(&id, &caller, false)?))).await
}

pub(super) async fn put_state(
    State(s): Shared,
    Path(id): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Response, ApiError> {
    let found = body::decode(&bytes)?;
    let caller = s.caller(&headers)?;
    let state: EditState = body::model("EditState", found.as_ref())?;
    blocking(move || {
        s.own_edit(&id, &caller, true)?;
        mutated(s.edits.update(&id, state), &id)
    })
    .await
}

pub(super) async fn close_edit(
    State(s): Shared,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let caller = s.caller(&headers)?;
    blocking(move || {
        s.own_edit(&id, &caller, true)?;
        mutated(s.edits.close(&id), &id)
    })
    .await
}

pub(super) async fn requests(
    State(s): Shared,
    Path(id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    let caller = s.caller(&headers)?;
    let schema = serde_json::json!({"type": "number", "minimum": 0, "maximum": EDIT_POLL_MAX_S, "default": 20.0});
    let timeout = body::query(&q, "timeout", &schema)
        .map_err(|e| ApiError::validation(e.0))?
        .and_then(|v| v.as_f64())
        .unwrap_or(20.0);
    let deadline = Instant::now() + Duration::from_secs_f64(timeout);
    {
        let (s, id) = (s.clone(), id.clone());
        blocking(move || {
            s.own_edit(&id, &caller, true)?;
            s.edits.seen(&id).map_err(|e| internal(&e))?;
            Ok(())
        })
        .await?;
    }
    loop {
        let (store, sid) = (s.clone(), id.clone());
        let found = blocking(move || Ok(store.edits.requests(&sid))).await?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if !found.is_empty() || remaining.is_zero() {
            let (store, sid) = (s.clone(), id.clone());
            blocking(move || store.edits.seen(&sid).map(|_| ()).map_err(|e| internal(&e))).await?;
            return Ok(ok(&found));
        }
        // a command which went away drops the connection, which drops this future
        tokio::time::sleep(remaining.min(Duration::from_secs_f64(WAIT_POLL_S))).await;
    }
}

pub(super) async fn result(
    State(s): Shared,
    Path((id, request_id)): Path<(String, String)>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Response, ApiError> {
    let found = body::decode(&bytes)?;
    let caller = s.caller(&headers)?;
    let result: EditResult = body::model("EditResult", found.as_ref())?;
    if !result.ok && !(400..=599).contains(&result.status) {
        let input = found.unwrap_or(Json::Null);
        return Err(ApiError::validation(vec![serde_json::json!({
            "type": "value_error",
            "loc": ["body"],
            "msg": format!("Value error, a refusal needs a 4xx or 5xx status, not {}", result.status),
            "input": input,
        })]));
    }
    blocking(move || {
        s.own_edit(&id, &caller, true)?;
        match s.edits.answer(&id, &request_id, &result) {
            // without a body, and with the media type of JSON as `FastAPI` answers it
            Ok(()) => Ok(Response::builder()
                .status(StatusCode::NO_CONTENT)
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::empty())
                .expect("a response")),
            Err(EditError::Unknown(_)) => {
                Err(ApiError::new(404, format!("unknown request {request_id}")))
            }
            Err(other) => Err(internal(&other)),
        }
    })
    .await
}

/// The refusal of the command: a conflict (409) and a refusal of the workflow
/// (422) go to the browser as they are, any other status is the command's
/// trouble with the service, a 502.
fn refused(result: &EditResult) -> ApiError {
    let status = if result.status == 409 || result.status == 422 {
        result.status as u16
    } else {
        502
    };
    ApiError::new(status, result.detail.clone())
}

/// Wait for the answer of the command to a request, then drop the request.
async fn ask(s: &Arc<Service>, session_id: &str, request_id: &str) -> Result<EditResult, ApiError> {
    let deadline = Instant::now() + Duration::from_secs_f64(EDIT_WAIT_S);
    let answer = async {
        loop {
            let (store, sid, rid) = (s.clone(), session_id.to_owned(), request_id.to_owned());
            let (result, session) = blocking(move || {
                let session = store.edits.read(&sid).map_err(|e| match e {
                    EditError::Unknown(_) => ApiError::new(404, "the edit session is gone"),
                    other => internal(&other),
                })?;
                let result = store.edits.result(&sid, &rid).map_err(|e| internal(&e))?;
                Ok((result, session))
            })
            .await?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if let Some(result) = result {
                return Ok(result);
            }
            if !session.connected {
                return Err(ApiError::new(503, NOT_CONNECTED));
            }
            if remaining.is_zero() {
                return Err(ApiError::new(
                    503,
                    "the machine of the session did not answer",
                ));
            }
            tokio::time::sleep(remaining.min(Duration::from_secs_f64(WAIT_POLL_S))).await;
        }
    };
    let found = answer.await;
    let (store, sid, rid) = (s.clone(), session_id.to_owned(), request_id.to_owned());
    let _ = blocking(move || {
        store.edits.drop_request(&sid, &rid);
        Ok(())
    })
    .await;
    found
}

/// [`ask`] in a task of its own, so a browser which goes away does not leave the
/// request behind: it is dropped once answered or given up, as the python
/// service finishes a route whose client went away.
async fn ask_to_the_end(
    s: &Arc<Service>,
    session_id: &str,
    request_id: &str,
) -> Result<EditResult, ApiError> {
    let (s, sid, rid) = (s.clone(), session_id.to_owned(), request_id.to_owned());
    tokio::spawn(async move { ask(&s, &sid, &rid).await })
        .await
        .unwrap_or_else(|e| Err(ApiError::internal(&e)))
}

pub(super) async fn save(
    State(s): Shared,
    Path(id): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Response, ApiError> {
    let found = body::decode(&bytes)?;
    let caller = s.caller(&headers)?;
    let body: SaveBody = body::model("SaveBody", found.as_ref())?;
    let request = {
        let (s, id, body) = (s.clone(), id.clone(), body.clone());
        blocking(move || {
            let session = s.own_edit(&id, &caller, true)?;
            if !session.connected {
                return Err(ApiError::new(503, NOT_CONNECTED));
            }
            let options = RequestOptions {
                base: body.base,
                force: body.force,
                ..RequestOptions::default()
            };
            s.edits
                .add_request(&id, RequestKind::Save, body.workflow, options)
                .map_err(|e| internal(&e))
        })
        .await?
    };
    let result = ask_to_the_end(&s, &id, &request.id).await?;
    if !result.ok {
        return Err(refused(&result));
    }
    blocking(move || mutated(s.edits.saved(&id, body.workflow, result.file_sha256), &id)).await
}

pub(super) async fn run(
    State(s): Shared,
    Path(id): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Response, ApiError> {
    let found = body::decode(&bytes)?;
    let caller = s.caller(&headers)?;
    let body: RunBody = body::model("RunBody", found.as_ref())?;
    let request = {
        let (s, id) = (s.clone(), id.clone());
        blocking(move || {
            let session = s.own_edit(&id, &caller, true)?;
            if !session.connected {
                return Err(ApiError::new(503, NOT_CONNECTED));
            }
            let options = RequestOptions {
                group: body.group,
                split: body.split,
                reserve: body.reserve,
                ..RequestOptions::default()
            };
            s.edits
                .add_request(&id, RequestKind::Run, body.workflow, options)
                .map_err(|e| internal(&e))
        })
        .await?
    };
    let result = ask_to_the_end(&s, &id, &request.id).await?;
    if !result.ok {
        return Err(refused(&result));
    }
    let run = result
        .run
        .ok_or_else(|| ApiError::new(502, "the machine of the session sent no run"))?;
    Ok(ok(&run))
}

pub(super) async fn events(
    State(s): Shared,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let caller = s.caller(&headers)?;
    {
        let (s, id) = (s.clone(), id.clone());
        blocking(move || s.own_edit(&id, &caller, false).map(|_| ())).await?;
    }
    let (poll, max) = (s.settings.events_poll_s, s.settings.events_max_s);
    Ok(super::events::stream(
        move || {
            let session = s
                .edits
                .read(&id)
                .map_err(|_| "the edit session is gone".to_owned())?;
            let mut events = indexmap::IndexMap::new();
            events.insert(
                "edit".to_owned(),
                serde_json::to_string(&session).map_err(|e| e.to_string())?,
            );
            Ok((events, false))
        },
        poll,
        max,
    ))
}
