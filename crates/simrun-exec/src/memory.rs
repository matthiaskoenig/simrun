//! The memory and the CPU of a worker: the sampler of the anonymous memory
//! (of the cgroup or of the process tree), the kills of the out of memory
//! killer and the throttling of the cgroup from now on, as `simrun.worker`.
//! The process tree is the one of `/proc` on Linux and the one of libproc on
//! macOS (`crate::darwin`), which has no cgroup: its memory is the physical
//! footprint of the processes there.

use std::collections::BTreeMap;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;

use nix::sys::resource::{UsageWho, getrusage};

use crate::cgroup;
use crate::env::MemorySource;

#[cfg(target_os = "linux")]
/// The mount of procfs.
pub const PROC: &str = "/proc";

#[cfg(target_os = "linux")]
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

/// A process of a tree as `/proc/<pid>/stat` names it.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy)]
struct Stat {
    ppid: u32,
    /// Its own user and system time in clock ticks, without its children.
    ticks: u64,
    /// When it started in clock ticks since the boot, which tells a reused pid.
    start: u64,
}

/// A process of a tree as libproc sees it.
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy)]
struct Stat {
    /// Its own user and system time in nanoseconds, without its children.
    ticks: u64,
    /// When it started in microseconds since the epoch, which tells a reused pid.
    start: u64,
    /// Its physical footprint in bytes.
    footprint: u64,
}

/// The descendants of a process (and it) with their stats, `None` when it is
/// gone; without the ones whose usage cannot be read (a zombie).
#[cfg(target_os = "macos")]
fn process_tree(pid: u32) -> Option<Vec<(u32, Stat)>> {
    let stat = |pid| {
        let process = crate::darwin::process(pid)?;
        Some(Stat {
            ticks: process.cpu_ns?,
            start: process.start,
            footprint: process.footprint?,
        })
    };
    let mut tree = vec![(pid, stat(pid)?)];
    let mut stack = crate::darwin::children(pid);
    while let Some(current) = stack.pop() {
        if let Some(found) = stat(current) {
            tree.push((current, found));
        }
        stack.extend(crate::darwin::children(current));
    }
    Some(tree)
}

/// The physical footprint of a process and all of its descendants in bytes,
/// an upper bound (pages shared after a fork count once per process); `None`
/// when the process is gone.
#[cfg(target_os = "macos")]
pub fn process_tree_anon(pid: u32) -> Option<u64> {
    Some(tree_anon(&process_tree(pid)?))
}

#[cfg(target_os = "macos")]
fn tree_anon(tree: &[(u32, Stat)]) -> u64 {
    tree.iter().map(|(_, stat)| stat.footprint).sum()
}

#[cfg(target_os = "linux")]
fn stat_of(text: &str) -> Option<Stat> {
    // the command in parentheses may hold spaces and parentheses; the fields
    // after it start with the state (field 3)
    let (_, rest) = text.rsplit_once(')')?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let number = |field: usize| fields.get(field - 3)?.parse::<u64>().ok();
    Some(Stat {
        ppid: u32::try_from(number(4)?).ok()?,
        ticks: number(14)? + number(15)?,
        start: number(22)?,
    })
}

#[cfg(target_os = "linux")]
/// The descendants of a process (and it) with their stats, `None` when it is
/// gone.
fn process_tree(pid: u32, proc: &Path) -> Option<Vec<(u32, Stat)>> {
    let mut stats: BTreeMap<u32, Stat> = BTreeMap::new();
    let mut children: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    if let Ok(entries) = std::fs::read_dir(proc) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(child) = name.parse::<u32>() else {
                continue;
            };
            let Ok(text) = std::fs::read_to_string(entry.path().join("stat")) else {
                continue; // ended meanwhile
            };
            if let Some(stat) = stat_of(&text) {
                children.entry(stat.ppid).or_default().push(child);
                stats.insert(child, stat);
            }
        }
    }
    let root = *stats.get(&pid)?;
    let mut tree = vec![(pid, root)];
    let mut stack = children.get(&pid).cloned().unwrap_or_default();
    while let Some(current) = stack.pop() {
        if let Some(stat) = stats.get(&current) {
            tree.push((current, *stat));
        }
        if let Some(kids) = children.get(&current) {
            stack.extend(kids);
        }
    }
    Some(tree)
}

