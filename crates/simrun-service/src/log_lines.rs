//! The logger of the `log` facade (the local backend logs through it), writing
//! the lines of the service on standard error: `<time> <LEVEL> <target>:
//! <message>`, the levels as python's `logging` names them.

use std::time::SystemTime;

struct Lines;

impl log::Log for Lines {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Warn
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let level = match record.level() {
            log::Level::Error => "ERROR",
            log::Level::Warn => "WARNING",
            log::Level::Info => "INFO",
            log::Level::Debug | log::Level::Trace => "DEBUG",
        };
        let time = simrun_exec::clock::isoformat(SystemTime::now());
        let target = record.target().replace("::", ".").replace('_', "-");
        eprintln!("{time} {level} {target}: {}", record.args());
    }

    fn flush(&self) {}
}

static LINES: Lines = Lines;

/// Install the logger at the level WARNING, the level of the service; a second call keeps the first logger.
pub fn install() {
    if log::set_logger(&LINES).is_ok() {
        log::set_max_level(log::LevelFilter::Warn);
    }
}
