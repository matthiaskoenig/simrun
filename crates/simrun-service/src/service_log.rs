//! The log of the service on its standard error, as the python service logs:
//! `<time> <LEVEL> <name>: <message>`; the local service in the background
//! writes it to `.simrun/service.log`.

use std::time::SystemTime;

/// Log a line at a level.
pub fn line(level: &str, message: &str) {
    let time = simrun_exec::clock::isoformat(SystemTime::now());
    eprintln!("{time} {level} simrun.service: {message}");
}

/// Log information.
pub fn info(message: &str) {
    line("INFO", message);
}

/// Log a warning.
pub fn warning(message: &str) {
    line("WARNING", message);
}

/// Log an error.
pub fn error(message: &str) {
    line("ERROR", message);
}
