//! The output of the commands is the output of the python command line: the
//! goldens of the python implementation of simrun 0.5 (its `scripts/rust_parity.py`) (`tests/data/output.json`) give the
//! answers of the python service and what `simrun.cli` prints for each at the
//! widths of a console, with `--json` and without.

use serde_json::Value as Json;
use simrun_cli::render;
use simrun_cli::rich::Console;

fn output(name: &str, answer: &Json, console: &Console, as_json: bool) -> String {
    let command = name.split('-').next().unwrap_or_default();
    match (command, as_json) {
        (
            "list" | "compare" | "usage" | "cleanup" | "estimate" | "wait" | "cancel" | "submit",
            true,
        ) => render::json(answer),
        ("status", true) => render::json(
            &serde_json::json!({"run": answer["record"], "progress": answer["progress"]}),
        ),
        ("outputs", _) => {
            let files = render::output_files(
                &answer["files"],
                answer["run"].as_str().unwrap(),
                answer["task"].as_str().unwrap(),
            );
            if as_json {
                render::outputs_json(&files)
            } else {
                render::outputs_table(console, &files)
            }
        }
        ("list", false) => render::runs_table(answer.as_array().unwrap()).render(console),
        ("wait", false) => render::state_line(console, answer, true),
        ("cancel", false) => render::state_line(console, answer, false),
        ("submit", false) => render::submitted(console, answer),
        ("status", false) => render::status(console, &answer["record"], &answer["progress"]),
        ("compare", false) => render::compare(console, answer),
        ("usage", false) => render::usage(console, answer),
        ("cleanup", false) => render::cleanup(console, answer),
        ("estimate", false) => render::estimate(console, answer),
        other => panic!("no command {other:?}"),
    }
}

#[test]
fn the_output_is_the_output_of_the_python_command_line() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/output.json");
    let goldens: Json = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let mut failed = Vec::new();
    let cases = goldens["cases"].as_array().unwrap();
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let width = usize::try_from(case["width"].as_u64().unwrap()).unwrap();
        let as_json = case["json"].as_bool().unwrap();
        let answer = &goldens["answers"][name];
        let printed = output(name, answer, &Console::plain(width), as_json);
        if printed != case["stdout"].as_str().unwrap() {
            failed.push(format!(
                "{name} at {width}{}:\n{printed}\nexpected:\n{}",
                if as_json { " --json" } else { "" },
                case["stdout"].as_str().unwrap()
            ));
        }
    }
    assert!(
        failed.is_empty(),
        "{} of {} differ:\n{}",
        failed.len(),
        cases.len(),
        failed.join("\n")
    );
}
