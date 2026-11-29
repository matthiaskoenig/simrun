//! The files of a task as an implementation sees them: [`TaskFs`] by the paths
//! of [`crate::Paths::guest`], over the directories of a host ([`DirFs`]), in
//! memory ([`MemoryFs`], the tests and a browser) or as they are ([`StdFs`],
//! the preopens of a WebAssembly module).

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// The files of a task, by the paths `/out/...`, `/inputs/<port>/...`,
/// `/scratch/...` and `/task/...`.
pub trait TaskFs: Send + Sync {
    /// The content of a file.
    fn read(&self, path: &str) -> io::Result<Vec<u8>>;

    /// Write a file atomically: a temporary file in the same directory, then
    /// renamed, so a reader never sees a part of it. The directory exists.
    fn write(&self, path: &str, data: &[u8]) -> io::Result<()>;

    /// Create a directory and its parents.
    fn create_dir_all(&self, path: &str) -> io::Result<()>;

    /// The names in a directory, sorted.
    fn list(&self, path: &str) -> io::Result<Vec<String>>;

    /// Whether a file or a directory exists.
    fn exists(&self, path: &str) -> bool;
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A name for a temporary file of `name`, distinct per instance and call:
/// `.<name>.<random>.tmp`, hidden, so a reader of outputs skips it. The
/// random part comes from the random keys of the standard library (WASI
/// `random_get` in a module), so two instances of a module, which have no
/// process id, write distinct files.
pub fn temporary_name(name: &str) -> String {
    use std::hash::{BuildHasher, Hasher};
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u64(n);
    format!(".{name}.{:016x}.tmp", hasher.finish())
}

fn write_atomic(target: &Path, data: &[u8]) -> io::Result<()> {
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
    let tmp = target.with_file_name(temporary_name(name));
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, target).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

fn list_dir(dir: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        names.push(entry?.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    Ok(names)
}

/// The paths as they are, the preopens of a module (`wasm32-wasip1`), or a
/// process whose paths are the real directories.
#[derive(Debug, Default, Clone, Copy)]
pub struct StdFs;

impl TaskFs for StdFs {
    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        std::fs::read(path)
    }

    fn write(&self, path: &str, data: &[u8]) -> io::Result<()> {
        write_atomic(Path::new(path), data)
    }

    fn create_dir_all(&self, path: &str) -> io::Result<()> {
        std::fs::create_dir_all(path)
    }

    fn list(&self, path: &str) -> io::Result<Vec<String>> {
        list_dir(Path::new(path))
    }

    fn exists(&self, path: &str) -> bool {
        Path::new(path).exists()
    }
}

/// The paths of [`crate::Paths::guest`] over directories of the host, as a
/// host preopens them for a module; the inputs are read only.
#[derive(Debug, Clone)]
pub struct DirFs {
    out: PathBuf,
    inputs: BTreeMap<String, PathBuf>,
    scratch: PathBuf,
    task: PathBuf,
}

impl DirFs {
    /// The files of a task in these directories.
    pub fn new(
        out: PathBuf,
        inputs: BTreeMap<String, PathBuf>,
        scratch: PathBuf,
        task: PathBuf,
    ) -> Self {
        Self {
            out,
            inputs,
            scratch,
            task,
        }
    }

    /// The directory of the host of a path and whether it may be written.
    fn resolve(&self, path: &str) -> io::Result<(PathBuf, bool)> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("{path} is no path of a task"),
            )
        };
        let rest = path.strip_prefix('/').ok_or_else(invalid)?;
        let mut parts = rest.split('/');
        let first = parts.next().ok_or_else(invalid)?;
        let (base, writable) = match first {
            "out" => (self.out.clone(), true),
            "scratch" => (self.scratch.clone(), true),
            "task" => (self.task.clone(), true),
            "inputs" => {
                let port = parts.next().ok_or_else(invalid)?;
                (self.inputs.get(port).ok_or_else(invalid)?.clone(), false)
            }
            _ => return Err(invalid()),
        };
        let mut target = base;
        for part in parts {
            if part.is_empty() || part == "." {
                continue;
            }
            if part == ".." {
                return Err(invalid());
            }
            target.push(part);
        }
        Ok((target, writable))
    }

    fn writable(&self, path: &str) -> io::Result<PathBuf> {
        let (target, writable) = self.resolve(path)?;
        if !writable {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{path} is read only"),
            ));
        }
        Ok(target)
    }
}

