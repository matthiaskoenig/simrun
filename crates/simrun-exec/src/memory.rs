//! The memory and the CPU of a worker: the sampler of the anonymous memory
//! (of the cgroup or of the process tree), the kills of the out of memory
//! killer and the throttling of the cgroup from now on, as `simrun.worker`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use nix::sys::resource::{UsageWho, getrusage};

use crate::cgroup;
use crate::env::MemorySource;

/// The mount of procfs.
pub const PROC: &str = "/proc";

/// The anonymous memory of a process from its `status` (`RssAnon`, else
/// `VmRSS`), `None` for a process which is gone or has no memory.
fn status_bytes(path: &Path) -> Option<u64> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut fields = BTreeMap::new();
    for line in text.lines() {
        let (key, value) = line.split_once(':').unwrap_or((line, ""));
        if key == "RssAnon" || key == "VmRSS" {
            let kb: u64 = value.split_whitespace().next()?.parse().ok()?;
            fields.insert(key.to_owned(), kb * 1024);
        }
    }
    fields
        .get("RssAnon")
        .or_else(|| fields.get("VmRSS"))
        .copied()
}

/// The anonymous memory of a process and all of its descendants in bytes, an
/// upper bound (pages shared after a fork count once per process); `None`
/// when the process is gone.
pub fn process_tree_anon(pid: u32, proc: &Path) -> Option<u64> {
    let mut children: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    if let Ok(entries) = std::fs::read_dir(proc) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(child) = name.parse::<u32>() else {
                continue;
            };
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                continue; // ended meanwhile
            };
            // the command in parentheses may hold spaces and parentheses
            let Some((_, rest)) = stat.rsplit_once(')') else {
                continue;
            };
            if let Some(ppid) = rest.split_whitespace().nth(1).and_then(|p| p.parse().ok()) {
                children.entry(ppid).or_default().push(child);
            }
        }
    }
    let mut total: Option<u64> = None;
    let mut stack = vec![pid];
    while let Some(current) = stack.pop() {
        if let Some(value) = status_bytes(&proc.join(current.to_string()).join("status")) {
            total = Some(total.unwrap_or(0) + value);
        }
        if let Some(kids) = children.get(&current) {
            stack.extend(kids);
        }
    }
    total
}

/// The maximum of the anonymous memory of the worker over its samples.
#[derive(Debug)]
pub struct MemorySampler {
    source: MemorySource,
    cgroup: PathBuf,
    proc: PathBuf,
    peak: Mutex<Option<u64>>,
}

impl MemorySampler {
    /// A sampler without samples.
    pub fn new(source: MemorySource, cgroup: PathBuf) -> Self {
        Self {
            source,
            cgroup,
            proc: PathBuf::from(PROC),
            peak: Mutex::new(None),
        }
    }

    /// Read the anonymous memory and keep it when it is the largest.
    pub fn sample(&self) {
        let value = match self.source {
            MemorySource::Process => process_tree_anon(std::process::id(), &self.proc),
            MemorySource::Cgroup => cgroup::memory_anon(&self.cgroup),
        };
        if let Some(value) = value {
            let mut peak = self
                .peak
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if peak.is_none_or(|p| value > p) {
                *peak = Some(value);
            }
        }
    }

    /// The largest sample in bytes, `None` before one was taken.
    pub fn peak(&self) -> Option<u64> {
        *self
            .peak
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The kills of the out of memory killer in the cgroup from now on; none
/// without a cgroup of its own (`process`).
#[derive(Debug)]
pub struct OomKills {
    cgroup: Option<PathBuf>,
    start: Option<i64>,
}

impl OomKills {
    /// Read the counter now.
    pub fn new(source: MemorySource, cgroup: PathBuf) -> Self {
        match source {
            MemorySource::Cgroup => Self {
                start: cgroup::memory_oom_kills(&cgroup),
                cgroup: Some(cgroup),
            },
            MemorySource::Process => Self {
                cgroup: None,
                start: None,
            },
        }
    }

    /// The kills since, 0 without the counter.
    pub fn since(&self) -> i64 {
        let Some(root) = &self.cgroup else { return 0 };
        cgroup::memory_oom_kills(root).map_or(0, |now| now - self.start.unwrap_or(0))
    }
}

/// The seconds the cgroup waited for its CPU quota from now on; none without
/// a cgroup of its own (`process`).
#[derive(Debug)]
pub struct Throttled {
    cgroup: PathBuf,
    start: Option<f64>,
}

impl Throttled {
    /// Read `cpu.stat` now.
    pub fn new(source: MemorySource, cgroup: PathBuf) -> Self {
        let start = match source {
            MemorySource::Cgroup => cgroup::cpu_throttled_seconds(&cgroup),
            MemorySource::Process => None,
        };
        Self { cgroup, start }
    }

    /// The seconds since, `None` without the counter.
    pub fn since(&self) -> Option<f64> {
        let start = self.start?;
        cgroup::cpu_throttled_seconds(&self.cgroup).map(|now| now - start)
    }
}

/// The user and system seconds of this process (all of its threads) and of
/// its children which ended.
pub fn cpu_seconds() -> f64 {
    let seconds = |who| {
        getrusage(who).map_or(0.0, |u| {
            let user = u.user_time();
            let system = u.system_time();
            user.tv_sec() as f64
                + user.tv_usec() as f64 / 1e6
                + system.tv_sec() as f64
                + system.tv_usec() as f64 / 1e6
        })
    };
    seconds(UsageWho::RUSAGE_SELF) + seconds(UsageWho::RUSAGE_CHILDREN)
}

/// The CPU seconds of the calling thread.
pub fn thread_cpu_seconds() -> f64 {
    nix::time::clock_gettime(nix::time::ClockId::CLOCK_THREAD_CPUTIME_ID)
        .map_or(0.0, |t| t.tv_sec() as f64 + t.tv_nsec() as f64 / 1e9)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_memory_of_this_process_tree() {
        let value = process_tree_anon(std::process::id(), Path::new(PROC)).unwrap();
        assert!(value > 0);
        assert_eq!(process_tree_anon(u32::MAX, Path::new(PROC)), None);
    }

    #[test]
    fn the_sampler_keeps_the_maximum() {
        let dir = tempfile::tempdir().unwrap();
        let sampler = MemorySampler::new(MemorySource::Cgroup, dir.path().to_owned());
        sampler.sample();
        assert_eq!(sampler.peak(), None);
        for anon in [100, 300, 200] {
            std::fs::write(dir.path().join("memory.stat"), format!("anon {anon}\n")).unwrap();
            sampler.sample();
        }
        assert_eq!(sampler.peak(), Some(300));
    }

    #[test]
    fn kills_and_throttling_from_now_on() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("memory.events"), "oom_kill 2\n").unwrap();
        std::fs::write(dir.path().join("cpu.stat"), "throttled_usec 1000000\n").unwrap();
        let kills = OomKills::new(MemorySource::Cgroup, dir.path().to_owned());
        let throttled = Throttled::new(MemorySource::Cgroup, dir.path().to_owned());
        std::fs::write(dir.path().join("memory.events"), "oom_kill 3\n").unwrap();
        std::fs::write(dir.path().join("cpu.stat"), "throttled_usec 3500000\n").unwrap();
        assert_eq!(kills.since(), 1);
        assert_eq!(throttled.since(), Some(2.5));
        let none = OomKills::new(MemorySource::Process, dir.path().to_owned());
        assert_eq!(none.since(), 0);
        assert_eq!(
            Throttled::new(MemorySource::Process, dir.path().to_owned()).since(),
            None
        );
    }
}