#[cfg(target_os = "linux")]
/// The anonymous memory of a process and all of its descendants in bytes, an
/// upper bound (pages shared after a fork count once per process); `None`
/// when the process is gone.
pub fn process_tree_anon(pid: u32, proc: &Path) -> Option<u64> {
    tree_anon(&process_tree(pid, proc)?, proc)
}

#[cfg(target_os = "linux")]
fn tree_anon(tree: &[(u32, Stat)], proc: &Path) -> Option<u64> {
    let mut total: Option<u64> = None;
    for (pid, _) in tree {
        if let Some(value) = status_bytes(&proc.join(pid.to_string()).join("status")) {
            total = Some(total.unwrap_or(0) + value);
        }
    }
    total
}

/// The maximum of the anonymous memory of the worker over its samples, and the
/// CPU of the processes it started.
///
/// With the memory of the process tree, a sample also keeps the CPU time of
/// every descendant it sees, so the CPU of the processes which their parents
/// do not wait for (the pool of a forkserver) is counted, which `getrusage`
/// misses; with a cgroup the CPU is the usage of the cgroup since the sampler
/// was made.
#[derive(Debug)]
pub struct MemorySampler {
    source: MemorySource,
    cgroup: PathBuf,
    #[cfg(target_os = "linux")]
    proc: PathBuf,
    peak: Mutex<Option<u64>>,
    /// The last CPU ticks of every descendant seen, by pid and start.
    ticks: Mutex<BTreeMap<(u32, u64), u64>>,
    /// The usage of the cgroup in microseconds when the sampler was made.
    usage_start: Option<u64>,
}

impl MemorySampler {
    /// A sampler without samples.
    pub fn new(source: MemorySource, cgroup: PathBuf) -> Self {
        let usage_start = match source {
            MemorySource::Cgroup => cgroup::cpu_usage_usec(&cgroup),
            MemorySource::Process => None,
        };
        Self {
            source,
            cgroup,
            #[cfg(target_os = "linux")]
            proc: PathBuf::from(PROC),
            peak: Mutex::new(None),
            ticks: Mutex::new(BTreeMap::new()),
            usage_start,
        }
    }

