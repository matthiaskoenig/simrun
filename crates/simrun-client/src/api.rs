//! The protocol of the API as the client speaks it, without I/O: the routes and
//! their bodies, the message of a refusal and the events of the stream of a run,
//! `simrun.client` but for its transport. The native client ([`crate::Client`])
//! sends them over HTTP, the web app through `simrun-wasm` with `fetch`.

use serde_json::{Map, Value as Json, json};
use simrun_core::store::{RunRecord, RunState};
use simrun_core::value::Value;

/// The variable of the URL of the service.
pub const URL_ENV: &str = "SIMRUN_URL";
/// The variable of the bearer token.
pub const TOKEN_ENV: &str = "SIMRUN_TOKEN";
/// The variable of the store as mounted here, where snapshots are written.
pub const STORE_ENV: &str = "SIMRUN_STORE";
/// One long poll of the service, below its maximum of 300 s.
pub const POLL_S: f64 = 30.0;
/// The timeout of a request.
pub const REQUEST_TIMEOUT_S: f64 = 60.0;
/// The service assembles an uploaded snapshot before it answers.
pub const UPLOAD_READ_TIMEOUT_S: f64 = 600.0;
/// An upload is sent again when the latest snapshot changed since `missing`.
pub const UPLOAD_ATTEMPTS: u32 = 3;
/// The details of a service without the route of a request, e.g. one of simrun
/// 0.1.0 without the uploads of snapshots.
pub const NO_ROUTE: &[&str] = &["Not Found", "Method Not Allowed"];
/// The first pause of a retry, doubled up to [`BACKOFF_MAX_S`].
pub const BACKOFF_START_S: f64 = 1.0;
/// The pause before a stream which ended is opened again.
pub const REFOLLOW_S: f64 = 0.2;
/// The longest pause of a retry.
pub const BACKOFF_MAX_S: f64 = 10.0;
/// Answers of a proxy or a restarting service, retried by `wait` and `simrun edit`.
pub const RETRY_STATUS: &[u16] = &[502, 503, 504];
/// The lines of the logs of every pod a call of the logs gives by default.
pub const DEFAULT_TAIL_LINES: i64 = 300;
/// The refusal of an upload whose file changed between the scan and the tar.
pub const CHANGED_DURING_UPLOAD: &str = "it changed during the upload";

/// The states of a run, as the record writes them.
pub const RUN_STATES: [&str; 6] = [
    "submitting",
    "queued",
    "running",
    "succeeded",
    "failed",
    "cancelled",
];

/// Whether a run ended: succeeded, failed or cancelled.
pub fn terminal(state: &str) -> bool {
    matches!(state, "succeeded" | "failed" | "cancelled")
}

/// Whether a state of the record of a run ended.
pub fn ended(state: RunState) -> bool {
    terminal(state.as_str())
}

/// `str()` of a python value of a JSON document.
fn py_str(value: &Json) -> String {
    Value::from_json(value).py_str()
}

/// The message of a refusal, `_detail`: the `detail` of the JSON body (the
/// locations and messages of a list of errors joined by `; `), else the text
/// of the body, else the reason of the status.
pub fn detail(body: &[u8], reason: &str) -> String {
    let parsed: Option<Json> = serde_json::from_slice(body).ok();
    let Some(found) = parsed
        .as_ref()
        .and_then(Json::as_object)
        .and_then(|o| o.get("detail"))
    else {
        let text = String::from_utf8_lossy(body);
        return if text.is_empty() {
            reason.to_owned()
        } else {
            text.into_owned()
        };
    };
    match found {
        Json::Array(items) => items
            .iter()
            .map(|d| match d.as_object() {
                Some(fields) => {
                    let loc: Vec<String> = fields
                        .get("loc")
                        .and_then(Json::as_array)
                        .map(|parts| parts.iter().map(py_str).collect())
                        .unwrap_or_default();
                    let msg = fields.get("msg").map_or_else(|| py_str(d), py_str);
                    format!("{}: {msg}", loc.join("."))
                }
                None => py_str(d),
            })
            .collect::<Vec<_>>()
            .join("; "),
        other => py_str(other),
    }
}

/// The reason phrase of a status, as httpx names it.
pub fn reason_phrase(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Request Entity Too Large",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

/// The body of a submission or an estimate, `Client._request`: the planned
/// workflow as `model_dump(mode="json")`, the provenance of the sources and the
/// options.
pub fn submission_body(
    workflow: &Json,
    sources: &[Json],
    group: Option<&str>,
    split: Option<&str>,
    reserve: Option<&str>,
    local_commands: Option<&str>,
) -> Json {
    json!({
        "workflow": workflow,
        "sources": sources,
        "group": group,
        "split": split,
        "reserve": reserve,
        "local_commands": local_commands,
    })
}

/// The body of a cleanup.
pub fn cleanup_body(
    older_than_days: f64,
    group: Option<&str>,
    failed_only: bool,
    dry_run: bool,
) -> Json {
    json!({
        "older_than_days": older_than_days,
        "group": group,
        "failed_only": failed_only,
        "dry_run": dry_run,
    })
}

/// The query of the filters of the runs, the ones given.
pub fn runs_query<'a>(
    group: Option<&'a str>,
    agent: Option<&'a str>,
    state: Option<&'a str>,
    owner: Option<&'a str>,
) -> Vec<(&'static str, &'a str)> {
    [
        ("group", group),
        ("agent", agent),
        ("state", state),
        ("owner", owner),
    ]
    .into_iter()
    .filter_map(|(k, v)| v.map(|v| (k, v)))
    .collect()
}

