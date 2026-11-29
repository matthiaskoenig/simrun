//! What the commands print for the answers of the service, as `simrun.cli`
//! prints them: the JSON of `--json` (`json.dumps(..., indent=2)` of the
//! models, which is the JSON the service answers) and the tables and lines of
//! rich. The functions are pure, so the goldens of the python command line
//! (the python implementation of simrun 0.5 (its `scripts/rust_parity.py`)) check them.

use serde_json::{Value as Json, json};
use simrun_core::value::Value;

use crate::rich::{Column, Console, Table};

/// `str()` of a python value of a JSON document.
pub fn py_str(value: &Json) -> String {
    Value::from_json(value).py_str()
}

fn text<'a>(value: &'a Json, key: &str) -> &'a str {
    value.get(key).and_then(Json::as_str).unwrap_or_default()
}

/// The JSON of `--json`: `json.dumps(value, indent=2)` and a newline.
pub fn json(value: &Json) -> String {
    format!("{}\n", simrun_core::pyjson::dumps_indent(value, 2))
}

/// `format(value, "g")` of python.
pub fn format_g(value: f64) -> String {
    if !value.is_finite() {
        return simrun_core::pyfmt::repr_float(value);
    }
    if value == 0.0 {
        return if value.is_sign_negative() { "-0" } else { "0" }.to_owned();
    }
    let precision = 6;
    // the exponent of the value rounded to the precision
    let scientific = format!("{:.*e}", precision - 1, value);
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    if exponent < -4 || exponent >= precision as i32 {
        let mantissa = trim_zeros(mantissa);
        let sign = if exponent < 0 { '-' } else { '+' };
        format!("{mantissa}e{sign}{:02}", exponent.abs())
    } else {
        let decimals = (precision as i32 - 1 - exponent).max(0) as usize;
        trim_zeros(&format!("{value:.decimals$}")).to_owned()
    }
}

fn trim_zeros(text: &str) -> &str {
    if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.')
    } else {
        text
    }
}

/// `f"{value:.<decimals>f}"` of python.
pub fn fixed(value: f64, decimals: usize) -> String {
    format!("{value:.decimals$}")
}

/// A table of the command line.
fn table(columns: Vec<Column>) -> Table {
    Table::new(columns)
}

/// A row per run, `_runs_table`; the group only when a run has one.
pub fn runs_table(runs: &[Json]) -> Table {
    let grouped = runs.iter().any(|r| !text(r, "group").is_empty());
    let mut columns = vec![Column::whole("run"), Column::whole("state")];
    if grouped {
        columns.push(Column::fold("group"));
    }
    columns.extend([Column::fold("by"), Column::whole("priority")]);
    let mut table = table(columns);
    for run in runs {
        let mut row = vec![text(run, "id").to_owned(), text(run, "state").to_owned()];
        if grouped {
            row.push(text(run, "group").to_owned());
        }
        row.extend([
            text(run, "submitted_by").to_owned(),
            text(run, "priority").to_owned(),
        ]);
        table.row(row);
    }
    table
}

/// The summary of a run of its record, `RunSummary.of`.
pub fn summary_of(record: &Json) -> Json {
    let mut summary = serde_json::Map::new();
    for key in [
        "id",
        "state",
        "group",
        "submitted_by",
        "agent",
        "priority",
        "tasks",
        "created",
        "finished",
        "message",
    ] {
        summary.insert(
            key.to_owned(),
            record.get(key).cloned().unwrap_or(Json::Null),
        );
    }
    Json::Object(summary)
}

/// `submit` without following: the run and its state.
pub fn submitted(console: &Console, summary: &Json) -> String {
    console.text(&format!(
        "submitted [bold]{}[/bold] ({})",
        text(summary, "id"),
        text(summary, "state")
    ))
}

/// `submit` which follows the run: the run.
pub fn submitted_follow(console: &Console, summary: &Json) -> String {
    console.text(&format!("submitted [bold]{}[/bold]", text(summary, "id")))
}

