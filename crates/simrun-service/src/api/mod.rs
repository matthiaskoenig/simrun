//! The HTTP API of the service, the routes of `simrun.service.app` in axum.
//!
//! Every route needs a bearer token of the tokens file (`crate::auth`); only the
//! files of the web app at `/ui/` (setting `web`) answer without one. The
//! answers are those of the python service: the same bodies (JSON of the
//! pydantic models, the fields in their order), status codes and refusals,
//! `{"detail": "<text>"}` for a refusal of the service (422 with the joined
//! errors of a workflow, 409, 404, 401) and `{"detail": [<errors>]}` for a body
//! or a parameter `FastAPI` refuses. A submission is validated, its resources
//! resolved and its tasks planned on the nodes of the backend, its record
//! (`submitting`) and the settings of every task written, and the rest is the
//! controller's in the background (`Engine::start_submission`).

pub mod archive;
pub mod body;
mod edit_routes;
pub mod events;
#[cfg(test)]
mod fake;
pub mod run_import;
mod runs;
#[cfg(test)]
mod tests;
pub mod views;
mod web;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::DefaultBodyLimit;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, delete, get, post, put};
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::Value as Json;

use crate::auth::{Identity, authenticate};
use crate::edits::EditStore;
use crate::engine::Engine;
use crate::settings::ServiceSettings;
use crate::task_types::TaskTypes;

/// A refusal of a request: its status and the `detail` of its body.
#[derive(Debug, Clone)]
pub struct ApiError {
    /// The status.
    pub status: StatusCode,
    /// The detail, a text or the list of the errors of a validation.
    pub detail: Json,
    /// Headers of the answer, e.g. `WWW-Authenticate`.
    pub headers: Vec<(&'static str, &'static str)>,
}

