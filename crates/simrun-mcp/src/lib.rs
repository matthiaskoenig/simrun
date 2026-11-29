//! The MCP server of simrun in Rust, `simrun.mcp`: a local process of an agent
//! which speaks the Model Context Protocol on its standard input and output,
//! one JSON-RPC message per line.
//!
//! The tools are the ones of the python server, listed as `FastMCP` lists them
//! (`data/tools.json`, written by the python implementation of simrun 0.5 (its `scripts/rust_parity.py`)), and go through the
//! client of the environment (`SIMRUN_URL`, `SIMRUN_TOKEN`, `SIMRUN_STORE`).
//! An answer is the JSON of the API and `store`, the absolute local prefix of
//! the paths in it, which are relative to the store, so an agent opens a result
//! with `store / path`; it is null without a store mounted here. A refusal is
//! answered as `{"error": detail, "status": code}` instead of an error, so an
//! agent reads it: the status of the service, 503 for a service which is not
//! reached, 400 for a request which was not made.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value as Json, json};
use simrun_client::{Client, Error, Options, WorkflowInput};
use simrun_core::schema::Schema;
use simrun_core::store::pydantic_json;
use simrun_core::value::Value;

/// The tools as the python server lists them.
const TOOLS: &str = include_str!("../data/tools.json");
/// The versions of the protocol the server speaks, the newest first.
pub const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
/// The seconds `wait_for_run` waits by default.
pub const DEFAULT_WAIT_S: f64 = 600.0;
/// The status of an error which did not come from the service.
pub const CLIENT_SIDE: u16 = 400;
/// The status of a service which is not reached.
pub const UNREACHABLE: u16 = 503;

/// The tools of the server, as `tools/list` answers them.
///
/// # Panics
///
/// The embedded list is no JSON array, which its test excludes.
pub fn tools() -> Vec<Json> {
    serde_json::from_str(TOOLS).expect("the embedded tools are a JSON array")
}

/// The state of the server shared by the threads of its calls.
struct Server {
    // a client per call, so a long `wait_for_run` holds up no other call
    client: Box<dyn Fn() -> Client + Send + Sync>,
    store: Option<String>,
    version: String,
    tools: Vec<Json>,
    output: Mutex<Box<dyn Write + Send>>,
    cancelled: Mutex<HashSet<String>>,
}

fn text(arguments: &Map<String, Json>, key: &str) -> Option<String> {
    arguments.get(key).and_then(Json::as_str).map(str::to_owned)
}

fn expand(path: &str) -> PathBuf {
    if (path == "~" || path.starts_with("~/"))
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(path.trim_start_matches('~').trim_start_matches('/'));
    }
    PathBuf::from(path)
}

fn sources(arguments: &Map<String, Json>) -> Vec<(String, PathBuf)> {
    arguments
        .get("sources")
        .and_then(Json::as_object)
        .map(|s| {
            s.iter()
                .map(|(name, path)| (name.clone(), expand(path.as_str().unwrap_or_default())))
                .collect()
        })
        .unwrap_or_default()
}

/// The text of a refused call of a tool, as pydantic's `ValidationError` of
/// `validate_call` begins it.
fn invalid_arguments(tool: &str, errors: &[simrun_core::error::FieldError]) -> String {
    let count = errors.len();
    let mut message = format!(
        "{count} validation error{} for call[{tool}]",
        if count == 1 { "" } else { "s" }
    );
    for error in errors {
        let loc: Vec<String> = error.loc.iter().map(ToString::to_string).collect();
        let _ = write!(
            message,
            "\n{}\n  {} [type={}]",
            loc.join("."),
            error.msg,
            error.kind
        );
    }
    message
}

impl Server {
    fn send(&self, message: &Json) {
        let mut output = self
            .output
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = writeln!(output, "{}", pydantic_json(message, None));
        let _ = output.flush();
    }

    /// The answer of a tool, with the store, or its refusal as data.
    fn answer(&self, call: impl FnOnce(&mut Client) -> Result<Json, Error>) -> Json {
        let mut client = (self.client)();
        match call(&mut client) {
            Ok(Json::Object(mut fields)) => {
                fields.insert(
                    "store".to_owned(),
                    self.store.clone().map_or(Json::Null, Json::from),
                );
                Json::Object(fields)
            }
            Ok(other) => other,
            Err(Error::Refused { status, detail }) => json!({"error": detail, "status": status}),
            Err(Error::Transport(message)) => {
                json!({"error": format!("the service is not reachable: {message}"), "status": UNREACHABLE})
            }
            Err(Error::Invalid(message)) => json!({"error": message, "status": CLIENT_SIDE}),
        }
    }

