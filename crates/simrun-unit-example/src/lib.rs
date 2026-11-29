//! `demo.squares` as an implementation of the unit ABI `simrun.unit/1`, the
//! example and the template of a unit module.
//!
//! The same code is the native implementation `demo.squares` of the harness
//! (`simrun-exec`) and, built for `wasm32-wasip1`, a unit module:
//!
//! ```bash
//! cargo build --target wasm32-wasip1 --profile unit -p simrun-unit-example
//! simrun-abi check target/wasm32-wasip1/unit/simrun_unit_example.wasm --settings '{"n": 5}'
//! ```
//!
//! A unit writes `{"i": <i>, "square": <i*i>}` into `out/squares/<i>.json`,
//! byte for byte what the python implementation (`simrun.demo`) writes, and
//! the merge answers the summary `{"sum": ..., "n": ...}`. With the setting
//! `echo` a unit reports progress and asks the host service `simrun.echo/1`
//! (which every host provides) for its output and writes the answer: the
//! example of an operation which asks the host (an [`Ask`], answered by a
//! `tell`).

use std::time::Duration;

use serde::Deserialize;
use serde_json::json;
use simrun_unit::{
    Ask, Context, Describe, Instance, Json, Request, Response, UnitError, Units, settings_of,
};

/// The name of the task type.
pub const NAME: &str = "demo.squares";
/// The output port.
pub const PORT: &str = "squares";
/// The service a unit asks with the setting `echo`.
pub const ECHO: &str = "simrun.echo/1";

/// The settings, those of `simrun.demo.SquaresSettings` and `echo`.
#[derive(Debug, Clone, Deserialize)]
pub struct Settings {
    /// The number of units.
    pub n: i64,
    /// Seconds each unit sleeps.
    #[serde(default)]
    pub sleep_s: f64,
    /// The index of a unit which fails.
    #[serde(default)]
    pub fail_at: Option<i64>,
    /// Megabytes each unit allocates.
    #[serde(default)]
    pub memory_mb: u64,
    /// Whether a unit reports its square as progress and asks `simrun.echo/1`
    /// for its output, the interactions of a unit with its host.
    #[serde(default)]
    pub echo: bool,
    /// A fault, for the tests of the conformance kit: `torn` writes an output
    /// in two parts under its final name, `split` writes the number of units
    /// the instance computed, `random` a random number.
    #[serde(default)]
    pub fault: Option<String>,
}

/// The output of a unit as python's `json.dumps` writes it.
pub fn unit_json(index: i64, square: i64) -> String {
    format!("{{\"i\": {index}, \"square\": {square}}}")
}

/// `demo.squares`.
#[derive(Debug, Default, Clone, Copy)]
pub struct Squares;

impl Units for Squares {
    fn describe(&self) -> Describe {
        Describe::new(NAME, &["count_units", "setup", "unit", "merge"], &[ECHO])
    }

    fn instance(&self) -> Box<dyn Instance> {
        Box::new(SquaresInstance::default())
    }
}

/// An instance: the unit which waits for the answer of its ask.
#[derive(Debug, Default)]
pub struct SquaresInstance {
    asked: Option<(String, Option<String>)>,
    computed: u64,
}

fn io(error: &std::io::Error, what: &str) -> UnitError {
    UnitError::failed(format!("{what}: {error}"))
}

fn unit_path(out: &str, index: i64) -> String {
    format!("{out}/{PORT}/{index}.json")
}

impl SquaresInstance {
    fn unit(
        &mut self,
        settings: &Json,
        index: u64,
        out: &str,
        cx: &Context<'_>,
    ) -> Result<Response, UnitError> {
        let settings: Settings = settings_of(settings)?;
        let index =
            i64::try_from(index).map_err(|_| UnitError::settings(format!("no index: {index}")))?;
        // the ballast of a unit, every page touched
        let bytes = usize::try_from(settings.memory_mb.saturating_mul(1 << 20))
            .map_err(|_| UnitError::settings(format!("no memory of {} MB", settings.memory_mb)))?;
        let mut ballast = vec![0u8; bytes];
        for byte in ballast.iter_mut().step_by(4096) {
            *byte = 1;
        }
        std::thread::sleep(Duration::from_secs_f64(settings.sleep_s.max(0.0)));
        drop(ballast);
        if settings.fail_at == Some(index) {
            return Err(UnitError::failed(format!("unit {index} failed on request")));
        }
        let path = unit_path(out, index);
        if settings.echo {
            (cx.progress)(&json!({"square": index * index}));
            self.asked = Some((path, settings.fault));
            return Ok(Response::Ask(Ask {
                service: ECHO.to_owned(),
                requests: vec![json!({"i": index, "square": index * index})],
            }));
        }
        self.write_unit(
            cx,
            out,
            &path,
            index,
            index * index,
            settings.fault.as_deref(),
        )?;
        Ok(Response::ok(Json::Null))
    }