/// A run and its state, and its message: `wait` and `cancel`.
pub fn state_line(console: &Console, summary: &Json, message: bool) -> String {
    let mut out = console.text(&format!(
        "{}: {}",
        text(summary, "id"),
        text(summary, "state")
    ));
    if message
        && let Some(m) = summary
            .get("message")
            .and_then(Json::as_str)
            .filter(|m| !m.is_empty())
    {
        out.push_str(&console.text(m));
    }
    out
}

/// The message of a run which was followed to its end.
pub fn message(console: &Console, summary: &Json) -> String {
    summary
        .get("message")
        .and_then(Json::as_str)
        .filter(|m| !m.is_empty())
        .map(|m| console.text(m))
        .unwrap_or_default()
}

/// The output files of a task, relative to its output: `(path, bytes)`.
pub fn output_files(files: &Json, run: &str, task: &str) -> Vec<(String, Json)> {
    let prefix = format!("runs/{run}/tasks/{task}/out/");
    files
        .as_array()
        .map(|files| {
            files
                .iter()
                .map(|f| {
                    let path = text(f, "path");
                    let path = path.strip_prefix(&prefix).unwrap_or(path).to_owned();
                    (path, f.get("bytes").cloned().unwrap_or(Json::Null))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `outputs --json`.
pub fn outputs_json(files: &[(String, Json)]) -> String {
    json(&Json::Array(
        files
            .iter()
            .map(|(path, bytes)| json!({"path": path, "bytes": bytes}))
            .collect(),
    ))
}

/// `outputs`: a table of the files.
pub fn outputs_table(console: &Console, files: &[(String, Json)]) -> String {
    let mut table = table(vec![Column::fold("path"), Column::number("bytes")]);
    for (path, bytes) in files {
        table.row(vec![path.clone(), py_str(bytes)]);
    }
    table.render(console)
}

/// `outputs --to`: how many files went where.
pub fn extracted(console: &Console, count: usize, to: &str) -> String {
    console.text(&format!("{count} files into {to}"))
}

/// `status`: the run, its message and its tasks with their units.
pub fn status(console: &Console, record: &Json, progress: &Json) -> String {
    let mut out = runs_table(&[summary_of(record)]).render(console);
    if let Some(m) = record
        .get("message")
        .and_then(Json::as_str)
        .filter(|m| !m.is_empty())
    {
        out.push_str(&console.text(m));
    }
    let mut table = table(vec![
        Column::fold("task"),
        Column::fold("state"),
        Column::number("done"),
        Column::number("total"),
    ]);
    if let Some(tasks) = record.get("tasks").and_then(Json::as_object) {
        for (task, state) in tasks {
            let counts = progress
                .get(task)
                .and_then(|p| p.get("counts"))
                .filter(|c| c.is_object());
            let count = |key: &str| {
                counts
                    .map(|c| py_str(c.get(key).unwrap_or(&Json::Null)))
                    .unwrap_or_default()
            };
            table.row(vec![
                task.clone(),
                state.as_str().unwrap_or_default().to_owned(),
                count("done"),
                count("total"),
            ]);
        }
    }
    out.push_str(&table.render(console));
    out
}

/// `compare`: the columns which have a value in a run.
pub fn compare(console: &Console, result: &Json) -> String {
    let rows: Vec<&Json> = result
        .get("rows")
        .and_then(Json::as_array)
        .map(|r| r.iter().collect())
        .unwrap_or_default();
    let columns: Vec<String> = result
        .get("columns")
        .and_then(Json::as_array)
        .map(|c| {
            c.iter()
                .filter_map(|c| c.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let columns: Vec<String> = columns
        .into_iter()
        .filter(|c| {
            rows.iter()
                .any(|row| row.get(c).is_some_and(|v| !v.is_null()))
        })
        .collect();
    let mut table = table(
        columns
            .iter()
            .map(|c| {
                if c == "run" || c == "state" {
                    Column::whole(c)
                } else {
                    Column::fold(c)
                }
            })
            .collect(),
    );
    for row in rows {
        table.row(
            columns
                .iter()
                .map(|c| match row.get(c) {
                    None | Some(Json::Null) => String::new(),
                    Some(value) => py_str(value),
                })
                .collect(),
        );
    }
    table.render(console)
}

/// `estimate`: the plan and the expected duration of every task.
pub fn estimate(console: &Console, plans: &Json) -> String {
    let mut table = table(vec![
        Column::fold("task"),
        Column::number("pods"),
        Column::number("cores"),
        Column::number("memory GiB"),
        Column::number("units"),
        Column::number("seconds"),
        Column::fold("resources"),
    ]);
    if let Some(plans) = plans.as_object() {
        for (task, e) in plans {
            let plan = e.get("plan").unwrap_or(&Json::Null);
            let shape = plan.get("shape").unwrap_or(&Json::Null);
            let number = |v: Option<&Json>| v.map(py_str).unwrap_or_default();
            let units = match plan.get("units") {
                None | Some(Json::Null) => String::new(),
                Some(units) => py_str(units),
            };
            let seconds = match e.get("seconds").and_then(Json::as_f64) {
                Some(s) => fixed(s, 0),
                None => String::new(),
            };
            table.row(vec![
                task.clone(),
                number(plan.get("pods")),
                number(shape.get("cores")),
                shape
                    .get("memory_gb")
                    .and_then(Json::as_f64)
                    .map(format_g)
                    .unwrap_or_default(),
                units,
                seconds,
                e.pointer("/resources/source")
                    .and_then(Json::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            ]);
        }
    }
    table.render(console)
}

/// `cleanup`: what was or would be removed.
pub fn cleanup(console: &Console, result: &Json) -> String {
    let verb = if result
        .get("dry_run")
        .and_then(Json::as_bool)
        .unwrap_or(false)
    {
        "would remove"
    } else {
        "removed"
    };
    let count = |key: &str| result.get(key).and_then(Json::as_array).map_or(0, Vec::len);
    let freed = result
        .get("bytes_freed")
        .and_then(Json::as_f64)
        .unwrap_or(0.0);
    let mut out = console.text(&format!(
        "{verb} {} runs, {} snapshots, {} GiB",
        count("runs"),
        count("snapshots"),
        fixed(freed / f64::from(1u32 << 30), 2)
    ));
    for run in result
        .get("runs")
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
    {
        out.push_str(&console.text(&format!("  {}", py_str(run))));
    }
    out
}

fn by_size(sizes: Option<&Json>) -> Vec<(String, f64)> {
    let mut items: Vec<(String, f64)> = sizes
        .and_then(Json::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.clone(), v.as_f64().unwrap_or(0.0)))
                .collect()
        })
        .unwrap_or_default();
    // the largest first, a tie in the order of the answer, as python's stable sort
    items.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    items
}

/// `usage`: the bytes per group and of the 20 largest runs.
pub fn usage(console: &Console, result: &Json) -> String {
    let gib = |size: f64| fixed(size / f64::from(1u32 << 30), 2);
    let mut groups = table(vec![Column::fold("group"), Column::number("GiB")]);
    for (group, size) in by_size(result.get("groups")) {
        groups.row(vec![
            if group.is_empty() {
                "(none)".to_owned()
            } else {
                group
            },
            gib(size),
        ]);
    }
    let mut runs = table(vec![Column::whole("run"), Column::number("GiB")]);
    for (run, size) in by_size(result.get("runs")).into_iter().take(20) {
        runs.row(vec![run, gib(size)]);
    }
    groups.render(console) + &runs.render(console)
}

/// The path as python's `Path` writes it: without `.` components, repeated or
/// trailing slashes.
pub fn pure_path(path: &str) -> String {
    let absolute = path.starts_with('/');
    let parts: Vec<&str> = path
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    let joined = parts.join("/");
    match (absolute, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".to_owned(),
        (false, false) => joined,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_as_python_formats_them() {
        let cases = [
            (2.0, "2"),
            (0.5, "0.5"),
            (1e-5, "1e-05"),
            (123_456.0, "123456"),
            (1_234_567.0, "1.23457e+06"),
            (0.0001, "0.0001"),
            (0.00015, "0.00015"),
            (100.0, "100"),
            (2.718_281_9, "2.71828"),
        ];
        for (value, expected) in cases {
            assert_eq!(format_g(value), expected, "{value}");
        }
        assert_eq!(fixed(2.5, 0), "2");
        assert_eq!(pure_path("./got/"), "got");
        assert_eq!(pure_path("/a//b/."), "/a/b");
    }
}
