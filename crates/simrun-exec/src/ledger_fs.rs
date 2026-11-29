//! The ledger on a filesystem, `simrun.ledger.Ledger`: the directories
//! `pending/<i>`, `claimed/<i>@<worker>` and `done/<i>`, the size file and
//! `heartbeats/<worker>`; every transition is one `rename`, atomic on a local
//! filesystem and on NFS v4 (the mount must be NFS >= 4.1, whose sessions give
//! renames exactly-once semantics; a claim also tolerates a resent rename which
//! answers ENOENT although it happened).

use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use nix::sys::stat::futimens;
use nix::sys::time::TimeSpec;
use simrun_core::ledger::{Ledger, LedgerStore, State};

/// The file of the number of units.
pub const SIZE_FILE: &str = "size";
/// The directory of the heartbeats.
pub const HEARTBEATS_DIR: &str = "heartbeats";
/// Reads of the size file while a cached negative lookup (NFS) expires.
pub const SIZE_RETRIES: u32 = 20;
/// Seconds between two reads of the size file.
pub const SIZE_RETRY_SECONDS: f64 = 0.25;

/// The store of a ledger directory.
#[derive(Debug, Clone)]
pub struct FsStore {
    root: PathBuf,
}

/// The ledger of a directory.
pub type FsLedger = Ledger<FsStore>;

impl FsStore {
    /// The store of a ledger directory.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn path(&self, state: State, name: &str) -> PathBuf {
        self.root.join(state.dir()).join(name)
    }
}

impl LedgerStore for FsStore {
    type Error = io::Error;

    fn names(&self, state: State) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(self.root.join(state.dir()))? {
            names.push(entry?.file_name().to_string_lossy().into_owned());
        }
        Ok(names)
    }

    fn rename(&self, from: (State, &str), to: (State, &str)) -> io::Result<bool> {
        match fs::rename(self.path(from.0, from.1), self.path(to.0, to.1)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn exists(&self, state: State, name: &str) -> io::Result<bool> {
        self.path(state, name).try_exists()
    }

    /// Set the time of the heartbeat file to now, created with its directory
    /// lazily. The time is set by the file server (`UTIME_NOW`), so the
    /// heartbeats of workers on different servers compare without their
    /// clocks; a time which is not set is an error.
    fn heartbeat(&self, worker: &str) -> io::Result<()> {
        let path = self.root.join(HEARTBEATS_DIR).join(worker);
        let file = match OpenOptions::new().append(true).open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                fs::create_dir_all(self.root.join(HEARTBEATS_DIR))?;
                OpenOptions::new().append(true).create(true).open(&path)?
            }
            Err(e) => return Err(e),
        };
        futimens(&file, &TimeSpec::UTIME_NOW, &TimeSpec::UTIME_NOW).map_err(io::Error::from)
    }

    /// The time of the heartbeat, of an opened file, which revalidates its
    /// attributes on NFS (close-to-open).
    fn beat(&self, worker: &str) -> io::Result<Option<f64>> {
        let path = self.root.join(HEARTBEATS_DIR).join(worker);
        let file = match fs::File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let modified = file.metadata()?.modified()?;
        Ok(Some(
            modified
                .duration_since(UNIX_EPOCH)
                .map_or(0.0, |d| d.as_secs_f64()),
        ))
    }
}

/// An error of the creation of a ledger.
#[derive(Debug, thiserror::Error)]
pub enum CreateError {
    /// An existing ledger has another size.
    #[error("ledger {root} has {size} units, not {n_units}")]
    OtherSize {
        /// The ledger.
        root: String,
        /// Its size.
        size: u64,
        /// The size asked for.
        n_units: u64,
    },
    /// The filesystem failed.
    #[error(transparent)]
    Io(#[from] io::Error),
}

fn unique() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{nanos:x}")
}

/// Create the ledger, or open an existing one of the same size.
///
/// The ledger is built in a temporary directory and renamed, so it appears
/// complete or not at all, also when several processes create it at once or
/// one of them crashes.
pub fn create(root: &Path, n_units: u64) -> Result<FsLedger, CreateError> {
    if !root.exists() {
        let parent = root.parent().unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        let name = root
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let tmp = parent.join(format!(".{name}.tmp.{}.{}", std::process::id(), unique()));
        let result = (|| -> io::Result<()> {
            fs::create_dir_all(tmp.join("pending"))?;
            fs::create_dir(tmp.join("claimed"))?;
            fs::create_dir(tmp.join("done"))?;
            for i in 0..n_units {
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(tmp.join("pending").join(i.to_string()))?;
            }
            fs::write(tmp.join(SIZE_FILE), n_units.to_string())?;
            match fs::rename(&tmp, root) {
                Ok(()) => Ok(()),
                // Another process published the ledger first. A cached lookup
                // on NFS may still deny that root exists, so decide by errno.
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(code) if code == nix::libc::EEXIST || code == nix::libc::ENOTEMPTY
                    ) =>
                {
                    Ok(())
                }
                Err(e) => Err(e),
            }
        })();
        let _ = fs::remove_dir_all(&tmp);
        result?;
    }
    let size = read_size(root)?;
    if size != n_units {
        return Err(CreateError::OtherSize {
            root: root.display().to_string(),
            size,
            n_units,
        });
    }
    Ok(Ledger::new(FsStore::new(root), size))
}

/// Read the size file, retrying while a cached negative lookup expires.
pub fn read_size(root: &Path) -> io::Result<u64> {
    let mut attempt = 0;
    loop {
        match fs::read_to_string(root.join(SIZE_FILE)) {
            Ok(text) => {
                return text
                    .trim()
                    .parse()
                    .map_err(|e| io::Error::new(ErrorKind::InvalidData, format!("{e}")));
            }
            Err(e) if e.kind() == ErrorKind::NotFound && attempt + 1 < SIZE_RETRIES => {
                attempt += 1;
                std::thread::sleep(Duration::from_secs_f64(SIZE_RETRY_SECONDS));
            }
            Err(e) => return Err(e),
        }
    }
}

/// The ledger of an existing directory of `n_units` units.
pub fn open(root: &Path, n_units: u64) -> FsLedger {
    Ledger::new(FsStore::new(root), n_units)
}