    fn told(
        &mut self,
        answers: Option<Vec<Json>>,
        error: Option<UnitError>,
        cx: &Context<'_>,
    ) -> Result<Response, UnitError> {
        let (path, fault) = self
            .asked
            .take()
            .ok_or_else(|| UnitError::failed("a tell without an ask"))?;
        if let Some(error) = error {
            return Err(UnitError::failed(format!("{ECHO}: {}", error.message)));
        }
        let answer = answers
            .and_then(|a| a.into_iter().next())
            .ok_or_else(|| UnitError::failed(format!("{ECHO} answered nothing")))?;
        let field = |name: &str| {
            answer
                .get(name)
                .and_then(Json::as_i64)
                .ok_or_else(|| UnitError::failed(format!("{ECHO} answered no {name}: {answer}")))
        };
        let out = path.rsplitn(3, '/').nth(2).unwrap_or_default().to_owned();
        self.write_unit(
            cx,
            &out,
            &path,
            field("i")?,
            field("square")?,
            fault.as_deref(),
        )?;
        Ok(Response::ok(Json::Null))
    }

    fn write_unit(
        &mut self,
        cx: &Context<'_>,
        out: &str,
        path: &str,
        index: i64,
        square: i64,
        fault: Option<&str>,
    ) -> Result<(), UnitError> {
        let dir = format!("{out}/{PORT}");
        cx.fs.create_dir_all(&dir).map_err(|e| io(&e, &dir))?;
        self.computed += 1;
        let text = match fault {
            Some("split") => format!(
                "{{\"i\": {index}, \"square\": {square}, \"computed\": {}}}",
                self.computed
            ),
            Some("random") => {
                use std::hash::{BuildHasher, Hasher};
                let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
                hasher.write_i64(index);
                format!(
                    "{{\"i\": {index}, \"square\": {square}, \"random\": {}}}",
                    hasher.finish()
                )
            }
            Some("torn") => return torn(path, &unit_json(index, square)),
            _ => unit_json(index, square),
        };
        cx.fs.write(path, text.as_bytes()).map_err(|e| io(&e, path))
    }
}

/// Write a file in two parts under its final name, with work between them:
/// what a unit must not do, the fault `torn`.
fn torn(path: &str, text: &str) -> Result<(), UnitError> {
    use std::io::Write;
    let mut file = std::fs::File::create(path).map_err(|e| io(&e, path))?;
    let (head, tail) = text.split_at(text.len() / 2);
    file.write_all(head.as_bytes()).map_err(|e| io(&e, path))?;
    file.flush().map_err(|e| io(&e, path))?;
    let mut x = 0u64;
    for i in 0..4_000_000u64 {
        x = std::hint::black_box(x.wrapping_mul(31).wrapping_add(i));
    }
    std::hint::black_box(x);
    file.write_all(tail.as_bytes()).map_err(|e| io(&e, path))
}

fn merge(settings: &Json, out: &str, cx: &Context<'_>) -> Result<Json, UnitError> {
    let settings: Settings = settings_of(settings)?;
    let mut total: i64 = 0;
    for index in 0..settings.n {
        let path = unit_path(out, index);
        let bytes = cx.fs.read(&path).map_err(|e| io(&e, &path))?;
        let unit: Json = serde_json::from_slice(&bytes)
            .map_err(|e| UnitError::failed(format!("{path}: {e}")))?;
        total += unit
            .get("square")
            .and_then(Json::as_i64)
            .ok_or_else(|| UnitError::failed(format!("{path} has no square")))?;
    }
    Ok(json!({"sum": total, "n": settings.n}))
}

