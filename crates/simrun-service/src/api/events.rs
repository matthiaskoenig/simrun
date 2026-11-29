//! The event streams of the API (`/events`, `/runs/{id}/events`, the events of an
//! edit session): server-sent events of JSON lines, each sent at the start and
//! whenever it changed, a keep-alive comment after [`KEEP_ALIVE_S`] seconds
//! without one, and the end once the state is complete, after `events_max_s`
//! seconds (the client reconnects) or when the client went away.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use bytes::Bytes;
use indexmap::IndexMap;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

/// Seconds without an event after which a keep-alive comment is sent.
pub const KEEP_ALIVE_S: f64 = 15.0;

/// The events of a tick by name with their JSON text, and whether the stream is
/// complete after them; an error ends the stream.
pub type Tick = Result<(IndexMap<String, String>, bool), String>;

/// One server-sent event; `data` is a single line of JSON.
pub fn sse(event: &str, data: &str) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

/// The response of a stream whose events `compute` returns, computed in a
/// blocking thread every `poll_s` seconds.
pub fn stream<F>(compute: F, poll_s: f64, max_s: f64) -> Response
where
    F: Fn() -> Tick + Send + Sync + 'static,
{
    let (sender, receiver) = mpsc::channel::<Result<Bytes, std::io::Error>>(16);
    let compute = Arc::new(compute);
    tokio::spawn(async move {
        let started = Instant::now();
        let mut last_sent = Instant::now();
        let mut sent: IndexMap<String, String> = IndexMap::new();
        loop {
            let tick = {
                let compute = Arc::clone(&compute);
                tokio::task::spawn_blocking(move || compute()).await
            };
            let (events, complete) = match tick {
                Ok(Ok(found)) => found,
                Ok(Err(error)) => {
                    crate::service_log::info(&format!("an event stream ends: {error}"));
                    return;
                }
                Err(_) => {
                    crate::service_log::warning("an event stream ends, its state cannot be read");
                    return;
                }
            };
            for (event, data) in events {
                if sent.get(&event) != Some(&data) {
                    if sender
                        .send(Ok(Bytes::from(sse(&event, &data))))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    sent.insert(event, data);
                    last_sent = Instant::now();
                }
            }
            if complete || started.elapsed().as_secs_f64() >= max_s {
                return;
            }
            if last_sent.elapsed().as_secs_f64() >= KEEP_ALIVE_S {
                last_sent = Instant::now();
                if sender
                    .send(Ok(Bytes::from_static(b": keep-alive\n\n")))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            tokio::select! {
                () = tokio::time::sleep(Duration::from_secs_f64(poll_s)) => {}
                () = sender.closed() => return,
            }
        }
    });
    let mut response = Response::new(Body::from_stream(ReceiverStream::new(receiver)));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}
