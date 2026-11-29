//! The processes of the machine: their start and command line in `/proc` (in
//! libproc on macOS), the signals to their groups, `docker kill`, the search of
//! `PATH` and the texts of the logs.

use std::ffi::OsStr;
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, killpg};
use nix::unistd::{AccessFlags, Pid, access};

/// The CPUs in sysfs.
pub const SYS_CPU: &str = "/sys/devices/system/cpu";

/// Seconds a `docker kill` may take.
pub const DOCKER_KILL_S: f64 = 60.0;
const DOCKER_POLL: Duration = Duration::from_millis(20);

/// The start of a process in clock ticks since the boot, None when it is gone.
#[cfg(target_os = "linux")]
pub fn start_time(pid: u32) -> Option<u64> {
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    // the fields after the command, which may hold spaces and parentheses, from
    // the state on; the start time is the 22nd field
    let close = stat.iter().rposition(|b| *b == b')')?;
    let rest = std::str::from_utf8(&stat[close + 1..]).ok()?;
    rest.split_whitespace().nth(19)?.parse().ok()
}

/// The start of a process in microseconds since the epoch, None when it is gone.
#[cfg(target_os = "macos")]
pub fn start_time(pid: u32) -> Option<u64> {
    simrun_exec::darwin::start_time(pid)
}

/// The command line of a process, None when it is gone.
#[cfg(target_os = "macos")]
pub fn cmdline(pid: u32) -> Option<Vec<String>> {
    simrun_exec::darwin::cmdline(pid)
}

/// The command line of a process, None when it is gone.
#[cfg(target_os = "linux")]
pub fn cmdline(pid: u32) -> Option<Vec<String>> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let mut parts: Vec<&[u8]> = raw.split(|b| *b == 0).collect();
    // the line ends with a NUL, which python drops with `[:-1]`
    parts.pop();
    Some(
        parts
            .into_iter()
            .map(|p| OsStr::from_bytes(p).to_string_lossy().into_owned())
            .collect(),
    )
}

/// Send a signal to the process group of `pid`, which may be gone.
pub fn signal_group(pid: u32, signal: Signal) {
    if let Ok(pid) = i32::try_from(pid) {
        let _ = killpg(Pid::from_raw(pid), signal);
    }
}

/// Send a signal (SIGKILL by default) to a container, which may be gone;
/// `docker` is searched on `path`.
pub fn docker_kill(container: &str, signal: Option<&str>, path: Option<&OsStr>) {
    let docker = which("docker", path).unwrap_or_else(|| PathBuf::from("docker"));
    let mut command = Command::new(docker);
    command.arg("kill");
    if let Some(signal) = signal {
        command.args(["--signal", signal]);
    }
    if let Some(path) = path {
        command.env("PATH", path);
    }
    let child = command
        .arg(container)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(error) => {
            log::error!("docker kill {container} failed: {error}");
            return;
        }
    };
    let deadline = Instant::now() + Duration::from_secs_f64(DOCKER_KILL_S);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(DOCKER_POLL),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                log::error!("docker kill {container} failed: no end within {DOCKER_KILL_S} s");
                return;
            }
            Err(error) => {
                log::error!("docker kill {container} failed: {error}");
                return;
            }
        }
    }
}

/// The executable `name` on `path` (the list of `PATH`), `shutil.which`.
pub fn which(name: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    std::env::split_paths(path?)
        .map(|dir| dir.join(name))
        .find(|candidate| executable(candidate))
}

fn executable(path: &Path) -> bool {
    path.is_file() && access(path, AccessFlags::X_OK).is_ok()
}

/// The name of the container of an attempt, valid for docker: every character
/// but `[a-zA-Z0-9_.-]` replaced by `-`.
pub fn container(run_id: &str, node: &str, attempt: i64) -> String {
    format!("simrun-{run_id}-{node}-{attempt}")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// The last `lines` lines of a text as python's `splitlines(True)` splits it,
/// the whole text without a limit.
pub fn tail(text: &str, lines: Option<usize>) -> String {
    let Some(lines) = lines else {
        return text.to_owned();
    };
    let parts = split_lines(text);
    parts[parts.len().saturating_sub(lines)..].concat()
}

/// The lines of a text with their ends, `str.splitlines(keepends=True)`.
fn split_lines(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let end = match c {
            '\r' => match chars.peek() {
                Some((_, '\n')) => {
                    chars.next();
                    i + 2
                }
                _ => i + 1,
            },
            '\n' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}'
            | '\u{2029}' => i + c.len_utf8(),
            _ => continue,
        };
        parts.push(&text[start..end]);
        start = end;
    }
    if start < text.len() {
        parts.push(&text[start..]);
    }
    parts
}

