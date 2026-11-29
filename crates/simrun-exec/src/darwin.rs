//! The processes of macOS through libproc and sysctl, where Linux reads
//! `/proc`: the children of a process, its memory and CPU time, its start,
//! state and command line, and the memory of the machine. The one module of
//! the harness with unsafe code, the calls of the C API of the system.
#![allow(unsafe_code)]

use std::ffi::{CStr, c_int, c_void};
use std::mem::size_of;
use std::sync::OnceLock;

/// The BSD record of a process, `None` when it is gone. A zombie has one,
/// with the status `SZOMB`.
fn bsd_info(pid: u32) -> Option<libc::proc_bsdinfo> {
    let pid = c_int::try_from(pid).ok()?;
    // SAFETY: proc_bsdinfo is plain data, for which zeroes are a value
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = size_of::<libc::proc_bsdinfo>() as c_int;
    // SAFETY: the buffer is a proc_bsdinfo of the size given
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut info).cast::<c_void>(),
            size,
        )
    };
    (written == size).then_some(info)
}

/// The resource usage of a process, `None` when it is gone, a zombie or of
/// another user.
fn rusage(pid: u32) -> Option<libc::rusage_info_v2> {
    let pid = c_int::try_from(pid).ok()?;
    // SAFETY: rusage_info_v2 is plain data, for which zeroes are a value
    let mut info: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
    // SAFETY: the buffer is a rusage_info_v2, the flavor RUSAGE_INFO_V2
    let status = unsafe {
        libc::proc_pid_rusage(
            pid,
            libc::RUSAGE_INFO_V2,
            (&raw mut info).cast::<libc::rusage_info_t>(),
        )
    };
    (status == 0).then_some(info)
}

/// The nanoseconds of a duration in the units of `mach_absolute_time`, which
/// the CPU times of `proc_pid_rusage` are given in (nanoseconds on `x86_64`,
/// 125/3 of them on Apple silicon).
#[allow(deprecated)] // libc refers to the crate mach2, which has the same call
fn nanoseconds(ticks: u64) -> u64 {
    static TIMEBASE: OnceLock<(u32, u32)> = OnceLock::new();
    let (numer, denom) = *TIMEBASE.get_or_init(|| {
        // SAFETY: zeroes are a value of the plain struct, which the call fills
        let (status, info) = unsafe {
            let mut info: libc::mach_timebase_info = std::mem::zeroed();
            (libc::mach_timebase_info(&raw mut info), info)
        };
        if status == 0 && info.numer > 0 && info.denom > 0 {
            (info.numer, info.denom)
        } else {
            (1, 1)
        }
    });
    (u128::from(ticks) * u128::from(numer) / u128::from(denom)) as u64
}

/// The children of a process (none when it is gone).
pub fn children(pid: u32) -> Vec<u32> {
    let Ok(parent) = c_int::try_from(pid) else {
        return Vec::new();
    };
    // SAFETY: without a buffer the call returns how many pids it may write
    let estimate = unsafe { libc::proc_listchildpids(parent, std::ptr::null_mut(), 0) };
    let Ok(estimate) = usize::try_from(estimate) else {
        return Vec::new();
    };
    // room for the children started since the estimate
    let mut pids: Vec<c_int> = vec![0; estimate + 64];
    let bytes = c_int::try_from(pids.len() * size_of::<c_int>()).unwrap_or(c_int::MAX);
    // SAFETY: the buffer holds `bytes` bytes of pids
    let written =
        unsafe { libc::proc_listchildpids(parent, pids.as_mut_ptr().cast::<c_void>(), bytes) };
    // the number of pids written, the unused rest of the buffer is zero
    pids.truncate(usize::try_from(written).unwrap_or(0).min(pids.len()));
    pids.into_iter()
        .filter_map(|p| u32::try_from(p).ok())
        .filter(|&p| p > 0)
        .collect()
}

/// A process as libproc sees it.
#[derive(Debug, Clone, Copy)]
pub struct Process {
    /// Its parent.
    pub ppid: u32,
    /// When it started in microseconds since the epoch, which tells a reused pid.
    pub start: u64,
    /// Its own user and system time in nanoseconds, without its children;
    /// `None` when it cannot be read (a zombie).
    pub cpu_ns: Option<u64>,
    /// Its physical footprint in bytes (the memory Activity Monitor shows:
    /// what it allocated, compressed or not, without the files it maps);
    /// `None` when it cannot be read.
    pub footprint: Option<u64>,
}

