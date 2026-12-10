//! `GET /v1/cm/health`: how the machine is doing, as Claude Manager's
//! `health.sh` said over ssh: the home folder's disk, memory, load, the
//! processors and the uptime. Memory, load and uptime are Linux's `/proc`;
//! elsewhere they are 0.

use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use axum::extract::State;
use axum::Json;
use conductor_core::cm::Health;

use crate::error::ApiError;
use crate::routes::{blocking, Shared};

/// `GET /v1/cm/health`
pub(super) async fn health(State(state): State<Shared>) -> Result<Json<Health>, ApiError> {
    blocking(move || Ok(Json(probe(&state.config.home)))).await
}

fn probe(home: &Path) -> Health {
    let read = |path: &str| fs::read_to_string(path).unwrap_or_default();
    let (disk_total, disk_free) = disk(home).unwrap_or((0, 0));
    let (mem_total, mem_available) = memory(&read("/proc/meminfo"));
    let (load1, load5) = load(&read("/proc/loadavg"));
    Health {
        disk_total,
        disk_free,
        mem_total,
        mem_available,
        load1,
        load5,
        cpus: std::thread::available_parallelism().map_or(0, |cpus| cpus.get() as u32),
        uptime_seconds: uptime(&read("/proc/uptime")),
    }
}

/// The size of the disk `path` is on, and what an unprivileged user may
/// still write there (`df`'s Size and Avail), in bytes.
fn disk(path: &Path) -> Option<(u64, u64)> {
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: statvfs only writes into the struct it's given, and the path
    // is a NUL-terminated string that outlives the call.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    // u64 on Linux, narrower on macOS.
    #[allow(clippy::unnecessary_cast)]
    let (block, blocks, available) = (
        stat.f_frsize as u64,
        stat.f_blocks as u64,
        stat.f_bavail as u64,
    );
    Some((
        blocks.saturating_mul(block),
        available.saturating_mul(block),
    ))
}

/// Pure: MemTotal and MemAvailable from `/proc/meminfo`, in bytes.
fn memory(meminfo: &str) -> (u64, u64) {
    let mut total = 0;
    let mut available = 0;
    for line in meminfo.lines() {
        let mut words = line.split_whitespace();
        let field = match words.next() {
            Some("MemTotal:") => &mut total,
            Some("MemAvailable:") => &mut available,
            _ => continue,
        };
        // In KiB, whatever the line says.
        *field = words
            .next()
            .and_then(|kib| kib.parse::<u64>().ok())
            .unwrap_or(0)
            .saturating_mul(1024);
    }
    (total, available)
}

/// Pure: the load over 1 and 5 minutes, from `/proc/loadavg`.
fn load(loadavg: &str) -> (f64, f64) {
    let mut words = loadavg
        .split_whitespace()
        .map(|word| word.parse().unwrap_or(0.0));
    (words.next().unwrap_or(0.0), words.next().unwrap_or(0.0))
}

/// Pure: whole seconds up, from `/proc/uptime`.
fn uptime(text: &str) -> u64 {
    text.split_whitespace()
        .next()
        .and_then(|seconds| seconds.split('.').next())
        .and_then(|seconds| seconds.parse().ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_memory_in_bytes() {
        let meminfo = "MemTotal:       16303428 kB\nMemFree:         1032116 kB\nMemAvailable:    9876543 kB\nBuffers:          123 kB\n";
        assert_eq!(memory(meminfo), (16_303_428 * 1024, 9_876_543 * 1024));
        assert_eq!(memory(""), (0, 0));
        assert_eq!(memory("MemTotal: lots kB\n"), (0, 0));
    }

    #[test]
    fn reads_load_and_uptime() {
        let (one, five) = load("0.52 1.10 0.98 2/1234 56789\n");
        assert!((one - 0.52).abs() < 1e-9 && (five - 1.1).abs() < 1e-9);
        assert_eq!(load(""), (0.0, 0.0));
        assert_eq!(uptime("3600.42 7000.00\n"), 3600);
        assert_eq!(uptime("12 3"), 12);
        assert_eq!(uptime(""), 0);
    }

    #[test]
    fn measures_the_disk_and_the_machine() {
        let dir = tempfile::tempdir().unwrap();
        let (total, free) = disk(dir.path()).unwrap();
        assert!(total > 0 && free <= total, "{total} {free}");
        assert!(disk(&dir.path().join("nowhere")).is_none());
        let health = probe(dir.path());
        assert!(health.cpus >= 1);
        if cfg!(target_os = "linux") {
            assert!(health.mem_total > 0 && health.mem_available <= health.mem_total);
            assert!(health.uptime_seconds > 0);
        }
    }
}