/// The bytes of a GiB.
pub const GIB: f64 = 1_073_741_824.0;

/// The physical memory of this machine in GiB, to one decimal.
#[cfg(target_os = "macos")]
pub fn machine_memory_gb() -> f64 {
    let total = simrun_exec::darwin::memory_bytes().unwrap_or(0) as f64;
    (total / GIB * 10.0).round() / 10.0
}

/// The physical memory of this machine in GiB, to one decimal.
#[cfg(target_os = "linux")]
pub fn machine_memory_gb() -> f64 {
    // MemTotal is the `totalram` of the kernel, which `sysconf(_SC_PHYS_PAGES)`
    // times the page size is as well
    let total = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|l| l.strip_prefix("MemTotal:"))
                .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<f64>().ok())
        })
        .unwrap_or(0.0)
        * 1024.0;
    (total / GIB * 10.0).round() / 10.0
}

/// The CPUs this process may run on, `os.process_cpu_count()`.
pub fn process_cpu_count() -> i64 {
    (cpus().len() as i64).max(1)
}

/// The CPUs this process may run on (its affinity), by their numbers.
#[cfg(target_os = "linux")]
pub fn cpus() -> Vec<usize> {
    nix::sched::sched_getaffinity(Pid::from_raw(0))
        .map(|set| {
            (0..nix::sched::CpuSet::count())
                .filter(|&cpu| set.is_set(cpu).unwrap_or(false))
                .collect()
        })
        .unwrap_or_default()
}

/// The CPUs of the machine, by their numbers: macOS has no affinity of a
/// process, every process may run on every CPU.
#[cfg(target_os = "macos")]
pub fn cpus() -> Vec<usize> {
    (0..std::thread::available_parallelism().map_or(1, std::num::NonZero::get)).collect()
}

/// The CPUs in the order the cores of the machine take them: one thread of
/// every physical core before the second threads of a core (its hyperthreads),
/// the fastest cores (`cpuinfo_max_freq`) first among them, so that a task of
/// a few cores gets whole fast cores; as given without the topology of sysfs.
pub fn cpu_order(cpus: &[usize], sys: &Path) -> Vec<usize> {
    let read = |cpu: usize, file: &str| {
        std::fs::read_to_string(sys.join(format!("cpu{cpu}")).join(file)).ok()
    };
    let mut keyed: Vec<(usize, i64, usize)> = cpus
        .iter()
        .map(|&cpu| {
            let siblings = read(cpu, "topology/thread_siblings_list")
                .map(|list| cpu_list_of(&list))
                .unwrap_or_default();
            let thread = siblings.iter().position(|&c| c == cpu).unwrap_or(0);
            let frequency = read(cpu, "cpufreq/cpuinfo_max_freq")
                .and_then(|f| f.trim().parse::<i64>().ok())
                .unwrap_or(0);
            (thread, -frequency, cpu)
        })
        .collect();
    keyed.sort_unstable();
    keyed.into_iter().map(|(_, _, cpu)| cpu).collect()
}

/// The CPUs of a list as the kernel writes it (`0-3,8,10-11`).
pub fn cpu_list_of(text: &str) -> Vec<usize> {
    let mut cpus = Vec::new();
    for part in text.trim().split(',').filter(|p| !p.is_empty()) {
        match part.split_once('-') {
            Some((a, b)) => {
                if let (Ok(a), Ok(b)) = (a.parse::<usize>(), b.parse::<usize>()) {
                    cpus.extend(a..=b);
                }
            }
            None => cpus.extend(part.parse::<usize>().ok()),
        }
    }
    cpus
}