/// An event of a stream of server-sent events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    /// The name of the event, empty without one.
    pub event: String,
    /// The data lines joined by newlines.
    pub data: String,
}

/// The reader of a stream of server-sent events, line by line, as
/// `Client._follow` reads it.
#[derive(Debug, Default)]
pub struct EventParser {
    event: String,
    data: Vec<String>,
}

impl EventParser {
    /// Take a line without its end; the event a blank line ends, if it has data.
    pub fn line(&mut self, line: &str) -> Option<Event> {
        if !line.is_empty() {
            let (field, value) = line.split_once(':').unwrap_or((line, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            if field == "event" {
                value.clone_into(&mut self.event);
            } else if field == "data" {
                self.data.push(value.to_owned());
            }
            return None;
        }
        let event = (!self.data.is_empty()).then(|| Event {
            event: std::mem::take(&mut self.event),
            data: self.data.join("\n"),
        });
        self.event.clear();
        self.data.clear();
        event
    }
}

/// The latest record and progress of a run as its stream gave them.
#[derive(Debug, Clone, Default)]
pub struct Live {
    /// The record of the run, as the service sent it.
    pub run: Option<Json>,
    /// The record parsed, for its state and summary.
    pub record: Option<RunRecord>,
    /// The progress of its tasks by task.
    pub progress: Option<Map<String, Json>>,
}

impl Live {
    /// Put an event of the stream of a run into the state, `_apply_event`:
    /// whether it changed and a record is known.
    pub fn apply(&mut self, event: &Event) -> bool {
        match event.event.as_str() {
            "run" => {
                let Ok(record) = RunRecord::from_json(&event.data) else {
                    return false;
                };
                let Ok(raw) = serde_json::from_str::<Json>(&event.data) else {
                    return false;
                };
                self.record = Some(record);
                self.run = Some(raw);
            }
            "progress" => {
                let Ok(Json::Object(raw)) = serde_json::from_str::<Json>(&event.data) else {
                    return false;
                };
                if !raw.values().all(Json::is_object) {
                    return false;
                }
                self.progress = Some(raw);
            }
            _ => return false,
        }
        self.run.is_some()
    }

    /// Whether the run ended.
    pub fn ended(&self) -> bool {
        self.record.as_ref().is_some_and(|r| ended(r.state))
    }
}

/// The settings of a task as the summary of a refusal names it.
pub fn task_label(id: &str, task_type: &str) -> String {
    format!(
        "task {} of type {}",
        simrun_core::pyfmt::repr_str(id),
        simrun_core::pyfmt::repr_str(task_type)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_detail_of_a_refusal() {
        assert_eq!(
            detail(br#"{"detail": "no run 'x'"}"#, "Not Found"),
            "no run 'x'"
        );
        let errors = br#"{"detail": [{"loc": ["body", "tasks", 0], "msg": "Field required"}, {"x": 1}, "y"]}"#;
        assert_eq!(
            detail(errors, ""),
            "body.tasks.0: Field required; : {'x': 1}; y"
        );
        assert_eq!(detail(b"", "Bad Gateway"), "Bad Gateway");
        assert_eq!(detail(b"plain", "Bad Gateway"), "plain");
        assert_eq!(detail(br#"["detail"]"#, "x"), r#"["detail"]"#);
        assert_eq!(detail(br#"{"detail": {"a": null}}"#, "x"), "{'a': None}");
    }

    #[test]
    fn the_events_of_a_stream() {
        let mut parser = EventParser::default();
        assert_eq!(parser.line("event: run"), None);
        assert_eq!(parser.line("data: {"), None);
        assert_eq!(parser.line("data:}"), None);
        assert_eq!(parser.line(": a comment"), None);
        assert_eq!(
            parser.line(""),
            Some(Event {
                event: "run".into(),
                data: "{\n}".into()
            })
        );
        assert_eq!(parser.line(""), None);
        let mut live = Live::default();
        let progress = Event {
            event: "progress".into(),
            data: r#"{"t": {}}"#.into(),
        };
        // the progress alone is no update: the run is not known yet
        assert!(!live.apply(&progress));
        assert!(!live.apply(&Event {
            event: "run".into(),
            data: "{}".into()
        }));
    }
}
