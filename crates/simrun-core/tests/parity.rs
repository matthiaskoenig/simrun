//! The parity of the Rust core with the python implementation.
//!
//! The python implementation of simrun 0.5 (its `scripts/rust_parity.py`) ran on
//! the corpus and wrote its answers into `tests/data/parity/`, which are fixtures
//! since the python implementation retired (0.6.0): these tests run the Rust
//! implementation on the same inputs and compare. A change of an answer changes
//! its fixture with it, by hand, in the same commit.

use std::fs;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde_json::{Value as Json, json};
use simrun_core::admission::{Candidate, admit};
use simrun_core::estimate::{EstimateContext, EstimateError, estimate};
use simrun_core::manifest::{Format, Hint, Manifest, Registry};
use simrun_core::planner::{Node, ResolvedResources, plan_task};
use simrun_core::resources::{self, Observation};
use simrun_core::value::{Map, Value};
use simrun_core::workflow::{
    LoadError, Priority, ResourceOverride, SplitMode, TaskSpec, Workflow, load_document,
    load_workflow, workflow_yaml,
};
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

#[test]
fn workflows_are_written_as_workflow_yaml_writes_them() {
    let cases = read(&data().join("parity/workflow-yaml.json"));
    let cases = cases.as_array().unwrap();
    let mut failures = Failures(Vec::new());
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let body: Json = serde_json::from_str(case["body"].as_str().unwrap()).unwrap();
        let written = Workflow::from_json(&body).ok().map(|w| workflow_yaml(&w));
        let expected = case["yaml"].as_str();
        failures.check(written.as_deref() == expected, || {
            format!("{name}:\n{written:?}\n!=\n{expected:?}")
        });
        // the text reads back as the workflow it was written of
        if let Some(text) = &written {
            let again = yaml::safe_load(text)
                .ok()
                .and_then(|v| Workflow::from_value(&v).ok());
            failures.check(again == Workflow::from_json(&body).ok(), || {
                format!("{name}: does not read back")
            });
        }
    }
    failures.finish(cases.len());
}

#[test]
fn the_examples_round_trip() {
    for entry in fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples")).unwrap()
    {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "yaml") {
            continue;
        }
        let text = fs::read_to_string(&path).unwrap();
        let workflow = load_workflow(&text, "w.yaml").unwrap();
        let written = workflow_yaml(&workflow);
        assert_eq!(
            load_workflow(&written, "w.yaml").unwrap(),
            workflow,
            "{}",
            path.display()
        );
        assert_eq!(
            workflow_yaml(&load_workflow(&written, "w.yaml").unwrap()),
            written
        );
    }
}

fn registry_of(manifests: &Json) -> Registry {
    let mut registry = Registry::default();
    for manifest in manifests.as_array().unwrap() {
        registry
            .add(Manifest::from_json(manifest.clone()).unwrap())
            .unwrap();
    }
    registry
}

#[test]
fn resources_are_resolved_as_the_service_resolves_them() {
    let golden = read(&data().join("parity/resources.json"));
    let mut registry = Registry::builtin();
    for manifest in golden["manifests"].as_array().unwrap() {
        registry
            .add(Manifest::from_json(manifest.clone()).unwrap())
            .unwrap();
    }
    let cases = golden["cases"].as_array().unwrap();
    let mut failures = Failures(Vec::new());
    for case in cases {
        let name = case["name"].as_str().unwrap();
        if let Some(expected) = case.get("resolved") {
            let observations: Vec<Observation> =
                serde_json::from_value(case["observations"].clone()).unwrap();
            let hint: Hint = serde_json::from_value(case["hint"].clone()).unwrap();
            let resources: Option<ResourceOverride> =
                serde_json::from_value(case["override"].clone()).unwrap();
            let got =
                serde_json::to_value(resources::resolve(&observations, &hint, resources.as_ref()))
                    .unwrap();
            failures.check(&got == expected, || format!("{name}: {got} != {expected}"));
        } else {
            let task_type = registry.get(case["type"].as_str().unwrap()).unwrap();
            let Value::Map(settings) = from_typed(&case["settings"]) else {
                panic!("{name}: settings are a mapping")
            };
            let settings: IndexMap<String, Value> = settings
                .iter()
                .map(|(k, v)| (k.py_str(), v.clone()))
                .collect();
            let key =
                resources::resource_key(task_type, &settings, case["model"].as_str().unwrap());
            let expected = case["key"].as_str().unwrap();
            failures.check(key.text() == expected, || {
                format!("{name}: {:?} != {expected:?}", key.text())
            });
        }
    }
    failures.finish(cases.len());
}

#[test]
fn workflows_are_estimated_as_the_service_estimates_them() {
    let golden = read(&data().join("parity/estimate.json"));
    let registry = registry_of(&golden["manifests"]);
    let contexts: Vec<EstimateContext> =
        serde_json::from_value(golden["contexts"].clone()).unwrap();
    let cases = golden["cases"].as_array().unwrap();
    let mut failures = Failures(Vec::new());
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let request = &case["request"];
        let context = &contexts[case["context"].as_u64().unwrap() as usize];
        let workflow = Workflow::from_json(&request["workflow"]).unwrap();
        let split: Option<SplitMode> =
            serde_json::from_value(request.get("split").cloned().unwrap_or(Json::Null)).unwrap();
        let reserve = request.get("reserve").and_then(Json::as_str);
        let got = match estimate(&workflow, split, reserve, &registry, context) {
            Ok(planned) => json!({"status": 200, "answer": planned}),
            Err(EstimateError::Refused { status, detail }) => {
                json!({"status": status, "answer": {"detail": detail}})
            }
            Err(EstimateError::NeedsService(why)) => json!({"needs service": why}),
        };
        let expected = json!({"status": case["status"], "answer": case["answer"]});
        failures.check(got == expected, || format!("{name}: {got} != {expected}"));
    }
    failures.finish(cases.len());
}

#[test]
fn admissions_are_those_of_the_python_backend() {
    let cases = read(&data().join("parity/admission.json"));
    let cases = cases.as_array().unwrap();
    let mut failures = Failures(Vec::new());
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let candidates: Vec<Candidate> = case["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| Candidate {
                min_cores: c["min_cores"].as_i64().unwrap(),
                max_cores: c["max_cores"].as_i64().unwrap(),
                memory_base_gb: c["memory_base_gb"].as_f64().unwrap(),
                per_worker_gb: c["per_worker_gb"].as_f64().unwrap(),
                work_s: c["work_s"].as_f64(),
            })
            .collect();
        let got: Vec<(i64, i64)> = admit(
            case["free_cores"].as_i64().unwrap(),
            case["free_memory_gb"].as_f64().unwrap(),
            case["idle"].as_bool().unwrap(),
            &candidates,
        )
        .iter()
        .map(|g| (g.cores, g.memory_gb))
        .collect();
        let expected: Vec<(i64, i64)> = case["grants"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| {
                (
                    g["cores"].as_i64().unwrap(),
                    g["memory_gb"].as_i64().unwrap(),
                )
            })
            .collect();
        failures.check(got == expected, || {
            format!("{name}: {got:?} != {expected:?}")
        });
    }
    failures.finish(cases.len());
}