/// Run `f` with the calling thread on the CPUs `cpus`, so that the processes
/// it starts, and theirs, run on them: a child inherits the affinity of the
/// thread which started it. The affinity of the thread is restored after;
/// the processes run on every CPU when it cannot be set.
#[cfg(target_os = "linux")]
pub fn on_cpus<T>(cpus: Option<&[usize]>, f: impl FnOnce() -> T) -> T {
    let Some(cpus) = cpus else { return f() };
    let thread = Pid::from_raw(0);
    let before = nix::sched::sched_getaffinity(thread);
    let mut set = nix::sched::CpuSet::new();
    let pinned = cpus.iter().all(|&cpu| set.set(cpu).is_ok())
        && nix::sched::sched_setaffinity(thread, &set).is_ok();
    if !pinned {
        log::warn!("the CPUs {cpus:?} cannot be set: the process runs on every CPU");
    }
    let result = f();
    if pinned && let Ok(before) = before {
        let _ = nix::sched::sched_setaffinity(thread, &before);
    }
    result
}

/// Run `f`: macOS cannot pin a process to CPUs, its processes run on every
/// CPU (the backend pins none there, its `cpus` are None).
#[cfg(target_os = "macos")]
pub fn on_cpus<T>(cpus: Option<&[usize]>, f: impl FnOnce() -> T) -> T {
    if let Some(cpus) = cpus {
        log::warn!("the CPUs {cpus:?} cannot be set on macOS: the process runs on every CPU");
    }
    f()
}

/// The CPUs as `docker run --cpuset-cpus` takes them.
pub fn cpu_list(cpus: &[usize]) -> String {
    cpus.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod cpu_tests {
    use super::*;

    #[test]
    fn whole_fast_cores_come_first() {
        let sys = tempfile::tempdir().unwrap();
        // two cores of two threads at 4.8 GHz, one core of one thread at 3.6 GHz
        for (cpu, siblings, frequency) in [
            (0, "0-1", 4_800_000),
            (1, "0-1", 4_800_000),
            (2, "2,3", 4_800_000),
            (3, "2,3", 4_800_000),
            (4, "4", 3_600_000),
        ] {
            let dir = sys.path().join(format!("cpu{cpu}"));
            std::fs::create_dir_all(dir.join("topology")).unwrap();
            std::fs::create_dir_all(dir.join("cpufreq")).unwrap();
            std::fs::write(
                dir.join("topology/thread_siblings_list"),
                format!("{siblings}\n"),
            )
            .unwrap();
            std::fs::write(
                dir.join("cpufreq/cpuinfo_max_freq"),
                format!("{frequency}\n"),
            )
            .unwrap();
        }
        assert_eq!(cpu_order(&[0, 1, 2, 3, 4], sys.path()), [0, 2, 4, 1, 3]);
        // without sysfs as given
        assert_eq!(cpu_order(&[3, 1, 2], Path::new("/nonexistent")), [1, 2, 3]);
        assert_eq!(cpu_list_of("0-2,5,7-8\n"), [0, 1, 2, 5, 7, 8]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_split_as_python_splits_them() {
        assert_eq!(
            split_lines("a\nb\r\nc\rd\u{2028}e"),
            ["a\n", "b\r\n", "c\r", "d\u{2028}", "e"]
        );
        assert_eq!(tail("a\nb\nc\n", Some(2)), "b\nc\n");
        assert_eq!(tail("a\nb", Some(5)), "a\nb");
        assert_eq!(tail("a\nb", None), "a\nb");
        assert_eq!(tail("", Some(1)), "");
    }

    #[test]
    fn container_names_are_valid_for_docker() {
        assert_eq!(container("r1", "a b/c", 2), "simrun-r1-a-b-c-2");
        assert_eq!(container("r", "é", 0), "simrun-r---0");
    }

    #[test]
    fn this_process_is_found_in_proc() {
        let pid = std::process::id();
        assert!(start_time(pid).is_some());
        assert_ne!(cmdline(pid).map(|line| line.len()), Some(0));
        assert!(start_time(u32::MAX).is_none());
        assert!(machine_memory_gb() > 0.0);
        assert!(process_cpu_count() >= 1);
    }
}
