//! The unit ABI of simrun, `simrun.unit/1`: the messages between a host (the
//! harness of simrun, a browser, the conformance kit) and an implementation of
//! a task type, the native trait of an implementation and the glue of a
//! WebAssembly unit module.
//!
//! One protocol, three carriers: a WebAssembly module (`wasm32-wasip1`
//! reactor, see [`guest`]), a process which speaks the messages as JSON lines
//! on its standard input and output (`serve`), and native Rust ([`Units`]).
//! The host sends a [`Request`] and gets a [`Response`]: the result, an error,
//! or an [`Ask`] for a host service, which the host answers with a
//! [`Request::Tell`] until the operation ends. The protocol is documented in
//! `docs/unit-abi.md` and frozen in the design
//! (`docs/superpowers/specs/2026-11-29-rust-wasm-design.md`).

mod fs;
#[cfg(feature = "guest")]
pub mod guest;

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
pub use serde_json::Value as Json;

pub use fs::{DirFs, MemoryFs, StdFs, TaskFs, temporary_name as fs_temporary_name};

/// The name of the ABI, which `describe` answers and a manifest names.
pub const ABI: &str = "simrun.unit/1";

/// The version of the ABI, which `simrun_abi()` of a module returns.
pub const ABI_VERSION: i32 = 1;

/// The operations of an implementation, in their order of the manifest.
pub const OPS: &[&str] = &["plan", "count_units", "setup", "unit", "merge", "run"];

/// The paths of a task as the implementation sees them.
///
/// A WebAssembly module sees the directories the host preopens (`/out`,
/// `/inputs/<port>`, `/scratch`, `/task`), a native implementation the same
/// names through its [`TaskFs`], a process the real directories.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Paths {
    /// The output of the task, read and write: a port is `<out>/<port>`.
    pub out: String,
    /// The outputs the input ports read, by port, read only.
    #[serde(default)]
    pub inputs: BTreeMap<String, String>,
    /// Local scratch, read and write, per instance.
    pub scratch: String,
    /// The directory of the task, read and write (its settings, checkpoints).
    pub task: String,
}

impl Paths {
    /// The paths a module and a native implementation see: `/out`,
    /// `/inputs/<port>`, `/scratch` and `/task`.
    pub fn guest<'a>(ports: impl IntoIterator<Item = &'a str>) -> Self {
        Self {
            out: "/out".to_owned(),
            inputs: ports
                .into_iter()
                .map(|port| (port.to_owned(), format!("/inputs/{port}")))
                .collect(),
            scratch: "/scratch".to_owned(),
            task: "/task".to_owned(),
        }
    }
}

/// A message of the host to an implementation, `{"op": ..., ...}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// What the implementation is: answered by a [`Describe`].
    Describe,
    /// Complete the settings before a submission (seeds, ids, `units`):
    /// answered by the planned settings.
    Plan {
        /// The settings.
        settings: Json,
    },
    /// The number of units of planned settings: answered by an integer.
    CountUnits {
        /// The settings.
        settings: Json,
    },
    /// Prepare an instance, once before its first unit: answered by `null`.
    Setup {
        /// The settings.
        settings: Json,
        /// The paths of the task.
        paths: Paths,
    },
    /// Compute one unit into the output: answered by `null`.
    Unit {
        /// The settings.
        settings: Json,
        /// The index of the unit, `0..count_units`.
        index: u64,
        /// The paths of the task.
        paths: Paths,
    },
    /// Merge the units once all are done: answered by the summary or `null`.
    Merge {
        /// The settings.
        settings: Json,
        /// The paths of the task.
        paths: Paths,
    },
    /// Run a task which is not split: answered by the summary or `null`.
    Run {
        /// The settings.
        settings: Json,
        /// The paths of the task.
        paths: Paths,
    },
    /// The answers to the last [`Ask`] of the operation in progress, or the
    /// error of the host which has none; answered as the operation is.
    Tell {
        /// The answers, one per request of the ask, in its order.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answers: Option<Vec<Json>>,
        /// Why the host has no answers (an unknown service, a service which
        /// failed); the implementation answers it, usually with an error.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<UnitError>,
    },
}

