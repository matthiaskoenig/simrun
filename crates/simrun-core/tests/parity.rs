//! The parity of the Rust core with the python implementation.
//!
//! `scripts/rust_parity.py` runs the python implementation on the corpus and
//! writes its answers into `tests/data/parity/`; these tests run the Rust
//! implementation on the same inputs and compare. A golden which is out of date
//! fails `tests/test_rust_parity.py` of the python tests.

use std::fs;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde_json::{Value as Json, json};
use simrun_core::manifest::{Format, Manifest, Registry};
use simrun_core::planner::{Node, ResolvedResources, plan_task};
use simrun_core::value::{Map, Value};
use simrun_core::workflow::{LoadError, Priority, SplitMode, TaskSpec, Workflow, load_document};
use simrun_core::{validate, validate_workflow, yaml};

fn data() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data")
}

fn read(path: &Path) -> Json {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

/// A value of the typed encoding of the goldens.
fn from_typed(json: &Json) -> Value {
    match json {
        Json::Null => Value::Null,
        Json::Bool(b) => Value::Bool(*b),
        Json::String(s) => Value::Str(s.clone()),
        Json::Array(items) => Value::List(items.iter().map(from_typed).collect()),
        Json::Object(obj) => {
            if let Some(Json::String(i)) = obj.get("int") {
                Value::Int(i.parse().unwrap())
            } else if let Some(Json::String(f)) = obj.get("float") {
                Value::Float(f.parse().unwrap())
            } else if obj.contains_key("timestamp") {
                Value::Timestamp(String::new())
            } else {
                let pairs = obj["map"].as_array().unwrap();
                let mut map = Map::new();
                for pair in pairs {
                    map.insert(from_typed(&pair[0]), from_typed(&pair[1]));
                }
                Value::Map(map)
            }
        }
        Json::Number(_) => panic!("the goldens tag their numbers"),
    }
}

fn sbmlsim_registry() -> Registry {
    let mut registry = Registry::builtin();
    let mut paths: Vec<PathBuf> = fs::read_dir(data().join("manifests/sbmlsim"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    paths.sort();
    for path in paths {
        let text = fs::read_to_string(&path).unwrap();
        let manifest = Manifest::parse(&text, Format::Json, |_| Err("no files".into()))
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        registry.add(manifest).unwrap();
    }
    registry
}

/// A failure of a case, collected so that a run names every failing case.
struct Failures(Vec<String>);

impl Failures {
    fn check(&mut self, ok: bool, what: impl FnOnce() -> String) {
        if !ok {
            self.0.push(what());
        }
    }

    fn finish(self, total: usize) {
        assert!(
            self.0.is_empty(),
            "{} of {total} cases differ:\n{}",
            self.0.len(),
            self.0
                .iter()
                .take(40)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
}

#[test]
fn yaml_is_read_as_pyyaml_reads_it() {
    let cases = read(&data().join("parity/yaml.json"));
    let cases = cases.as_array().unwrap();
    let mut failures = Failures(Vec::new());
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let loaded = yaml::safe_load(case["text"].as_str().unwrap());
        if case["error"].as_bool().unwrap() {
            failures.check(loaded.is_err(), || {
                format!("{name}: read {loaded:?}, PyYAML refuses it")
            });
        } else {
            match loaded {
                Ok(value) => failures.check(value.typed() == case["data"], || {
                    format!("{name}: {} != {}", value.typed(), case["data"])
                }),
                Err(e) => failures
                    .0
                    .push(format!("{name}: refused ({e}), PyYAML reads it")),
            }
        }
    }
    failures.finish(cases.len());
}

fn load_result(value: &Value) -> Json {
    match load_document(value, "w.yaml") {
        Ok(workflow) => {
            json!({"order": workflow.order().unwrap().iter().map(|t| t.id.clone()).collect::<Vec<_>>()})
        }
        Err(LoadError::NotAMapping { .. }) => json!({"refusal": "not a mapping"}),
        Err(LoadError::Keywords { .. }) => json!({"refusal": "keywords"}),
        Err(LoadError::Structure(e)) => json!({"refusal": "structure", "message": e.0}),
        Err(LoadError::Fields { errors, .. }) => json!({
            "refusal": "fields",
            "errors": errors.iter().map(ToString::to_string).collect::<Vec<_>>(),
        }),
        Err(LoadError::Yaml { .. }) => unreachable!("a document is read"),
    }
}

fn check_workflows(file: &str, registry: &Registry) {
    let path = data().join("parity").join(file);
    if !path.exists() {
        return;
    }
    let cases = read(&path);
    let cases = cases.as_array().unwrap();
    let mut failures = Failures(Vec::new());
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let value = from_typed(&case["data"]);
        if case["validate"].get("crash").is_none() {
            let got = serde_json::to_value(validate(&value, registry)).unwrap();
            failures.check(got == case["validate"], || {
                format!("{name}: validate {got} != {}", case["validate"])
            });
        }
        let got = load_result(&value);
        failures.check(got == case["load"], || {
            format!("{name}: load {got} != {}", case["load"])
        });
    }
    failures.finish(cases.len());
}

#[test]
fn workflows_are_validated_as_the_service_validates_them() {
    check_workflows("workflows-builtin.json", &Registry::builtin());
}

#[test]
fn workflows_of_sbmlsim_are_validated_as_the_service_validates_them() {
    check_workflows("workflows-sbmlsim.json", &sbmlsim_registry());
}

#[test]
fn settings_are_validated_as_pydantic_validates_them() {
    let registry = sbmlsim_registry();
    let mut paths: Vec<PathBuf> = fs::read_dir(data().join("parity/settings"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    paths.sort();
    let mut failures = Failures(Vec::new());
    let mut total = 0;
    for path in paths {
        let golden = read(&path);
        let type_name = golden["type"].as_str().unwrap();
        let manifest = registry.get(type_name).unwrap();
        let base_dump = (!golden["base_dump"].is_null()).then(|| from_typed(&golden["base_dump"]));
        for case in golden["cases"].as_array().unwrap() {
            total += 1;
            let name = format!("{type_name} {}", case["name"].as_str().unwrap());
            let settings = from_typed(&case["settings"]);
            let workflow = Workflow {
                name: "w".into(),
                tasks: vec![TaskSpec {
                    id: "t".into(),
                    task_type: type_name.into(),
                    settings: settings
                        .as_map()
                        .unwrap()
                        .iter()
                        .map(|(k, v)| (k.py_str(), v.clone()))
                        .collect(),
                    inputs: IndexMap::new(),
                    split: None,
                    resources: None,
                    stage: Vec::new(),
                }],
                split: SplitMode::Fastest,
                reserve: None,
            };
            let errors = validate_workflow(&workflow, &registry);
            let expected: Vec<String> = serde_json::from_value(case["errors"].clone()).unwrap();
            failures.check(errors == expected, || {
                format!("{name}: {errors:?} != {expected:?}")
            });
            if let (Some(base), Some(changes)) = (&base_dump, case.get("changes")) {
                let mut dump = base.as_map().unwrap().clone();
                for (k, v) in from_typed(changes).as_map().unwrap().iter() {
                    dump.insert(k.clone(), v.clone());
                }
                let expected = Value::Map(dump).typed();
                match manifest.validate_settings(&settings) {
                    Ok(got) => failures.check(got.typed() == expected, || {
                        format!("{name}: dump {} != {expected}", got.typed())
                    }),
                    Err(e) => failures.0.push(format!("{name}: refused {e:?}")),
                }
            }
        }
    }
    failures.finish(total);
}

/// Whether two values are equal, an integer and a float by their value: the
/// python implementation keeps an integer where a float default is an integer.
fn same_numbers(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Int(x), Value::Float(y)) | (Value::Float(y), Value::Int(x)) => *x as f64 == *y,
        (Value::List(x), Value::List(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(a, b)| same_numbers(a, b))
        }
        (Value::Map(x), Value::Map(y)) => {
            x.len() == y.len()
                && x.iter()
                    .zip(y.iter())
                    .all(|((ka, va), (kb, vb))| ka == kb && same_numbers(va, vb))
        }
        _ => a == b,
    }
}

fn inline_type(spec: &Json) -> Manifest {
    let name = spec["name"].as_str().unwrap();
    if name == "command" {
        return Registry::builtin().get("command").unwrap().clone();
    }
    let splittable = spec["splittable"].as_bool().unwrap();
    let implementation = if splittable {
        json!({"kind": "python", "count_units": "m:count", "unit": "m:unit", "merge": "m:merge"})
    } else {
        json!({"kind": "command", "run": ["run", "{settings}"]})
    };
    Manifest::from_json(json!({
        "format": "simrun.task-type/1",
        "name": name,
        "settings": {"properties": {}, "title": "_S", "type": "object"},
        "uses_cores": spec["uses_cores"],
        "splittable": splittable,
        "implementations": [implementation],
    }))
    .unwrap()
}

#[test]
fn plans_are_the_plans_of_the_python_planner() {
    let cases = read(&data().join("parity/planner.json"));
    let cases = cases.as_array().unwrap();
    let mut failures = Failures(Vec::new());
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let task_type = inline_type(&case["type"]);
        let task = TaskSpec {
            id: "t".into(),
            task_type: task_type.name.clone(),
            settings: match Value::from_json(&case["settings"]) {
                Value::Map(m) => m.iter().map(|(k, v)| (k.py_str(), v.clone())).collect(),
                _ => IndexMap::new(),
            },
            inputs: IndexMap::new(),
            split: None,
            resources: None,
            stage: Vec::new(),
        };
        let resources: ResolvedResources =
            serde_json::from_value(case["resources"].clone()).unwrap();
        let nodes: Vec<Node> = case["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| {
                let mut node = Node::new(
                    n["name"].as_str().unwrap(),
                    n["cores"].as_i64().unwrap(),
                    n["memory_gb"].as_f64().unwrap(),
                );
                node.gpus = n["gpus"].as_i64().unwrap();
                node.reserved_by = n["reserved_by"].as_str().map(str::to_owned);
                node
            })
            .collect();
        let mode: SplitMode = serde_json::from_value(case["mode"].clone()).unwrap();
        let priority: Priority = serde_json::from_value(case["priority"].clone()).unwrap();
        let planned = plan_task(
            &task,
            &task_type,
            &resources,
            &nodes,
            mode,
            priority,
            case["units"].as_i64(),
            case["pod_start_s"].as_f64().unwrap(),
        );
        match planned {
            Ok(planned) => {
                let got = Value::from_json(&serde_json::to_value(&planned.plan).unwrap());
                let warnings: Vec<String> =
                    serde_json::from_value(case["warnings"].clone()).unwrap();
                match case.get("plan") {
                    Some(plan) => failures.check(same_numbers(&got, &from_typed(plan)), || {
                        format!("{name}: {} != {}", got.typed(), plan)
                    }),
                    None => failures
                        .0
                        .push(format!("{name}: planned, python refused it")),
                }
                failures.check(planned.warnings == warnings, || {
                    format!("{name}: warnings {:?} != {warnings:?}", planned.warnings)
                });
            }
            Err(error) => {
                if case.get("crash").is_some() {
                    continue;
                }
                let expected = case.get("error").and_then(Json::as_str);
                failures.check(expected == Some(error.0.as_str()), || {
                    format!("{name}: {error} != {expected:?}")
                });
            }
        }
    }
    failures.finish(cases.len());
}

#[test]
fn the_views_of_the_types_are_those_of_the_service() {
    for (file, registry) in [
        ("views-builtin.json", Registry::builtin()),
        ("views-sbmlsim.json", sbmlsim_registry()),
    ] {
        let path = data().join("parity").join(file);
        if !path.exists() {
            continue;
        }
        let views = read(&path);
        for (name, view) in views.as_object().unwrap() {
            let manifest = registry.get(name).unwrap();
            assert_eq!(&manifest.view(), view, "{name}");
        }
    }
}
