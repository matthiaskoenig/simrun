//! The carrier `command`: argv templates, one process per operation, with
//! the rules of `simrun_core::podspec`: `{settings}` (the settings file of the
//! task), `{out}` (its output directory), `{index}` (a unit), `{scratch}` and
//! a part with `{input}` repeated per input port, sorted by port, as
//! `<port>=<path>`. `count_units` is a setting of the planned settings or an
//! argv which prints the number; `plan` prints the planned settings.
//! A process runs in a process group of its own, see [`super::serve`].

use std::collections::BTreeMap;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;

use serde_json::Value as Json;
use simrun_core::manifest::CountUnits;
use simrun_unit::{Describe, Paths, Request, Response, UnitError};

use super::serve::killed;
use super::{CallError, Carrier, Dirs, HostInstance, Interrupter};

/// The argv templates of the operations.
#[derive(Debug, Clone, Default)]
pub struct Templates {
    /// Prints the planned settings.
    pub plan: Option<Vec<String>>,
    /// Counts the units.
    pub count_units: Option<CountUnits>,
    /// Computes a unit.
    pub unit: Option<Vec<String>>,
    /// Merges the units.
    pub merge: Option<Vec<String>>,
    /// Runs a task which is not split.
    pub run: Option<Vec<String>>,
}

/// A command implementation of a task.
pub struct CommandCarrier {
    inner: Arc<Inner>,
}

struct Inner {
    name: String,
    templates: Templates,
    env: BTreeMap<String, String>,
    dirs: Dirs,
    settings_file: PathBuf,
    interrupter: Arc<Interrupter>,
}

impl CommandCarrier {
    /// The carrier of the templates of a type; `settings_file` is the
    /// settings of the task (`{settings}`), `env` is set for the processes.
    pub fn new(
        name: &str,
        templates: Templates,
        env: BTreeMap<String, String>,
        dirs: Dirs,
        settings_file: PathBuf,
        interrupter: Arc<Interrupter>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                name: name.to_owned(),
                templates,
                env,
                dirs,
                settings_file,
                interrupter,
            }),
        }
    }
}

/// Expand a template: `{settings}`, `{out}`, `{index}`, `{scratch}` and the
/// parts with `{input}`, once per input (`<port>=<path>`, sorted by port).
pub fn expand(
    template: &[String],
    settings: &str,
    out: &str,
    scratch: &str,
    index: Option<u64>,
    inputs: &[String],
) -> Vec<String> {
    let mut argv = Vec::new();
    for part in template {
        let mut part = part
            .replace("{settings}", settings)
            .replace("{out}", out)
            .replace("{scratch}", scratch);
        if let Some(index) = index {
            part = part.replace("{index}", &index.to_string());
        }
        if part.contains("{input}") {
            argv.extend(inputs.iter().map(|value| part.replace("{input}", value)));
        } else {
            argv.push(part);
        }
    }
    argv
}

struct CommandInstance {
    inner: Arc<Inner>,
    paths: Paths,
}

impl Carrier for CommandCarrier {
    fn kind(&self) -> &'static str {
        "command"
    }

    fn instance(&self, _slot: usize) -> Result<Box<dyn HostInstance>, CallError> {
        Ok(Box::new(CommandInstance {
            paths: self.inner.dirs.real_paths(&self.inner.dirs.scratch),
            inner: Arc::clone(&self.inner),
        }))
    }
}

impl CommandInstance {
    fn run(
        &self,
        template: &[String],
        index: Option<u64>,
        capture: bool,
    ) -> Result<Vec<u8>, CallError> {
        let inner = &self.inner;
        let inputs: Vec<String> = inner
            .dirs
            .inputs
            .iter()
            .map(|(port, path)| format!("{port}={}", path.display()))
            .collect();
        let argv = expand(
            template,
            &inner.settings_file.display().to_string(),
            &inner.dirs.out.display().to_string(),
            &inner.dirs.scratch.display().to_string(),
            index,
            &inputs,
        );
        let mut command = Command::new(&argv[0]);
        command
            .args(&argv[1..])
            .envs(&inner.env)
            .stdin(Stdio::null())
            .stdout(if capture {
                Stdio::piped()
            } else {
                Stdio::inherit()
            })
            .stderr(Stdio::inherit())
            .process_group(0);
        let child = command.spawn().map_err(|e| {
            CallError::Unit(UnitError::settings(format!(
                "the command {argv:?} cannot start: {e}"
            )))
        })?;
        let pid = child.id();
        inner.interrupter.add_pid(pid);
        let output = child.wait_with_output();
        inner.interrupter.remove_pid(pid);
        let output = output.map_err(|e| CallError::Broken(format!("the command: {e}")))?;
        if inner.interrupter.interrupted() && !output.status.success() {
            return Err(CallError::Interrupted);
        }
        if killed(output.status) {
            return Err(CallError::Broken(format!(
                "the command was killed ({})",
                output.status
            )));
        }
        if !output.status.success() {
            return Err(CallError::Unit(UnitError::failed(format!(
                "the command {argv:?} failed ({})",
                output.status
            ))));
        }
        Ok(output.stdout)
    }

