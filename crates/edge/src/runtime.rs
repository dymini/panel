//! Cgroup-aware worker sizing and Linux CPU affinity helpers for the
//! Thread-per-Core (`current_thread` per pinned OS thread) runtime.

use std::fs;

const MAX_WORKERS: usize = 64;

/// Resolve the number of Thread-per-Core worker threads to spawn.
///
/// Precedence:
/// 1. Explicit `--workers <N>` CLI flag
/// 2. `TOKIO_WORKER_THREADS` environment variable
/// 3. Minimum of allowed CPU affinity count and Linux cgroup CPU quota (v2/v1),
///    falling back to `std::thread::available_parallelism()`.
pub fn resolve_worker_count(cli_workers: Option<usize>) -> usize {
    if let Some(n) = cli_workers.filter(|&n| n > 0) {
        return n.clamp(1, MAX_WORKERS);
    }
    if let Some(n) = std::env::var("TOKIO_WORKER_THREADS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
    {
        return n.clamp(1, MAX_WORKERS);
    }

    let allowed = allowed_cpus();
    let mut detected = if !allowed.is_empty() {
        allowed.len()
    } else {
        std::thread::available_parallelism().map_or(2, std::num::NonZeroUsize::get)
    };
    if let Some(quota) = cgroup_cpu_limit() {
        detected = detected.min(quota);
    }
    detected.clamp(1, MAX_WORKERS)
}

/// Return the list of logical CPU IDs this process is permitted to run on,
/// honoring `taskset` and Docker `--cpuset-cpus` on Linux.
#[cfg(target_os = "linux")]
pub fn allowed_cpus() -> Vec<usize> {
    let mut cpus = Vec::new();
    // SAFETY: `cpu_set_t` is POD and zero-initialized before passing to `sched_getaffinity`.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) == 0 {
            let max_cpus = libc::CPU_SETSIZE as usize;
            for cpu in 0..max_cpus {
                if libc::CPU_ISSET(cpu, &set) {
                    cpus.push(cpu);
                }
            }
        }
    }
    cpus
}

#[cfg(not(target_os = "linux"))]
pub fn allowed_cpus() -> Vec<usize> {
    Vec::new()
}

/// Pin the calling OS thread to a single logical CPU core on Linux.
/// Returns `false` silently if pinning is unsupported or denied by seccomp.
#[cfg(target_os = "linux")]
pub fn pin_current_thread(cpu: usize) -> bool {
    if cpu >= libc::CPU_SETSIZE as usize {
        return false;
    }
    // SAFETY: `cpu_set_t` is zero-initialized, `cpu < CPU_SETSIZE`, and `tid = 0` targets self.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        libc::CPU_SET(cpu, &mut set);
        libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) == 0
    }
}

#[cfg(not(target_os = "linux"))]
pub fn pin_current_thread(_cpu: usize) -> bool {
    false
}

/// Read the container's cgroup v2 or v1 CPU quota ceiling (rounded up to whole
/// cores, minimum 1), or `None` when unlimited / unavailable.
pub fn cgroup_cpu_limit() -> Option<usize> {
    if let Ok(text) = fs::read_to_string("/sys/fs/cgroup/cpu.max") {
        if let Some(limit) = parse_cgroup_v2_cpu_max(&text) {
            return Some(limit);
        }
    }
    let quota = fs::read_to_string("/sys/fs/cgroup/cpu/cpu.cfs_quota_us").ok()?;
    let period = fs::read_to_string("/sys/fs/cgroup/cpu/cpu.cfs_period_us").ok()?;
    parse_cgroup_v1_quota(&quota, &period)
}

fn parse_cgroup_v2_cpu_max(text: &str) -> Option<usize> {
    let mut parts = text.split_whitespace();
    let quota_str = parts.next()?;
    if quota_str == "max" {
        return None;
    }
    let quota = quota_str.parse::<u64>().ok()?;
    let period = parts.next()?.parse::<u64>().ok()?;
    if quota == 0 || period == 0 {
        return None;
    }
    Some(quota.div_ceil(period).clamp(1, MAX_WORKERS as u64) as usize)
}

fn parse_cgroup_v1_quota(quota_text: &str, period_text: &str) -> Option<usize> {
    let quota = quota_text.trim().parse::<i64>().ok()?;
    let period = period_text.trim().parse::<i64>().ok()?;
    if quota <= 0 || period <= 0 {
        return None;
    }
    Some(
        (quota as u64)
            .div_ceil(period as u64)
            .clamp(1, MAX_WORKERS as u64) as usize,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cgroup_v2_and_v1_cpu_quotas() {
        assert_eq!(parse_cgroup_v2_cpu_max("max 100000\n"), None);
        assert_eq!(parse_cgroup_v2_cpu_max("200000 100000\n"), Some(2));
        assert_eq!(parse_cgroup_v2_cpu_max("150000 100000\n"), Some(2));
        assert_eq!(parse_cgroup_v2_cpu_max("50000 100000\n"), Some(1));
        assert_eq!(parse_cgroup_v1_quota("-1\n", "100000\n"), None);
        assert_eq!(parse_cgroup_v1_quota("400000\n", "100000\n"), Some(4));
        assert_eq!(parse_cgroup_v1_quota("250000\n", "100000\n"), Some(3));
    }

    #[test]
    fn resolves_cli_worker_override_and_detects_linux_affinity() {
        assert_eq!(resolve_worker_count(Some(4)), 4);
        assert_eq!(resolve_worker_count(Some(200)), MAX_WORKERS);
        #[cfg(target_os = "linux")]
        assert!(!allowed_cpus().is_empty());
    }
}
