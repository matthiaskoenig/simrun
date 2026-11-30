//! The command line of simrun in Rust: submit, follow and compare runs, the
//! local service of a project, the Editor of a workflow file.
//!
//! Every command prints the detail of a refusal of the service to stderr and
//! exits 1; `--json` prints the JSON the service answers, indented as
//! `json.dumps(..., indent=2)` writes it, and the tables and lines are rich's
//! (`rich`); `wait` exits 2 on its timeout. The commands go through
//! `simrun_client::Client`.

pub mod edit;
pub mod live;
pub mod render;
pub mod rich;

mod commands;

pub use commands::main;

use std::path::{Path, PathBuf};

/// `Path.expanduser()`: a leading `~` is the home directory.
pub fn expand_user(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if (text == "~" || text.starts_with("~/"))
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(text.trim_start_matches('~').trim_start_matches('/'));
    }
    path.to_path_buf()
}

/// The logger of a command, as python's last resort handler writes a record: the
/// message of a warning or an error on stderr.
pub fn init_logging() {
    struct Stderr;
    impl log::Log for Stderr {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
            metadata.level() <= log::Level::Warn
        }
        fn log(&self, record: &log::Record<'_>) {
            if self.enabled(record.metadata()) {
                eprintln!("{}", record.args());
            }
        }
        fn flush(&self) {}
    }
    static LOGGER: Stderr = Stderr;
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(log::LevelFilter::Warn);
    }
}