    fn ops(&self) -> Vec<&'static str> {
        let t = &self.inner.templates;
        [
            ("plan", t.plan.is_some()),
            ("count_units", t.count_units.is_some()),
            ("unit", t.unit.is_some()),
            ("merge", t.merge.is_some()),
            ("run", t.run.is_some()),
        ]
        .into_iter()
        .filter_map(|(op, on)| on.then_some(op))
        .collect()
    }

    fn answer(&self, request: &Request) -> Result<Json, CallError> {
        let t = &self.inner.templates;
        let missing = |op: &str| CallError::Unit(UnitError::unsupported(op));
        match request {
            Request::Describe => {
                Ok(
                    serde_json::to_value(Describe::new(&self.inner.name, &self.ops(), &[]))
                        .expect("a description is JSON"),
                )
            }
            Request::Plan { .. } => {
                let stdout =
                    self.run(t.plan.as_ref().ok_or_else(|| missing("plan"))?, None, true)?;
                serde_json::from_slice(&stdout).map_err(|e| {
                    CallError::Unit(UnitError::failed(format!("plan printed no JSON: {e}")))
                })
            }
            Request::CountUnits { settings } => match t
                .count_units
                .as_ref()
                .ok_or_else(|| missing("count_units"))?
            {
                CountUnits::Setting { setting } => settings
                    .get(setting)
                    .and_then(Json::as_u64)
                    .map(Json::from)
                    .ok_or_else(|| {
                        CallError::Unit(UnitError::settings(format!(
                            "the setting {setting} is no number of units"
                        )))
                    }),
                CountUnits::Argv(argv) => {
                    let stdout = self.run(argv, None, true)?;
                    String::from_utf8_lossy(&stdout)
                        .trim()
                        .parse::<u64>()
                        .map(Json::from)
                        .map_err(|e| {
                            CallError::Unit(UnitError::failed(format!(
                                "count_units printed no number: {e}"
                            )))
                        })
                }
                CountUnits::Reference(_) => Err(missing("count_units")),
            },
            Request::Setup { .. } => Ok(Json::Null),
            Request::Unit { index, .. } => {
                self.run(
                    t.unit.as_ref().ok_or_else(|| missing("unit"))?,
                    Some(*index),
                    false,
                )?;
                Ok(Json::Null)
            }
            Request::Merge { .. } => {
                self.run(
                    t.merge.as_ref().ok_or_else(|| missing("merge"))?,
                    None,
                    false,
                )?;
                Ok(Json::Null)
            }
            Request::Run { .. } => {
                self.run(t.run.as_ref().ok_or_else(|| missing("run"))?, None, false)?;
                Ok(Json::Null)
            }
            Request::Tell { .. } => Err(missing("tell")),
        }
    }
}

impl HostInstance for CommandInstance {
    fn paths(&self) -> Paths {
        self.paths.clone()
    }

    fn send(&mut self, request: &Request, _unit: Option<u64>) -> Result<Response, CallError> {
        match self.answer(request) {
            Ok(value) => Ok(Response::Ok(value)),
            Err(CallError::Unit(error)) => Ok(Response::Error(error)),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_expand_as_podspec() {
        let template: Vec<String> = [
            "run",
            "{settings}",
            "{index}",
            "--out",
            "{out}/out",
            "--input={input}",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        let inputs = vec!["a=/s/a".to_owned(), "b=/s/b".to_owned()];
        assert_eq!(
            expand(
                &template,
                "/t/settings.json",
                "/t/out",
                "/scratch",
                Some(3),
                &inputs
            ),
            [
                "run",
                "/t/settings.json",
                "3",
                "--out",
                "/t/out/out",
                "--input=a=/s/a",
                "--input=b=/s/b"
            ]
        );
        assert_eq!(
            expand(
                &template,
                "/t/settings.json",
                "/t/out",
                "/scratch",
                Some(3),
                &[]
            ),
            ["run", "/t/settings.json", "3", "--out", "/t/out/out"]
        );
    }
}
