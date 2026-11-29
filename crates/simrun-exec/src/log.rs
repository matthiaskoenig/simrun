//! The log of the harness on its standard error, in the format of the python
//! harness: `<time> <LEVEL> <name>: <message>`.

use std::time::SystemTime;

/// Log a line at a level.
pub fn line(level: &str, message: &str) {
    let time = crate::clock::isoformat(SystemTime::now());
    eprintln!("{time} {level} simrun.harness: {message}");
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
