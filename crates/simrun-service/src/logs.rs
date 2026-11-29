//! The logs of the pods of a task, kept in the run store, `simrun.service.logs`.
//!
//! The logs of a pod are gone with the pod, so the controller copies the logs of
//! the main containers of the pods of a task into `tasks/<task>/logs/` once the
//! task is final and its pods terminated (the last [`KEPT_TAIL_LINES`] lines): a
//! file `<pod>.log` per pod and `index.json`, the pods in their order, written
//! last, which marks the logs as kept. The API serves the kept logs first and the
//! logs of the live pods otherwise.

use std::collections::VecDeque;
use std::io;
use std::path::Path;

use serde_json::{Value as Json, json};
use simrun_core::backend::PodLog;
use simrun_exec::pyjson;

use crate::store::write_atomic;

/// The directory of the kept logs in a task directory.
pub const LOGS_DIR: &str = "logs";
/// The index of the kept logs, which marks them as kept.
pub const INDEX_FILE: &str = "index.json";
/// The lines of every pod an agent or a person gets by default.
pub const DEFAULT_TAIL_LINES: usize = 300;
/// The last lines of every pod kept in the store.
pub const KEPT_TAIL_LINES: usize = 100_000;
/// The text of a kept log whose file is missing.
pub const MISSING_LOG: &str = "(the kept log is missing)\n";

/// Whether the logs of a task are kept in its directory.
pub fn kept(task_dir: &Path) -> bool {
    task_dir.join(LOGS_DIR).join(INDEX_FILE).is_file()
}

/// Keep the logs of the pods of a task (oldest first) in `task_dir/logs`.
pub fn keep(task_dir: &Path, logs: &[PodLog]) -> io::Result<()> {
    let directory = task_dir.join(LOGS_DIR);
    std::fs::create_dir_all(&directory)?;
    let mut index = Vec::new();
    for log in logs {
        let name = format!("{}.log", log.pod);
        write_atomic(&directory.join(&name), &log.text)?;
        index.push(json!({"node": log.node, "pod": log.pod, "file": name}));
    }
    write_atomic(
        &directory.join(INDEX_FILE),
        &pyjson::dumps_indent(&Json::Array(index), 2),
    )
}

/// The last `lines` lines of a file (all without a limit), undecodable bytes
/// replaced, as python reads it with `errors="replace"`.
fn tail(path: &Path, lines: Option<usize>) -> io::Result<String> {
    let bytes = std::fs::read(path)?;
    let text = String::from_utf8_lossy(&bytes);
    let Some(limit) = lines else {
        return Ok(text.into_owned());
    };
    let mut last: VecDeque<&str> = VecDeque::with_capacity(limit.min(1024));
    for line in text.split_inclusive('\n') {
        if last.len() == limit {
            last.pop_front();
        }
        if limit > 0 {
            last.push_back(line);
        }
    }
    Ok(last.into_iter().collect())
}

/// The kept logs of a task, the last `tail_lines` lines of each; None when they
/// are not kept (yet).
pub fn read_kept(task_dir: &Path, tail_lines: Option<usize>) -> io::Result<Option<Vec<PodLog>>> {
    let directory = task_dir.join(LOGS_DIR);
    let text = match std::fs::read_to_string(directory.join(INDEX_FILE)) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let index: Vec<Json> =
        serde_json::from_str(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let field = |entry: &Json, name: &str| -> io::Result<String> {
        entry
            .get(name)
            .and_then(Json::as_str)
            .map(str::to_owned)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("an entry of the kept logs has no {name}"),
                )
            })
    };
    let mut logs = Vec::new();
    for entry in &index {
        let text = match tail(&directory.join(field(entry, "file")?), tail_lines) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => MISSING_LOG.to_owned(),
            Err(error) => return Err(error),
        };
        logs.push(PodLog {
            node: field(entry, "node")?,
            pod: field(entry, "pod")?,
            text,
            done: true,
        });
    }
    Ok(Some(logs))
}

/// The logs of the pods of a task as one text, each pod under a header.
pub fn render(logs: &[PodLog]) -> String {
    logs.iter()
        .map(|log| format!("==> {} ({}) <==\n{}", log.node, log.pod, log.text))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log(node: &str, text: &str) -> PodLog {
        PodLog {
            node: node.into(),
            pod: format!("wf-{node}"),
            text: text.into(),
            done: true,
        }
    }

    #[test]
    fn kept_logs_read_back_with_their_tails() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!kept(dir.path()));
        assert_eq!(read_kept(dir.path(), None).unwrap(), None);
        keep(dir.path(), &[log("a-w0", "1\n2\n3\n"), log("a-w1", "x")]).unwrap();
        assert!(kept(dir.path()));
        let index = std::fs::read_to_string(dir.path().join("logs/index.json")).unwrap();
        assert_eq!(
            index,
            "[\n  {\n    \"node\": \"a-w0\",\n    \"pod\": \"wf-a-w0\",\n    \"file\": \"wf-a-w0.log\"\n  },\n  {\n    \"node\": \"a-w1\",\n    \"pod\": \"wf-a-w1\",\n    \"file\": \"wf-a-w1.log\"\n  }\n]"
        );
        let read = read_kept(dir.path(), Some(2)).unwrap().unwrap();
        assert_eq!(read[0].text, "2\n3\n");
        assert_eq!(read[1].text, "x");
        std::fs::remove_file(dir.path().join("logs/wf-a-w1.log")).unwrap();
        let read = read_kept(dir.path(), None).unwrap().unwrap();
        assert_eq!(read[0].text, "1\n2\n3\n");
        assert_eq!(read[1].text, MISSING_LOG);
        assert_eq!(render(&read[..1]), "==> a-w0 (wf-a-w0) <==\n1\n2\n3\n");
    }
}
