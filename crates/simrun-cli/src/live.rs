//! The following of a run to its end, `simrun.cli._follow`: on a terminal a
//! table of its tasks drawn again four times a second, so the elapsed time
//! ticks between events; else a line whenever the state of the run or of a
//! task changed.

use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value as Json;
use simrun_client::api::Live;
use simrun_client::{Client, Error};

use crate::render::summary_of;
use crate::rich::{Column, Console, Table};

/// The state of the tasks of a run as the waiting shows it, `_RunView`.
#[derive(Debug, Default)]
pub struct RunView {
    run: Option<Json>,
    progress: serde_json::Map<String, Json>,
    since: HashMap<String, Instant>,
    until: HashMap<String, Instant>,
}

fn tasks(run: &Json) -> Vec<(String, String)> {
    run.get("tasks")
        .and_then(Json::as_object)
        .map(|t| {
            t.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_owned()))
                .collect()
        })
        .unwrap_or_default()
}

impl RunView {
    /// Take the latest run and progress, and time the tasks.
    pub fn update(&mut self, live: &Live) {
        if let Some(run) = &live.run {
            self.run = Some(run.clone());
        }
        if let Some(progress) = &live.progress {
            self.progress.clone_from(progress);
        }
        let now = Instant::now();
        let Some(run) = &self.run else {
            return;
        };
        for (task, state) in tasks(run) {
            if state != "waiting" && state != "queued" {
                self.since.entry(task.clone()).or_insert(now);
            }
            if matches!(state.as_str(), "done" | "failed" | "skipped") {
                self.until.entry(task).or_insert(now);
            }
        }
    }

    /// Units done/total of a task, empty for a task without a ledger.
    fn units(&self, task: &str) -> String {
        let counts = self
            .progress
            .get(task)
            .and_then(|p| p.get("counts"))
            .filter(|c| c.is_object());
        let number = |key: &str| {
            counts
                .and_then(|c| c.get(key))
                .and_then(Json::as_i64)
                .unwrap_or(0)
        };
        if counts.is_some() && number("total") != 0 {
            format!("{}/{}", number("done"), number("total"))
        } else {
            String::new()
        }
    }

    /// Seconds since the task left the queue, empty before.
    fn elapsed(&self, task: &str) -> String {
        let Some(since) = self.since.get(task) else {
            return String::new();
        };
        let end = self.until.get(task).copied().unwrap_or_else(Instant::now);
        format!("{:.0} s", end.duration_since(*since).as_secs_f64())
    }

    /// The run and its state.
    fn title(&self) -> String {
        match &self.run {
            Some(run) => format!("{}: {}", text(run, "id"), text(run, "state")),
            None => "waiting".to_owned(),
        }
    }

    /// A row per task: id, state, units, elapsed.
    pub fn table(&self) -> Table {
        let mut table = Table::new(vec![
            Column::fold("task"),
            Column::fold("state"),
            Column::number("units"),
            Column::number("elapsed"),
        ]);
        table.title = Some(self.title());
        for (task, state) in self.run.as_ref().map(tasks).unwrap_or_default() {
            let units = self.units(&task);
            let elapsed = self.elapsed(&task);
            table.row(vec![task, state, units, elapsed]);
        }
        table
    }

    /// One line per task, and the run first, for a log.
    pub fn lines(&self) -> Vec<(String, String)> {
        let Some(run) = &self.run else {
            return Vec::new();
        };
        let mut lines = vec![(
            String::new(),
            format!("{}: {}", text(run, "id"), text(run, "state")),
        )];
        for (task, state) in tasks(run) {
            let units = self.units(&task);
            let parts: Vec<&str> = [task.as_str(), state.as_str(), units.as_str()]
                .into_iter()
                .filter(|p| !p.is_empty())
                .collect();
            lines.push((task.clone(), parts.join(" ")));
        }
        lines
    }

    /// The record of the run, once one was seen.
    pub fn run(&self) -> Option<&Json> {
        self.run.as_ref()
    }
}

fn text<'a>(value: &'a Json, key: &str) -> &'a str {
    value.get(key).and_then(Json::as_str).unwrap_or_default()
}

/// A table drawn again in place on a terminal, rich's `Live`.
struct Screen {
    lines: usize,
}

impl Screen {
    fn draw(&mut self, console: &Console, table: &Table) {
        let text = table.render(console);
        let mut out = std::io::stdout().lock();
        if self.lines > 0 {
            let _ = write!(out, "\x1b[{}A\r\x1b[J", self.lines);
        }
        let _ = out.write_all(text.as_bytes());
        let _ = out.flush();
        self.lines = text.matches('\n').count();
    }
}

/// Follow a run to its end, showing it; the summary of the run at the end, the
/// one of the record when the stream gave none.
///
/// # Errors
///
/// The service refuses or is not reached.
///
/// # Panics
///
/// The thread which draws the table panicked.
pub fn follow(
    client: &Client,
    run_id: &str,
    timeout: Option<f64>,
    as_json: bool,
    console: &Console,
) -> Result<Json, Error> {
    let view = Arc::new(Mutex::new(RunView::default()));
    if !as_json && console.styled {
        let screen = Arc::new(Mutex::new(Screen { lines: 0 }));
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        print!("\x1b[?25l");
        let ticker = {
            let (view, screen, done, console) = (
                Arc::clone(&view),
                Arc::clone(&screen),
                Arc::clone(&done),
                *console,
            );
            std::thread::spawn(move || {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    let table = view.lock().expect("the view").table();
                    screen.lock().expect("the screen").draw(&console, &table);
                    std::thread::sleep(Duration::from_millis(250));
                }
            })
        };
        let result = client.wait_live(
            run_id,
            &mut |live| view.lock().expect("the view").update(live),
            timeout,
        );
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = ticker.join();
        let table = view.lock().expect("the view").table();
        screen.lock().expect("the screen").draw(console, &table);
        print!("\x1b[?25h");
        let _ = std::io::stdout().flush();
        result?;
    } else {
        let mut printed: HashMap<String, String> = HashMap::new();
        let mut on_update = |live: &Live| {
            let mut view = view.lock().expect("the view");
            view.update(live);
            if as_json {
                return;
            }
            let mut out = std::io::stdout().lock();
            for (key, line) in view.lines() {
                if printed.get(&key) != Some(&line) {
                    let _ = out.write_all(console.text(&line).as_bytes());
                    printed.insert(key, line);
                }
            }
            let _ = out.flush();
        };
        client.wait_live(run_id, &mut on_update, timeout)?;
    }
    let run = view.lock().expect("the view").run().cloned();
    match run {
        Some(run) => Ok(summary_of(&run)),
        None => client.wait(run_id, Some(0.0)),
    }
}
