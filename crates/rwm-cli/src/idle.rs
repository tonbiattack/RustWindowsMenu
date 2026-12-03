//! Idle-cost sampling for `rwm bench --idle-seconds`.
//!
//! `explorer.exe` is sampled alongside `rwm-host.exe` so the numbers can be read
//! as "what RWM adds on top of the shell" rather than absolute figures alone.
//! Only CPU time and working-set size are read; no window titles, paths, or
//! command lines are inspected.

use std::time::{Duration, Instant};

use rwm_core::ipc_cache::SharedCacheClient;
use serde::Serialize;
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId};

use crate::error::{CliError, CliResult};

/// How long a single idle sample may run; long windows are clamped to keep the CLI snappy.
pub const MAX_IDLE_SECONDS: u64 = 60;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct IdleSample {
    pub name: &'static str,
    pub pid: u32,
    /// CPU time consumed during the window, scaled so 100 = one busy core.
    pub cpu_percent: f64,
    pub working_set_mb: f64,
    /// Change in working set over the window; negative means the process shrank.
    pub working_set_delta_kb: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct IdleReport {
    pub window_ms: u64,
    pub host: Option<IdleSample>,
    /// `None` when the shell window could not be resolved (e.g. a headless session).
    pub explorer: Option<IdleSample>,
    /// Speculative prefetches the host observed during the window; `None` without a live host.
    pub prefetch_requests_during_window: Option<u64>,
}

struct RawSample {
    cpu_100ns: u64,
    working_set_bytes: u64,
}

fn filetime_to_u64(time: FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

fn raw_sample(pid: u32) -> Option<RawSample> {
    unsafe {
        let handle: HANDLE = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let times = GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user);
        let mut counters = PROCESS_MEMORY_COUNTERS {
            cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            ..Default::default()
        };
        let memory = GetProcessMemoryInfo(handle, &mut counters, counters.cb);
        let _ = CloseHandle(handle);
        times.ok()?;
        memory.ok()?;
        Some(RawSample {
            cpu_100ns: filetime_to_u64(kernel) + filetime_to_u64(user),
            working_set_bytes: counters.WorkingSetSize as u64,
        })
    }
}

/// Explorer owns the desktop shell window, so its process id is the most direct
/// way to find the shell without enumerating every process.
pub fn explorer_pid() -> Option<u32> {
    unsafe {
        let shell = GetShellWindow();
        if shell.is_invalid() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(shell, Some(&mut pid));
        (pid != 0).then_some(pid)
    }
}

pub fn host_pid() -> Option<u32> {
    let client = SharedCacheClient::open()?;
    let pid = client.host_pid();
    (pid != 0).then_some(pid)
}

/// CPU share of one process across `window`, in per-core percent.
fn cpu_percent(delta_cpu_100ns: u64, window: Duration) -> f64 {
    let window_ms = window.as_secs_f64() * 1000.0;
    if window_ms <= 0.0 {
        return 0.0;
    }
    // 10_000 x 100 ns ticks per millisecond.
    (delta_cpu_100ns as f64 / 10_000.0) / window_ms * 100.0
}

fn to_sample(
    name: &'static str,
    pid: u32,
    before: &RawSample,
    after: &RawSample,
    window: Duration,
) -> IdleSample {
    let delta_cpu = after.cpu_100ns.saturating_sub(before.cpu_100ns);
    let delta_bytes = after.working_set_bytes as i64 - before.working_set_bytes as i64;
    IdleSample {
        name,
        pid,
        cpu_percent: cpu_percent(delta_cpu, window),
        working_set_mb: after.working_set_bytes as f64 / (1024.0 * 1024.0),
        working_set_delta_kb: delta_bytes / 1024,
    }
}

/// Samples `rwm-host.exe` and `explorer.exe` for `seconds` of quiet time.
///
/// The window should not contain menu interaction to be meaningful; the caller
/// is expected to tell the user to leave the machine alone.
pub fn measure(seconds: u64) -> CliResult<IdleReport> {
    let seconds = seconds.clamp(1, MAX_IDLE_SECONDS);
    let window = Duration::from_secs(seconds);
    let host = host_pid();
    let explorer = explorer_pid();
    let prefetch_before =
        crate::metrics::load().map(|snapshot| snapshot.counters.prefetch_requests);

    let host_before = host.and_then(raw_sample);
    let explorer_before = explorer.and_then(raw_sample);
    if host.is_some() && host_before.is_none() {
        return Err(CliError::new(
            "cannot read rwm-host.exe process counters (access denied); run without elevation or with matching elevation",
        ));
    }

    let started = Instant::now();
    while started.elapsed() < window {
        std::thread::sleep(Duration::from_millis(50).min(window - started.elapsed()));
    }
    let elapsed = started.elapsed();

    let host_after = host.and_then(raw_sample);
    let explorer_after = explorer.and_then(raw_sample);
    let prefetch_after = crate::metrics::load().map(|snapshot| snapshot.counters.prefetch_requests);

    let host_sample = match (host, host_before, host_after) {
        (Some(pid), Some(before), Some(after)) => {
            Some(to_sample("rwm-host", pid, &before, &after, elapsed))
        }
        _ => None,
    };
    let explorer_sample = match (explorer, explorer_before, explorer_after) {
        (Some(pid), Some(before), Some(after)) => {
            Some(to_sample("explorer", pid, &before, &after, elapsed))
        }
        _ => None,
    };

    Ok(IdleReport {
        window_ms: elapsed.as_millis() as u64,
        host: host_sample,
        explorer: explorer_sample,
        prefetch_requests_during_window: match (prefetch_before, prefetch_after) {
            (Some(before), Some(after)) => Some(after.saturating_sub(before)),
            _ => None,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_percent_scales_with_window_and_ticks() {
        // 100 ms of CPU over a 1000 ms window is 10% of one core.
        assert!((cpu_percent(1_000_000, Duration::from_secs(1)) - 10.0).abs() < 1e-9);
        // A fully busy core for two seconds reports 100%.
        assert!((cpu_percent(20_000_000, Duration::from_secs(2)) - 100.0).abs() < 1e-9);
        assert_eq!(cpu_percent(5_000_000, Duration::ZERO), 0.0);
    }

    #[test]
    fn sample_reports_working_set_and_shrinkage() {
        let before = RawSample {
            cpu_100ns: 1_000_000,
            working_set_bytes: 10 * 1024 * 1024,
        };
        let after = RawSample {
            cpu_100ns: 1_500_000,
            working_set_bytes: 8 * 1024 * 1024,
        };
        let sample = to_sample("rwm-host", 42, &before, &after, Duration::from_secs(1));
        assert_eq!(sample.pid, 42);
        assert_eq!(sample.working_set_mb, 8.0);
        assert_eq!(sample.working_set_delta_kb, -2048);
        assert!((sample.cpu_percent - 5.0).abs() < 1e-9);
    }

    #[test]
    fn current_process_counters_are_readable() {
        let raw = raw_sample(std::process::id()).expect("own process counters must be readable");
        assert!(raw.working_set_bytes > 0);
        // A short-lived test process can still report 0 CPU; only the read must succeed.
        let _ = raw.cpu_100ns;
    }

    #[test]
    fn clamped_window_bounds_are_sane() {
        assert_eq!(MAX_IDLE_SECONDS, 60);
    }
}