/// A process, `None` when it is gone.
pub fn process(pid: u32) -> Option<Process> {
    let info = bsd_info(pid)?;
    let usage = rusage(pid);
    Some(Process {
        ppid: info.pbi_ppid,
        start: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
        cpu_ns: usage.map(|u| nanoseconds(u.ri_user_time) + nanoseconds(u.ri_system_time)),
        footprint: usage.map(|u| u.ri_phys_footprint),
    })
}

/// When a process started in microseconds since the epoch, `None` when it is
/// gone.
pub fn start_time(pid: u32) -> Option<u64> {
    bsd_info(pid).map(|info| info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
}

/// Whether a process runs, a zombie not counted.
pub fn alive(pid: u32) -> bool {
    bsd_info(pid).is_some_and(|info| info.pbi_status != libc::SZOMB)
}

/// The command line of a process (`KERN_PROCARGS2`), `None` when it is gone
/// or of another user.
pub fn cmdline(pid: u32) -> Option<Vec<String>> {
    let pid = c_int::try_from(pid).ok()?;
    let mut argmax: c_int = 0;
    let mut argmax_size = size_of::<c_int>();
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    // SAFETY: the value of KERN_ARGMAX is an int of the size given
    let status = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&raw mut argmax).cast::<c_void>(),
            &raw mut argmax_size,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 || argmax <= 0 {
        return None;
    }
    let mut buffer = vec![0u8; usize::try_from(argmax).ok()?];
    let mut written = buffer.len();
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    // SAFETY: the buffer holds `size` bytes, the call writes at most as many
    let status = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buffer.as_mut_ptr().cast::<c_void>(),
            &raw mut written,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return None;
    }
    procargs(&buffer[..written.min(buffer.len())])
}

/// The arguments of the record of `KERN_PROCARGS2`: the number of the
/// arguments, the path of the executable and its padding of NULs, then the
/// arguments, each ended by a NUL (the environment follows).
fn procargs(record: &[u8]) -> Option<Vec<String>> {
    let count = usize::try_from(c_int::from_ne_bytes(
        record.get(..size_of::<c_int>())?.try_into().ok()?,
    ))
    .ok()?;
    let rest = &record[size_of::<c_int>()..];
    let path_end = rest.iter().position(|&b| b == 0)?;
    let mut rest = &rest[path_end..];
    while let [0, tail @ ..] = rest {
        rest = tail;
    }
    let mut argv = Vec::with_capacity(count);
    for _ in 0..count {
        let arg = CStr::from_bytes_until_nul(rest).ok()?;
        argv.push(arg.to_string_lossy().into_owned());
        rest = &rest[arg.to_bytes().len() + 1..];
    }
    Some(argv)
}

/// The physical memory of the machine in bytes (`hw.memsize`), `None` when it
/// cannot be read.
pub fn memory_bytes() -> Option<u64> {
    let mut bytes: u64 = 0;
    let mut size = size_of::<u64>();
    // SAFETY: the name is a C string, the value of hw.memsize a u64 of the size given
    let status = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&raw mut bytes).cast::<c_void>(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (status == 0 && bytes > 0).then_some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_and_its_children() {
        let me = std::process::id();
        let found = process(me).unwrap();
        assert!(found.start > 0);
        assert!(found.footprint.unwrap() > 0);
        assert!(found.cpu_ns.is_some());
        assert_eq!(start_time(me), Some(found.start));
        assert!(alive(me));
        assert!(process(u32::MAX).is_none());
        assert!(!alive(u32::MAX));
        assert!(memory_bytes().unwrap() > 0);
        let mut child = std::process::Command::new("sleep")
            .args(["5", "a b"])
            .spawn()
            .unwrap();
        assert!(children(me).contains(&child.id()));
        assert_eq!(process(child.id()).unwrap().ppid, me);
        assert_eq!(
            cmdline(child.id()).unwrap(),
            ["sleep", "5", "a b"].map(str::to_owned)
        );
        child.kill().unwrap();
        // a zombie until it is reaped
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!alive(child.id()));
        child.wait().unwrap();
    }

    #[test]
    fn the_record_of_procargs2() {
        let mut record = 2i32.to_ne_bytes().to_vec();
        record.extend(b"/bin/sleep\0\0\0\0sleep\0a b\0HOME=/x\0");
        assert_eq!(
            procargs(&record).unwrap(),
            ["sleep", "a b"].map(str::to_owned)
        );
        assert_eq!(procargs(&record[..2]), None);
    }
}
