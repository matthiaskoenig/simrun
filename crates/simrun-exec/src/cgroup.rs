//! The limits and the usage of the cgroup (v2) a worker runs in, `simrun.cgroup`.

use std::path::{Path, PathBuf};

/// The cgroup of the process, the mount of cgroup v2 of a pod.
pub const CGROUP_ROOT: &str = "/sys/fs/cgroup";

/// The directory of the cgroup: `SIMRUN_CGROUP_ROOT` (the tests), else
/// [`CGROUP_ROOT`].
pub fn root(env: &crate::env::Env) -> PathBuf {
    PathBuf::from(env.get("SIMRUN_CGROUP_ROOT").unwrap_or(CGROUP_ROOT))
}

fn read(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|t| t.trim().to_owned())
}

fn field(root: &Path, file: &str, key: &str) -> Option<i64> {
    let text = read(&root.join(file))?;
    text.lines().find_map(|line| {
        let (k, v) = line.split_once(' ').unwrap_or((line, ""));
        (k == key).then(|| v.trim().parse().ok()).flatten()
    })
}

/// The cores the quota of `cpu.max` allows, rounded down and at least 1;
/// `None` without a quota or without the file.
pub fn cpu_quota(root: &Path) -> Option<u64> {
    let text = read(&root.join("cpu.max"))?;
    let (quota, period) = text.split_once(' ').unwrap_or((&text, ""));
    if quota == "max" {
        return None;
    }
    let quota: u64 = quota.parse().ok()?;
    let period: u64 = if period.is_empty() {
        100_000
    } else {
        period.parse().ok()?
    };
    Some((quota / period.max(1)).max(1))
}

/// The memory limit of `memory.max` in bytes, `None` without a limit.
pub fn memory_limit(root: &Path) -> Option<u64> {
    let text = read(&root.join("memory.max"))?;
    if text == "max" {
        return None;
    }
    text.parse().ok()
}

/// The anonymous memory of `memory.stat` (`anon`) in bytes: what the
/// processes allocated, without the page cache which `memory.peak` counts.
pub fn memory_anon(root: &Path) -> Option<u64> {
    field(root, "memory.stat", "anon").map(|v| v.max(0) as u64)
}

/// The processes of the cgroup the out of memory killer killed (`oom_kill` of
/// `memory.events`), the evidence of a kill for memory.
pub fn memory_oom_kills(root: &Path) -> Option<i64> {
    field(root, "memory.events", "oom_kill")
}

/// The seconds the processes waited for the CPU quota (`throttled_usec` of
/// `cpu.stat`).
pub fn cpu_throttled_seconds(root: &Path) -> Option<f64> {
    field(root, "cpu.stat", "throttled_usec").map(|v| v as f64 / 1e6)
}

/// The CPU the processes of the cgroup used (`cpu.stat` `usage_usec`) in
/// microseconds; `None` without the counter.
pub fn cpu_usage_usec(root: &Path) -> Option<u64> {
    field(root, "cpu.stat", "usage_usec").and_then(|v| u64::try_from(v).ok())
}

#[cfg(test)]
mod tests {
    //! The tests of `tests/test_cgroup.py`.
    use super::*;

    #[test]
    fn cpu_quota_parses() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("cpu.max"), "400000 100000\n").unwrap();
        assert_eq!(cpu_quota(root), Some(4));
        std::fs::write(root.join("cpu.max"), "50000 100000\n").unwrap();
        assert_eq!(cpu_quota(root), Some(1));
        std::fs::write(root.join("cpu.max"), "max 100000\n").unwrap();
        assert_eq!(cpu_quota(root), None);
    }

    #[test]
    fn missing_files_give_none() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(cpu_quota(root), None);
        assert_eq!(memory_limit(root), None);
        assert_eq!(memory_anon(root), None);
        assert_eq!(memory_oom_kills(root), None);
        assert_eq!(cpu_throttled_seconds(root), None);
    }

    #[test]
    fn memory_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("memory.max"), "8589934592\n").unwrap();
        assert_eq!(memory_limit(root), Some(8_589_934_592));
        std::fs::write(root.join("memory.max"), "max\n").unwrap();
        assert_eq!(memory_limit(root), None);
        std::fs::write(
            root.join("memory.stat"),
            "file 100\nanon 4096\nanon_thp 0\n",
        )
        .unwrap();
        assert_eq!(memory_anon(root), Some(4096));
        std::fs::write(root.join("memory.events"), "low 0\noom 2\noom_kill 1\n").unwrap();
        assert_eq!(memory_oom_kills(root), Some(1));
        std::fs::write(
            root.join("cpu.stat"),
            "usage_usec 10\nthrottled_usec 2500000\n",
        )
        .unwrap();
        assert_eq!(cpu_throttled_seconds(root), Some(2.5));
    }
}
