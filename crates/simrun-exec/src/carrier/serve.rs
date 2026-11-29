//! The carrier `serve`: a process which speaks the unit ABI on its standard
//! input and output, one JSON message per line, its standard error the log.
//!
//! The host starts one process per instance with the real directories of the
//! task in the messages, sends `describe`, `setup`, then units. Before a
//! response the process may write lines `{"progress": {...}}`, the progress
//! of the operation. A process ends at the end of its standard input. It runs
//! in a process group of its own, so a SIGTERM to the group of the harness
//! leaves it to the harness, which kills it after the grace of a stop.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value as Json;
use simrun_unit::{Paths, Request, Response, UnitError};

use super::{CallError, Carrier, Dirs, HostInstance, Interrupter, ProgressSink};

/// The status of a process killed for its memory or by SIGKILL.
pub fn killed(status: ExitStatus) -> bool {
    status.signal() == Some(9) || status.code() == Some(137)
}

/// A process of the protocol.
pub struct ServeCarrier {
    argv: Vec<String>,
    env: BTreeMap<String, String>,
    dirs: Dirs,
    progress: ProgressSink,
    interrupter: Arc<Interrupter>,
}

impl ServeCarrier {
    /// The carrier of an argv; `env` is set for the processes.
    pub fn new(
        argv: Vec<String>,
        env: BTreeMap<String, String>,
        dirs: Dirs,
        progress: ProgressSink,
        interrupter: Arc<Interrupter>,
    ) -> Self {
        Self {
            argv,
            env,
            dirs,
            progress,
            interrupter,
        }
    }
}

/// An instance, a process.
pub struct ServeInstance {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    paths: Paths,
    progress: ProgressSink,
    interrupter: Arc<Interrupter>,
}

impl Carrier for ServeCarrier {
    fn kind(&self) -> &'static str {
        "serve"
    }

    fn instance(&self, slot: usize) -> Result<Box<dyn HostInstance>, CallError> {
        let scratch: PathBuf = self
            .dirs
            .instance_scratch(slot)
            .map_err(|e| CallError::Broken(format!("scratch: {e}")))?;
        let mut command = Command::new(&self.argv[0]);
        command
            .args(&self.argv[1..])
            .envs(&self.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .process_group(0);
        let mut child = command.spawn().map_err(|e| {
            CallError::Unit(UnitError::settings(format!(
                "the serve process {:?} cannot start: {e}",
                self.argv
            )))
        })?;
        self.interrupter.add_pid(child.id());
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().expect("piped"));
        Ok(Box::new(ServeInstance {
            child,
            stdin,
            stdout,
            paths: self.dirs.real_paths(&scratch),
            progress: Arc::clone(&self.progress),
            interrupter: Arc::clone(&self.interrupter),
        }))
    }
}

impl ServeInstance {
    fn ended(&mut self) -> CallError {
        let status = self.child.wait();
        self.interrupter.remove_pid(self.child.id());
        if self.interrupter.interrupted() {
            return CallError::Interrupted;
        }
        match status {
            Ok(status) if killed(status) => {
                CallError::Broken(format!("the serve process was killed ({status})"))
            }
            Ok(status) => CallError::Unit(UnitError::failed(format!(
                "the serve process ended ({status})"
            ))),
            Err(e) => CallError::Broken(format!("the serve process: {e}")),
        }
    }
}

impl HostInstance for ServeInstance {
    fn paths(&self) -> Paths {
        self.paths.clone()
    }

    fn send(&mut self, request: &Request, unit: Option<u64>) -> Result<Response, CallError> {
        let line = serde_json::to_string(request).expect("a request is JSON");
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(self.ended());
        };
        if writeln!(stdin, "{line}")
            .and_then(|()| stdin.flush())
            .is_err()
        {
            return Err(self.ended());
        }
        loop {
            let mut answer = String::new();
            match self.stdout.read_line(&mut answer) {
                Ok(0) | Err(_) => return Err(self.ended()),
                Ok(_) => {}
            }
            let value: Json = serde_json::from_str(&answer).map_err(|e| {
                CallError::Unit(UnitError::failed(format!(
                    "not a message of the ABI: {e}: {answer}"
                )))
            })?;
            if let Some(progress) = value.get("progress")
                && value.as_object().is_some_and(|o| o.len() == 1)
            {
                (self.progress)(unit, progress);
                continue;
            }
            return serde_json::from_value(value).map_err(|e| {
                CallError::Unit(UnitError::failed(format!(
                    "not a response of the ABI: {e}: {answer}"
                )))
            });
        }
    }
}

impl Drop for ServeInstance {
    fn drop(&mut self) {
        // the end of its input ends the process; it gets a few seconds
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                self.interrupter.remove_pid(self.child.id());
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.interrupter.remove_pid(self.child.id());
    }
}