impl Instance for SquaresInstance {
    fn call(&mut self, request: Request, cx: &Context<'_>) -> Response {
        let result = match request {
            Request::CountUnits { settings } => settings_of::<Settings>(&settings).and_then(|s| {
                u64::try_from(s.n)
                    .map(Response::ok)
                    .map_err(|_| UnitError::settings(format!("n is negative: {}", s.n)))
            }),
            Request::Setup { paths, .. } => {
                let dir = format!("{}/{PORT}", paths.out);
                cx.fs
                    .create_dir_all(&dir)
                    .map(|()| Response::ok(Json::Null))
                    .map_err(|e| io(&e, &dir))
            }
            Request::Unit {
                settings,
                index,
                paths,
            } => self.unit(&settings, index, &paths.out, cx),
            Request::Tell { answers, error } => self.told(answers, error, cx),
            Request::Merge { settings, paths } => {
                merge(&settings, &paths.out, cx).map(Response::Ok)
            }
            other => Err(UnitError::unsupported(other.op())),
        };
        result.unwrap_or_else(Response::Error)
    }
}

#[cfg(target_arch = "wasm32")]
simrun_unit::export_units!(crate::Squares);

#[cfg(test)]
mod tests {
    use super::*;
    use simrun_unit::{MemoryFs, Paths, TaskFs};

    fn call(instance: &mut dyn Instance, fs: &MemoryFs, request: Request) -> Response {
        let cx = Context {
            fs,
            progress: &|_| {},
        };
        instance.call(request, &cx)
    }

    #[test]
    fn squares_in_memory() {
        let fs = MemoryFs::default();
        let mut instance = Squares.instance();
        let settings = json!({"n": 4});
        let paths = Paths::guest([]);
        assert_eq!(
            call(
                &mut *instance,
                &fs,
                Request::CountUnits {
                    settings: settings.clone()
                }
            ),
            Response::ok(4)
        );
        call(
            &mut *instance,
            &fs,
            Request::Setup {
                settings: settings.clone(),
                paths: paths.clone(),
            },
        );
        for index in 0..4 {
            let r = call(
                &mut *instance,
                &fs,
                Request::Unit {
                    settings: settings.clone(),
                    index,
                    paths: paths.clone(),
                },
            );
            assert_eq!(r, Response::ok(Json::Null));
        }
        assert_eq!(
            fs.read("/out/squares/3.json").unwrap(),
            b"{\"i\": 3, \"square\": 9}"
        );
        assert_eq!(
            call(&mut *instance, &fs, Request::Merge { settings, paths }),
            Response::ok(json!({"sum": 14, "n": 4}))
        );
    }

    #[test]
    fn a_unit_asks_the_echo_service() {
        let fs = MemoryFs::default();
        let mut instance = Squares.instance();
        let settings = json!({"n": 3, "echo": true});
        let paths = Paths::guest([]);
        let asked = call(
            &mut *instance,
            &fs,
            Request::Unit {
                settings,
                index: 2,
                paths,
            },
        );
        let Response::Ask(ask) = asked else {
            panic!("{asked:?}")
        };
        assert_eq!(ask.service, ECHO);
        let told = call(
            &mut *instance,
            &fs,
            Request::Tell {
                answers: Some(ask.requests),
                error: None,
            },
        );
        assert_eq!(told, Response::ok(Json::Null));
        assert_eq!(
            fs.read("/out/squares/2.json").unwrap(),
            b"{\"i\": 2, \"square\": 4}"
        );
    }

    #[test]
    fn failures() {
        let fs = MemoryFs::default();
        let mut instance = Squares.instance();
        let r = call(
            &mut *instance,
            &fs,
            Request::Unit {
                settings: json!({"n": 3, "fail_at": 1}),
                index: 1,
                paths: Paths::guest([]),
            },
        );
        assert_eq!(r, Response::failed("unit 1 failed on request"));
        let r = call(
            &mut *instance,
            &fs,
            Request::CountUnits {
                settings: json!({"m": 3}),
            },
        );
        assert!(matches!(
            r,
            Response::Error(UnitError {
                kind: simrun_unit::ErrorKind::Settings,
                ..
            })
        ));
        let r = call(
            &mut *instance,
            &fs,
            Request::Run {
                settings: json!({"n": 1}),
                paths: Paths::guest([]),
            },
        );
        assert!(matches!(
            r,
            Response::Error(UnitError {
                kind: simrun_unit::ErrorKind::Unsupported,
                ..
            })
        ));
    }
}