impl ApiError {
    /// A refusal with a text, `HTTPException(status, detail)`.
    pub fn new(status: u16, detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            detail: Json::String(detail.into()),
            headers: Vec::new(),
        }
    }

    /// A refusal of the validation of `FastAPI`: 422 with the list of the errors.
    pub fn validation(errors: Vec<Json>) -> Self {
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            detail: Json::Array(errors),
            headers: Vec::new(),
        }
    }

    /// An internal error: logged, and answered as Starlette answers an exception.
    pub fn internal(error: &dyn std::fmt::Display) -> Self {
        crate::service_log::error(&format!("an exception in a route: {error}"));
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            detail: Json::Null,
            headers: Vec::new(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if self.status == StatusCode::INTERNAL_SERVER_ERROR && self.detail.is_null() {
            return plain(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error");
        }
        let mut response = json_response(self.status, &serde_json::json!({"detail": self.detail}));
        for (name, value) in self.headers {
            response
                .headers_mut()
                .insert(name, HeaderValue::from_static(value));
        }
        response
    }
}

/// A JSON answer, compact as `FastAPI` writes it.
///
/// # Panics
///
/// Never: an answer is JSON.
pub fn json_response<T: Serialize + ?Sized>(status: StatusCode, value: &T) -> Response {
    let body = serde_json::to_vec(value).expect("an answer serializes");
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

/// A 200 JSON answer.
pub fn ok<T: Serialize + ?Sized>(value: &T) -> Response {
    json_response(StatusCode::OK, value)
}

/// A plain text answer.
pub fn plain(status: StatusCode, text: &str) -> Response {
    let mut response = Response::new(Body::from(text.to_owned()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

/// What the routes work with.
pub struct Service {
    /// The settings.
    pub settings: ServiceSettings,
    /// The records, the controller and the learned resources.
    pub engine: Arc<dyn Engine>,
    /// The task types.
    pub types: Arc<TaskTypes>,
    /// The identities by token.
    pub tokens: IndexMap<String, Identity>,
    /// The edit sessions.
    pub edits: EditStore,
}

impl Service {
    /// The service of settings, an engine and task types.
    ///
    /// # Errors
    ///
    /// The tokens file cannot be read.
    pub fn new(
        settings: ServiceSettings,
        engine: Arc<dyn Engine>,
        types: Arc<TaskTypes>,
    ) -> Result<Self, String> {
        let tokens = crate::auth::load_tokens(&settings.tokens).map_err(|e| e.0)?;
        let edits = EditStore::new(&settings.store);
        Ok(Self {
            settings,
            engine,
            types,
            tokens,
            edits,
        })
    }

    /// The identity of the bearer token of a request.
    ///
    /// # Errors
    ///
    /// A 401 without a valid token.
    pub fn caller(&self, headers: &HeaderMap) -> Result<Identity, ApiError> {
        let given = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .map(|(_, token)| token);
        given
            .and_then(|token| authenticate(&self.tokens, token))
            .cloned()
            .ok_or_else(|| {
                let mut error = ApiError::new(401, "a valid bearer token is required");
                error.headers.push(("www-authenticate", "Bearer"));
                error
            })
    }
}

/// Run blocking work of a route on the blocking pool, as `FastAPI` runs a route
/// which is no coroutine in its thread pool.
pub async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(f)
        .await
        .unwrap_or_else(|e| Err(ApiError::internal(&e)))
}

async fn not_found() -> Response {
    json_response(
        StatusCode::NOT_FOUND,
        &serde_json::json!({"detail": "Not Found"}),
    )
}

async fn method_not_allowed() -> Response {
    json_response(
        StatusCode::METHOD_NOT_ALLOWED,
        &serde_json::json!({"detail": "Method Not Allowed"}),
    )
}

/// A route of the API: its path as axum matches it, its method and its handler.
type Route = (&'static str, &'static str, MethodRouter<Arc<Service>>);

/// The routes of the API, a method each; the paths and methods are the ones of
/// `frontend/src/api/openapi.json` (`tests/contract.rs` compares them, and replays
/// the exchanges of the python service against them).
fn routes() -> Vec<Route> {
    vec![
        ("/validate", "POST", post(runs::validate)),
        ("/task-types", "GET", get(runs::task_types)),
        (
            "/task-types/manifests",
            "GET",
            get(runs::task_type_manifests),
        ),
        (
            "/task-types/{name}/modules/{*file}",
            "GET",
            get(runs::task_type_module),
        ),
        ("/backends", "GET", get(runs::backends)),
        ("/workflows/yaml", "POST", post(runs::workflow_yaml)),
        (
            "/snapshots/{name}/missing",
            "POST",
            post(runs::snapshot_missing),
        ),
        ("/snapshots/{name}", "POST", post(runs::snapshot_upload)),
        ("/estimate/context", "POST", post(runs::estimate_context)),
        ("/estimate", "POST", post(runs::estimate)),
        ("/runs", "POST", post(runs::submit)),
        ("/runs", "GET", get(runs::list_runs)),
        ("/runs/import", "POST", post(run_import::import_run)),
        // `import` is no run: a GET or a DELETE answers as for an unknown run, as
        // `/runs/{run_id}` of the python service does
        ("/runs/import", "GET", get(runs::get_import)),
        ("/runs/import", "DELETE", delete(runs::delete_import)),
        ("/me", "GET", get(runs::me)),
        ("/servers", "GET", get(runs::servers)),
        ("/events", "GET", get(runs::events)),
        ("/runs/{run_id}/events", "GET", get(runs::run_events)),
        (
            "/runs/{run_id}/tasks/{task_id}/workers",
            "GET",
            get(runs::workers),
        ),
        ("/runs/{run_id}", "GET", get(runs::get_run)),
        ("/runs/{run_id}", "DELETE", delete(runs::delete)),
        ("/runs/{run_id}/wait", "GET", get(runs::wait)),
        ("/runs/{run_id}/progress", "GET", get(runs::progress)),
        ("/runs/{run_id}/logs/{task_id}", "GET", get(runs::logs)),
        (
            "/runs/{run_id}/outputs/{task_id}",
            "GET",
            get(runs::outputs),
        ),
        (
            "/runs/{run_id}/outputs/{task_id}/file",
            "GET",
            get(runs::output_file),
        ),
        (
            "/runs/{run_id}/outputs/{task_id}/archive",
            "GET",
            get(runs::output_archive),
        ),
        ("/runs/{run_id}/cancel", "POST", post(runs::cancel)),
        ("/cleanup", "POST", post(runs::cleanup)),
        ("/usage", "GET", get(runs::usage)),
        ("/compare", "POST", post(runs::compare)),
        ("/edits", "POST", post(edit_routes::open_edit)),
        ("/edits", "GET", get(edit_routes::list_edits)),
        ("/edits/{session_id}", "GET", get(edit_routes::get_edit)),
        (
            "/edits/{session_id}/state",
            "PUT",
            put(edit_routes::put_state),
        ),
        (
            "/edits/{session_id}/close",
            "POST",
            post(edit_routes::close_edit),
        ),
        (
            "/edits/{session_id}/requests",
            "GET",
            get(edit_routes::requests),
        ),
        (
            "/edits/{session_id}/requests/{request_id}/result",
            "POST",
            post(edit_routes::result),
        ),
        ("/edits/{session_id}/save", "POST", post(edit_routes::save)),
        ("/edits/{session_id}/run", "POST", post(edit_routes::run)),
        (
            "/edits/{session_id}/events",
            "GET",
            get(edit_routes::events),
        ),
    ]
}

/// The paths and methods of the API, the paths as the document `openapi.json` writes
/// them (`{file}`, not the `{*file}` of axum), in the order of the routes.
pub fn route_table() -> Vec<(String, &'static str)> {
    routes()
        .into_iter()
        .map(|(path, method, _)| (path.replace("{*", "{"), method))
        .collect()
}

/// The routes of the API, and the web app at `/ui/` when the settings name it.
pub fn router(service: Arc<Service>) -> Router {
    let mut app = Router::new();
    for (path, _, route) in routes() {
        app = app.route(path, route);
    }
    if let Some(web) = service.settings.web.clone() {
        app = app.merge(web::router(web));
    }
    app.fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .layer(DefaultBodyLimit::disable())
        .with_state(service)
}