    /// Read the anonymous memory and keep it when it is the largest.
    pub fn sample(&self) {
        let value = match self.source {
            MemorySource::Process => {
                let me = std::process::id();
                self.tree(me).and_then(|tree| {
                    let mut ticks = self
                        .ticks
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    for (pid, stat) in tree.iter().filter(|(pid, _)| *pid != me) {
                        ticks.insert((*pid, stat.start), stat.ticks);
                    }
                    self.anon(&tree)
                })
            }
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

    #[cfg(target_os = "linux")]
    fn tree(&self, pid: u32) -> Option<Vec<(u32, Stat)>> {
        process_tree(pid, &self.proc)
    }

    #[cfg(target_os = "linux")]
    fn anon(&self, tree: &[(u32, Stat)]) -> Option<u64> {
        tree_anon(tree, &self.proc)
    }

    #[cfg(target_os = "macos")]
    #[allow(clippy::unused_self)]
    fn tree(&self, pid: u32) -> Option<Vec<(u32, Stat)>> {
        process_tree(pid)
    }

    #[cfg(target_os = "macos")]
    #[allow(clippy::unused_self, clippy::unnecessary_wraps)]
    fn anon(&self, tree: &[(u32, Stat)]) -> Option<u64> {
        Some(tree_anon(tree))
    }

    /// The largest sample in bytes, `None` before one was taken.
    pub fn peak(&self) -> Option<u64> {
        *self
            .peak
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The user and system seconds of the descendants the samples saw, until
    /// their last sample.
    fn seen_seconds(&self) -> f64 {
        #[cfg(target_os = "linux")]
        let tick = nix::unistd::sysconf(nix::unistd::SysconfVar::CLK_TCK)
            .ok()
            .flatten()
            .filter(|t| *t > 0)
            .unwrap_or(100) as f64;
        // the CPU times of libproc are in nanoseconds
        #[cfg(target_os = "macos")]
        let tick = 1e9;
        let seen: u64 = self
            .ticks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .sum();
        seen as f64 / tick
    }

    /// The user and system seconds of the worker: of this process, of the
    /// children it reaped and of the processes the samples saw (the larger
    /// of the two), or of the cgroup since the sampler was made.
    pub fn cpu_seconds(&self) -> f64 {
        let own = cpu_seconds();
        match self.source {
            MemorySource::Process => {
                let reaped = rusage_seconds(UsageWho::RUSAGE_CHILDREN);
                own - reaped + reaped.max(self.seen_seconds())
            }
            MemorySource::Cgroup => {
                let used = self.usage_start.and_then(|start| {
                    cgroup::cpu_usage_usec(&self.cgroup)
                        .map(|now| now.saturating_sub(start) as f64 / 1e6)
                });
                used.map_or(own, |used| own.max(used))
            }
        }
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
/// the children it reaped.
pub fn cpu_seconds() -> f64 {
    rusage_seconds(UsageWho::RUSAGE_SELF) + rusage_seconds(UsageWho::RUSAGE_CHILDREN)
}

// the microseconds are an i32 on macOS
#[cfg_attr(target_os = "macos", allow(clippy::cast_lossless))]
fn rusage_seconds(who: UsageWho) -> f64 {
    getrusage(who).map_or(0.0, |u| {
        let user = u.user_time();
        let system = u.system_time();
        user.tv_sec() as f64
            + user.tv_usec() as f64 / 1e6
            + system.tv_sec() as f64
            + system.tv_usec() as f64 / 1e6
    })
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
    #[cfg(target_os = "linux")]
    fn the_memory_of_this_process_tree() {
        let value = process_tree_anon(std::process::id(), Path::new(PROC)).unwrap();
        assert!(value > 0);
        assert_eq!(process_tree_anon(u32::MAX, Path::new(PROC)), None);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn the_memory_of_this_process_tree() {
        let value = process_tree_anon(std::process::id()).unwrap();
        assert!(value > 0);
        assert_eq!(process_tree_anon(u32::MAX), None);
    }

    #[test]
    fn the_cpu_of_the_processes_a_sample_saw() {
        let sampler = MemorySampler::new(MemorySource::Process, PathBuf::from("/nonexistent"));
        let mut busy = std::process::Command::new("sh")
            .args([
                "-c",
                "i=0; while [ $i -lt 400000 ]; do i=$((i+1)); done; sleep 5",
            ])
            .spawn()
            .unwrap();
        // the child is never reaped while sampled: only the samples see its CPU
        let started = std::time::Instant::now();
        let mut seen = 0.0;
        while started.elapsed() < std::time::Duration::from_secs(4) && seen < 0.05 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            sampler.sample();
            seen = sampler.seen_seconds();
        }
        busy.kill().unwrap();
        busy.wait().unwrap();
        assert!(seen >= 0.05, "the samples saw {seen} s of the child");
    }

    #[test]
    fn the_cpu_of_a_cgroup_since_the_sampler_was_made() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("cpu.stat"), "usage_usec 1000000\n").unwrap();
        let sampler = MemorySampler::new(MemorySource::Cgroup, dir.path().to_owned());
        std::fs::write(dir.path().join("cpu.stat"), "usage_usec 901000000\n").unwrap();
        assert!((sampler.cpu_seconds() - 900.0).abs() < 1e-9);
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