impl Request {
    /// The name of the operation, as the message writes it.
    pub fn op(&self) -> &'static str {
        match self {
            Self::Describe => "describe",
            Self::Plan { .. } => "plan",
            Self::CountUnits { .. } => "count_units",
            Self::Setup { .. } => "setup",
            Self::Unit { .. } => "unit",
            Self::Merge { .. } => "merge",
            Self::Run { .. } => "run",
            Self::Tell { .. } => "tell",
        }
    }

    /// Whether an operation may answer an [`Ask`]: the ones which run on a
    /// host of a task (`setup`, `unit`, `merge`, `run`) and `tell`; `describe`,
    /// `plan` and `count_units` also run in a client without services.
    pub fn may_ask(&self) -> bool {
        matches!(
            self,
            Self::Setup { .. }
                | Self::Unit { .. }
                | Self::Merge { .. }
                | Self::Run { .. }
                | Self::Tell { .. }
        )
    }
}

/// The answer of an implementation: exactly one of `{"ok": <result>}`,
/// `{"error": {...}}` and `{"ask": {...}}`.
///
/// Every other message ignores a field it does not know, so that a revision
/// of `simrun.unit/1` may add optional fields; a response has exactly one key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Response {
    /// The result of the operation.
    Ok(Json),
    /// The operation failed.
    Error(UnitError),
    /// The operation needs the answers of a host service first; the host
    /// answers with [`Request::Tell`].
    Ask(Ask),
}

impl Response {
    /// The answer of a result.
    pub fn ok(value: impl Into<Json>) -> Self {
        Self::Ok(value.into())
    }

    /// The answer of an error of the kind `failed`.
    pub fn failed(message: impl Into<String>) -> Self {
        Self::Error(UnitError::failed(message))
    }
}

impl From<Result<Json, UnitError>> for Response {
    fn from(result: Result<Json, UnitError>) -> Self {
        match result {
            Ok(value) => Self::Ok(value),
            Err(error) => Self::Error(error),
        }
    }
}

/// Requests to a host service, `{"service": "<name>/<version>", "requests": [...]}`.
///
/// The host routes them to the service of that name, which answers every
/// request in order; the meaning of a request and of its answer is the
/// service's (e.g. `sbmlsim.simulation/1` of sbmlsim-core: simulations asked
/// by the drivers of a fit or a scan, the tables told back).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ask {
    /// The service, `<name>/<version>`, one the implementation declares in
    /// `requires`.
    pub service: String,
    /// The requests, any JSON.
    pub requests: Vec<Json>,
}

/// The kind of an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// The settings are not valid for the operation: a configuration error.
    Settings,
    /// The operation failed, e.g. a unit of an analysis.
    Failed,
    /// The implementation does not provide the operation, or the host does
    /// not provide a service.
    Unsupported,
}

impl ErrorKind {
    /// The kind as the message writes it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Settings => "settings",
            Self::Failed => "failed",
            Self::Unsupported => "unsupported",
        }
    }
}

/// An error of an operation, `{"kind": ..., "message": ...}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnitError {
    /// The kind.
    pub kind: ErrorKind,
    /// What went wrong, for the log of the task.
    pub message: String,
}

impl UnitError {
    /// An error of a kind.
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// The error of a failed operation.
    pub fn failed(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Failed, message)
    }

    /// The error of settings which are not valid.
    pub fn settings(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Settings, message)
    }

    /// The error of an operation which is not provided.
    pub fn unsupported(op: &str) -> Self {
        Self::new(
            ErrorKind::Unsupported,
            format!("the operation {op} is not provided"),
        )
    }
}

impl fmt::Display for UnitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind.as_str(), self.message)
    }
}

impl std::error::Error for UnitError {}

/// What an implementation is, the result of `describe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Describe {
    /// The ABI, [`ABI`].
    pub abi: String,
    /// The name of the task type it implements.
    pub name: String,
    /// The operations it provides, of [`OPS`].
    pub ops: Vec<String>,
    /// The host services its operations ask, `<name>/<version>`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
}

impl Describe {
    /// The description of an implementation of the ABI of this crate.
    pub fn new(name: &str, ops: &[&str], requires: &[&str]) -> Self {
        Self {
            abi: ABI.to_owned(),
            name: name.to_owned(),
            ops: ops.iter().map(|op| (*op).to_owned()).collect(),
            requires: requires.iter().map(|s| (*s).to_owned()).collect(),
        }
    }
}

/// What a host gives an instance during an operation.
pub struct Context<'a> {
    /// The files of the task, by the paths of [`Paths::guest`].
    pub fs: &'a dyn TaskFs,
    /// Report progress: a JSON object, whose fields the host appends to the
    /// progress of the task (`progress.jsonl`) with the time, the worker, the
    /// event `progress` and the unit.
    pub progress: &'a dyn Fn(&Json),
}