    /// The structured answer of a tool of valid arguments.
    fn tool(&self, name: &str, arguments: &Map<String, Json>) -> Json {
        let run_id = text(arguments, "run_id").unwrap_or_default();
        let task_id = text(arguments, "task_id").unwrap_or_default();
        let single = arguments
            .get("single_server")
            .and_then(Json::as_bool)
            .unwrap_or(false);
        let split = single.then_some("single-server");
        match name {
            "submit_workflow" => {
                let group = text(arguments, "group");
                let workflow = expand(&text(arguments, "workflow_path").unwrap_or_default());
                let options = Options {
                    group: group.as_deref(),
                    split,
                    ..Options::default()
                };
                self.answer(|c| Ok(json!({"run": c.submit(WorkflowInput::File(&workflow), &sources(arguments), &options)?})))
            }
            "wait_for_run" => {
                let timeout = arguments
                    .get("timeout_s")
                    .and_then(Json::as_f64)
                    .unwrap_or(DEFAULT_WAIT_S);
                self.answer(|c| Ok(json!({"run": c.wait(&run_id, Some(timeout))?})))
            }
            "run_status" => self.answer(|c| Ok(json!({"run": c.status(&run_id)?}))),
            "run_progress" => self.answer(|c| Ok(json!({"progress": c.progress(&run_id)?}))),
            "list_runs" => {
                let state = text(arguments, "state");
                self.answer(|c| {
                    if let Some(state) = &state
                        && !simrun_client::api::RUN_STATES.contains(&state.as_str())
                    {
                        return Err(Error::Invalid(format!(
                            "{} is not a valid RunState",
                            simrun_core::pyfmt::repr_str(state)
                        )));
                    }
                    let runs = c.list_runs(
                        text(arguments, "group").as_deref(),
                        text(arguments, "agent").as_deref(),
                        state.as_deref(),
                        text(arguments, "owner").as_deref(),
                    )?;
                    Ok(json!({"runs": runs}))
                })
            }
            "compare_runs" => {
                let ids: Vec<String> = arguments
                    .get("run_ids")
                    .and_then(Json::as_array)
                    .map(|ids| {
                        ids.iter()
                            .filter_map(|i| i.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                self.answer(|c| Ok(json!({"table": c.compare(&ids)?})))
            }
            "cancel_run" => self.answer(|c| Ok(json!({"run": c.cancel(&run_id)?}))),
            "run_logs" => {
                let tail = arguments
                    .get("tail_lines")
                    .and_then(Json::as_i64)
                    .unwrap_or(simrun_client::api::DEFAULT_TAIL_LINES);
                self.answer(|c| Ok(json!({"logs": c.logs(&run_id, &task_id, tail)?})))
            }
            "run_outputs" => self.answer(|c| Ok(json!({"files": c.outputs(&run_id, &task_id)?}))),
            "estimate_workflow" => {
                let workflow = expand(&text(arguments, "workflow_path").unwrap_or_default());
                let options = Options {
                    split,
                    ..Options::default()
                };
                self.answer(|c| Ok(json!({"tasks": c.estimate(WorkflowInput::File(&workflow), &sources(arguments), &options)?})))
            }
            other => json!({"error": format!("unknown tool {other}"), "status": CLIENT_SIDE}),
        }
    }

    /// The result of `tools/call`: the answer as structured content and as its
    /// text, or an error of the call for an unknown tool or invalid arguments.
    fn call_tool(&self, params: &Json) -> Json {
        let name = params
            .get("name")
            .and_then(Json::as_str)
            .unwrap_or_default();
        let failed =
            |text: String| json!({"content": [{"type": "text", "text": text}], "isError": true});
        let Some(tool) = self
            .tools
            .iter()
            .find(|t| t.get("name").and_then(Json::as_str) == Some(name))
        else {
            return failed(format!(
                "Unknown tool: {}",
                simrun_core::pyfmt::repr_str(name)
            ));
        };
        let given = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let arguments = match tool.get("inputSchema").map(Schema::parse) {
            Some(Ok(schema)) => match schema.validate(&Value::from_json(&given)) {
                Ok(valid) => valid.to_json(),
                Err(errors) => return failed(invalid_arguments(name, &errors)),
            },
            _ => given,
        };
        let arguments = arguments.as_object().cloned().unwrap_or_default();
        let answer = self.tool(name, &arguments);
        json!({
            "content": [{"type": "text", "text": pydantic_json(&answer, None)}],
            "structuredContent": answer,
            "isError": false,
        })
    }

    /// The result of a request, or its error.
    fn handle(&self, method: &str, params: &Json) -> Result<Json, Json> {
        Ok(match method {
            "initialize" => {
                let asked = params
                    .get("protocolVersion")
                    .and_then(Json::as_str)
                    .unwrap_or_default();
                let version = if PROTOCOL_VERSIONS.contains(&asked) {
                    asked
                } else {
                    PROTOCOL_VERSIONS[0]
                };
                json!({
                    "protocolVersion": version,
                    "capabilities": {
                        "logging": {},
                        "prompts": {"listChanged": true},
                        "resources": {"subscribe": false, "listChanged": true},
                        "tools": {"listChanged": true},
                    },
                    "serverInfo": {"name": "simrun", "version": self.version},
                })
            }
            "ping" | "logging/setLevel" => json!({}),
            "tools/list" => json!({"tools": self.tools}),
            "tools/call" => self.call_tool(params),
            "prompts/list" => json!({"prompts": []}),
            "resources/list" => json!({"resources": []}),
            "resources/templates/list" => json!({"resourceTemplates": []}),
            _ => {
                return Err(json!({"code": -32601, "message": "Method not found", "data": method}));
            }
        })
    }

    /// Take one message of the client; a call of a tool is answered by a thread
    /// of its own, so a long `wait_for_run` does not hold up a ping.
    fn message(self: &Arc<Self>, line: &str) {
        let Ok(message) = serde_json::from_str::<Json>(line) else {
            self.send(&json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "Parse error"}}));
            return;
        };
        let method = message
            .get("method")
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_owned();
        let params = message.get("params").cloned().unwrap_or(Json::Null);
        let Some(id) = message.get("id").cloned() else {
            // a notification; a cancelled request is not answered
            if method == "notifications/cancelled"
                && let Some(request) = params.get("requestId")
            {
                self.cancelled
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(request.to_string());
            }
            return;
        };
        if message.get("method").is_none() {
            return; // an answer of the client, to no request of the server
        }
        let server = Arc::clone(self);
        let work = move || {
            let answer = match server.handle(&method, &params) {
                Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
            };
            let cancelled = server
                .cancelled
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&id.to_string());
            if !cancelled {
                server.send(&answer);
            }
        };
        if message.get("method").and_then(Json::as_str) == Some("tools/call") {
            std::thread::spawn(work);
        } else {
            work();
        }
    }
}