impl TaskFs for DirFs {
    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        std::fs::read(self.resolve(path)?.0)
    }

    fn write(&self, path: &str, data: &[u8]) -> io::Result<()> {
        write_atomic(&self.writable(path)?, data)
    }

    fn create_dir_all(&self, path: &str) -> io::Result<()> {
        std::fs::create_dir_all(self.writable(path)?)
    }

    fn list(&self, path: &str) -> io::Result<Vec<String>> {
        list_dir(&self.resolve(path)?.0)
    }

    fn exists(&self, path: &str) -> bool {
        self.resolve(path).is_ok_and(|(p, _)| p.exists())
    }
}

/// The files of a task in memory: the tests, and the store of a browser.
#[derive(Debug, Default)]
pub struct MemoryFs {
    files: Mutex<BTreeMap<String, Vec<u8>>>,
    dirs: Mutex<std::collections::BTreeSet<String>>,
}

impl MemoryFs {
    /// The files, by path.
    pub fn files(&self) -> BTreeMap<String, Vec<u8>> {
        self.files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(p, _)| p)
}

impl TaskFs for MemoryFs {
    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        self.files
            .lock()
            .expect("not poisoned")
            .get(path)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, path.to_owned()))
    }

    fn write(&self, path: &str, data: &[u8]) -> io::Result<()> {
        let dir = parent(path);
        let root = matches!(dir, "/out" | "/scratch" | "/task")
            || (dir.starts_with("/inputs/") && dir.matches('/').count() == 2);
        if !root && !self.exists(dir) {
            return Err(io::Error::new(io::ErrorKind::NotFound, dir.to_owned()));
        }
        self.files
            .lock()
            .expect("not poisoned")
            .insert(path.to_owned(), data.to_vec());
        Ok(())
    }

    fn create_dir_all(&self, path: &str) -> io::Result<()> {
        let mut dirs = self
            .dirs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut current = String::new();
        for part in path.split('/').filter(|p| !p.is_empty()) {
            current.push('/');
            current.push_str(part);
            dirs.insert(current.clone());
        }
        Ok(())
    }

    fn list(&self, path: &str) -> io::Result<Vec<String>> {
        let prefix = format!("{}/", path.trim_end_matches('/'));
        let mut names: Vec<String> = self
            .files
            .lock()
            .expect("not poisoned")
            .keys()
            .chain(
                self.dirs
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .iter(),
            )
            .filter_map(|p| p.strip_prefix(&prefix))
            .filter_map(|rest| rest.split('/').next())
            .map(str::to_owned)
            .collect();
        names.sort();
        names.dedup();
        Ok(names)
    }

    fn exists(&self, path: &str) -> bool {
        self.files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(path)
            || self
                .dirs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dir_fs_maps_the_paths_of_a_task() {
        let root = std::env::temp_dir().join(format!("simrun-unit-dirfs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["out", "in", "scratch", "task"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("in/a.txt"), "a").unwrap();
        let fs = DirFs::new(
            root.join("out"),
            BTreeMap::from([("fit".to_owned(), root.join("in"))]),
            root.join("scratch"),
            root.join("task"),
        );
        fs.create_dir_all("/out/squares").unwrap();
        fs.write("/out/squares/1.json", b"{}").unwrap();
        assert_eq!(
            std::fs::read(root.join("out/squares/1.json")).unwrap(),
            b"{}"
        );
        assert_eq!(fs.list("/out/squares").unwrap(), ["1.json"]);
        assert_eq!(fs.read("/inputs/fit/a.txt").unwrap(), b"a");
        assert!(fs.write("/inputs/fit/b.txt", b"b").is_err());
        assert!(fs.read("/inputs/other/a.txt").is_err());
        assert!(fs.read("/out/../in/a.txt").is_err());
        assert!(fs.read("/etc/passwd").is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn memory_fs() {
        let fs = MemoryFs::default();
        fs.create_dir_all("/out/squares").unwrap();
        fs.write("/out/squares/1.json", b"1").unwrap();
        fs.write("/out/summary.json", b"s").unwrap();
        assert_eq!(fs.list("/out").unwrap(), ["squares", "summary.json"]);
        assert_eq!(fs.read("/out/squares/1.json").unwrap(), b"1");
        assert!(fs.exists("/out/squares"));
        assert!(!fs.exists("/out/x"));
    }
}