/// A native implementation of a task type: the carrier `native`, and the
/// code a WebAssembly module exports with [`guest`].
///
/// An instance is one "process" of the ABI: the host calls `setup` once,
/// then units one after the other; parallelism is several instances, one per
/// thread of a worker (a web worker in a browser). An instance keeps the
/// state of an operation between an [`Ask`] and the [`Request::Tell`] of its
/// answers.
pub trait Units: Send + Sync {
    /// What the implementation is; the answer of `describe`.
    fn describe(&self) -> Describe;

    /// A new instance.
    fn instance(&self) -> Box<dyn Instance>;
}

/// An instance of an implementation, see [`Units`].
pub trait Instance: Send {
    /// Answer a request. `describe` is answered by the host from
    /// [`Units::describe`] and never reaches an instance.
    fn call(&mut self, request: Request, cx: &Context<'_>) -> Response;
}

/// The settings of a request as a value of a type, or the error `settings`.
pub fn settings_of<T: serde::de::DeserializeOwned>(settings: &Json) -> Result<T, UnitError> {
    serde_json::from_value(settings.clone()).map_err(|e| UnitError::settings(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn round_trip<T: Serialize + serde::de::DeserializeOwned + PartialEq + fmt::Debug>(
        value: &T,
        text: &str,
    ) {
        assert_eq!(serde_json::to_string(value).unwrap(), text);
        assert_eq!(&serde_json::from_str::<T>(text).unwrap(), value);
    }

    #[test]
    fn requests_round_trip() {
        round_trip(&Request::Describe, r#"{"op":"describe"}"#);
        round_trip(
            &Request::CountUnits {
                settings: json!({"n": 3}),
            },
            r#"{"op":"count_units","settings":{"n":3}}"#,
        );
        round_trip(
            &Request::Unit {
                settings: json!({"n": 3}),
                index: 7,
                paths: Paths::guest(["fit"]),
            },
            r#"{"op":"unit","settings":{"n":3},"index":7,"paths":{"out":"/out","inputs":{"fit":"/inputs/fit"},"scratch":"/scratch","task":"/task"}}"#,
        );
        round_trip(
            &Request::Tell {
                answers: Some(vec![json!(1), json!({"a": 2})]),
                error: None,
            },
            r#"{"op":"tell","answers":[1,{"a":2}]}"#,
        );
        round_trip(
            &Request::Tell {
                answers: None,
                error: Some(UnitError::new(ErrorKind::Unsupported, "no service x/1")),
            },
            r#"{"op":"tell","error":{"kind":"unsupported","message":"no service x/1"}}"#,
        );
    }

    #[test]
    fn responses_round_trip() {
        round_trip(&Response::ok(json!(null)), r#"{"ok":null}"#);
        round_trip(&Response::ok(12), r#"{"ok":12}"#);
        round_trip(
            &Response::failed("unit 3 failed on request"),
            r#"{"error":{"kind":"failed","message":"unit 3 failed on request"}}"#,
        );
        round_trip(
            &Response::Ask(Ask {
                service: "simrun.echo/1".to_owned(),
                requests: vec![json!({"x": 1})],
            }),
            r#"{"ask":{"service":"simrun.echo/1","requests":[{"x":1}]}}"#,
        );
        round_trip(
            &Describe::new("demo.squares", &["count_units", "unit"], &[]),
            r#"{"abi":"simrun.unit/1","name":"demo.squares","ops":["count_units","unit"]}"#,
        );
    }

    #[test]
    fn malformed_messages_are_refused() {
        for text in [r#"{"op":"unit","settings":{}}"#, r#"{"op":"fly"}"#] {
            assert!(serde_json::from_str::<Request>(text).is_err(), "{text}");
        }
        // a field a receiver does not know is ignored: a later revision of
        // `simrun.unit/1` may add optional fields
        assert_eq!(
            serde_json::from_str::<Request>(r#"{"op":"describe","extra":1}"#).unwrap(),
            Request::Describe
        );
        for text in [r#"{"ok":1,"error":{}}"#, "{}", r#"{"result":1}"#] {
            assert!(serde_json::from_str::<Response>(text).is_err(), "{text}");
        }
    }

    #[test]
    fn may_ask() {
        assert!(!Request::Describe.may_ask());
        assert!(
            !Request::Plan {
                settings: json!({})
            }
            .may_ask()
        );
        assert!(
            Request::Merge {
                settings: json!({}),
                paths: Paths::guest([])
            }
            .may_ask()
        );
    }
}