/// Serve the client on `input` and `output` until the end of `input`, with the
/// version of simrun the server names; `client` makes the client of a call. The
/// calls of tools which still run are waited for.
pub fn serve(
    client: Box<dyn Fn() -> Client + Send + Sync>,
    version: &str,
    input: impl BufRead,
    output: Box<dyn Write + Send>,
) {
    let store = client().store().map(|s| {
        std::fs::canonicalize(s)
            .unwrap_or_else(|_| std::path::absolute(s).unwrap_or_else(|_| s.to_path_buf()))
            .display()
            .to_string()
    });
    let server = Arc::new(Server {
        client,
        store,
        version: version.to_owned(),
        tools: tools(),
        output: Mutex::new(output),
        cancelled: Mutex::new(HashSet::new()),
    });
    for line in input.lines() {
        let Ok(line) = line else {
            break;
        };
        if !line.trim().is_empty() {
            server.message(&line);
        }
    }
    // the calls in flight answer before the server ends
    while Arc::strong_count(&server) > 1 {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tools_are_the_ones_of_the_python_server() {
        let names: Vec<String> = tools()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            names,
            [
                "submit_workflow",
                "wait_for_run",
                "run_status",
                "run_progress",
                "list_runs",
                "compare_runs",
                "cancel_run",
                "run_logs",
                "run_outputs",
                "estimate_workflow"
            ]
        );
        for tool in tools() {
            assert!(
                Schema::parse(&tool["inputSchema"]).is_ok(),
                "{}",
                tool["name"]
            );
        }
    }
}
