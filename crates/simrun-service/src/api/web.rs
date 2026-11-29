//! The built web app at `/ui/`, without a token, as Starlette's `StaticFiles` with
//! `html=True` serves it: `index.html` of a directory, `/ui` redirected to
//! `/ui/`, `404.html` (or `Not Found`) for a missing file. Every file is served
//! cross-origin isolated ([`ISOLATION`]), as `simrun.service.app` serves it, so
//! that the web workers of the browser backend can block (`Atomics.wait`).

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::Path as UrlPath;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::get;

use super::{Service, plain};

fn content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|x| x.to_str())
        .unwrap_or_default()
    {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "ico" => "image/vnd.microsoft.icon",
        "webp" => "image/webp",
        "wasm" => "application/wasm",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "txt" => "text/plain; charset=utf-8",
        "webmanifest" => "application/manifest+json",
        _ => "application/octet-stream",
    }
}

/// The headers which make the page of the app cross-origin isolated: a unit
/// which sleeps in a web worker waits with `Atomics.wait` on a
/// `SharedArrayBuffer`, which only an isolated page has.
pub const ISOLATION: [(&str, &str); 2] = [
    ("cross-origin-opener-policy", "same-origin"),
    ("cross-origin-embedder-policy", "require-corp"),
];

fn file(path: &Path, status: StatusCode) -> Option<Response> {
    let data = std::fs::read(path).ok()?;
    let mut response = Response::new(Body::from(data));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type(path)),
    );
    for (name, value) in ISOLATION {
        response
            .headers_mut()
            .insert(name, HeaderValue::from_static(value));
    }
    Some(response)
}

/// The file of a path below the root, None for a path which leaves it.
fn resolve(root: &Path, rel: &str) -> Option<PathBuf> {
    let mut path = root.to_path_buf();
    for component in Path::new(rel).components() {
        match component {
            Component::Normal(part) => path.push(part),
            Component::CurDir => {}
            _ => return None,
        }
    }
    let resolved = path.canonicalize().ok()?;
    let top = root.canonicalize().ok()?;
    resolved.starts_with(&top).then_some(resolved)
}

fn serve(root: &Path, rel: &str) -> Response {
    if let Some(found) = resolve(root, rel) {
        let target = if found.is_dir() {
            found.join("index.html")
        } else {
            found
        };
        if target.is_file()
            && let Some(response) = file(&target, StatusCode::OK)
        {
            return response;
        }
    }
    file(&root.join("404.html"), StatusCode::NOT_FOUND)
        .unwrap_or_else(|| plain(StatusCode::NOT_FOUND, "Not Found"))
}

/// The routes of the web app in a directory.
pub fn router(root: PathBuf) -> Router<Arc<Service>> {
    let root = Arc::new(root);
    let files = Arc::clone(&root);
    let index = Arc::clone(&root);
    Router::new()
        .route(
            "/ui",
            get(|| async {
                Response::builder()
                    .status(StatusCode::TEMPORARY_REDIRECT)
                    .header(header::LOCATION, "/ui/")
                    .body(Body::empty())
                    .expect("a redirect")
            }),
        )
        .route("/ui/", get(move || async move { serve(&index, "") }))
        .route(
            "/ui/{*path}",
            get(move |UrlPath(rel): UrlPath<String>| async move { serve(&files, &rel) }),
        )
}
