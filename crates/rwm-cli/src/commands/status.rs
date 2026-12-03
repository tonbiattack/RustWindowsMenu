use std::path::PathBuf;
use std::process::ExitCode;

use rwm_core::build_info::{ABI_VERSION, BUILD_ID};
use rwm_core::ipc_cache::SharedCacheClient;
use rwm_core::{classic, handlers};
use serde::Serialize;

use super::config::{self, ConfigState};
use crate::error::CliResult;
use crate::hookdll::{self, HookDllProbe};
use crate::host;
use crate::metrics;
use crate::output::{fields, print, print_json};

#[derive(Serialize)]
struct StatusReport {
    version: &'static str,
    build_id: &'static str,
    abi_version: u32,
    config: ConfigState,
    /// Present when the emergency stop file `%LOCALAPPDATA%\RustWindowsMenu\DISABLE_HOOK` exists.
    kill_switch_active: bool,
    hook_dll: Option<HookDllProbe>,
    searched: Vec<PathBuf>,
    host_running: bool,
    host_cache_active: bool,
    /// Counters flushed by the running host; absent when it never ran or was killed.
    cache_metrics: Option<CacheSummary>,
    classic: Option<classic::ClassicStatus>,
    classic_error: Option<String>,
    blocked_handlers: usize,
    blocked_handlers_error: Option<String>,
}

#[derive(Serialize)]
struct CacheSummary {
    host_pid: u32,
    uptime_ms: u64,
    snapshot_age_ms: u64,
    fresh: bool,
    prefetches_requested: u64,
    prefetches_built: u64,
    show_claimed: u64,
    show_missed: u64,
    hit_rate: Option<f64>,
    click_to_menu_p50_ms: f64,
    click_to_menu_p95_ms: f64,
    samples: u64,
    cached_menus: usize,
}

impl CacheSummary {
    fn from_snapshot(snapshot: &metrics::MetricsSnapshot) -> Self {
        Self {
            host_pid: snapshot.host_pid,
            uptime_ms: snapshot.uptime_ms,
            snapshot_age_ms: metrics::snapshot_age_ms(snapshot),
            fresh: metrics::is_fresh(snapshot),
            prefetches_requested: snapshot.counters.prefetch_requests,
            prefetches_built: snapshot.counters.prefetches_built,
            show_claimed: snapshot.counters.show_claimed,
            show_missed: snapshot.counters.show_missed,
            hit_rate: snapshot.counters.hit_rate(),
            click_to_menu_p50_ms: snapshot.latency.p50_ms,
            click_to_menu_p95_ms: snapshot.latency.p95_ms,
            samples: snapshot.latency.samples,
            cached_menus: snapshot.cache_entries,
        }
    }
}

pub fn run(json: bool) -> CliResult<ExitCode> {
    let exe = std::env::current_exe()?;
    let probe = hookdll::locate(&exe).map(|path| hookdll::probe(&path));
    let classic = classic::status().map_err(|error| error.to_string());
    let blocked = handlers::list_blocked().map_err(|error| error.to_string());
    let host = host::host_state(host::HOST_MUTEX_NAME);
    let host_cache_active = SharedCacheClient::open().is_some_and(|c| c.is_valid());
    let report = StatusReport {
        version: env!("CARGO_PKG_VERSION"),
        build_id: BUILD_ID,
        abi_version: ABI_VERSION,
        config: config::state(),
        kill_switch_active: rwm_core::config::is_kill_switch_active(),
        searched: hookdll::candidate_paths(&exe),
        host_running: host != host::HostState::Stopped,
        host_cache_active,
        cache_metrics: metrics::load().as_ref().map(CacheSummary::from_snapshot),
        classic: classic.as_ref().ok().cloned(),
        classic_error: classic.err(),
        blocked_handlers: blocked.as_ref().map_or(0, Vec::len),
        blocked_handlers_error: blocked.err(),
        hook_dll: probe,
    };
    if json {
        print_json(&report)?;
    } else {
        let dll = report.hook_dll.as_ref().map_or_else(
            || "not found".to_string(),
            |probe| {
                format!(
                    "{} ({})",
                    probe.path.display(),
                    if probe.is_usable() {
                        "OK".into()
                    } else {
                        probe.problems.join("; ")
                    }
                )
            },
        );
        print(&fields(&[
            (
                "Version",
                format!("{} / {BUILD_ID} / ABI {ABI_VERSION}", report.version),
            ),
            (
                "Config",
                if report.config.valid {
                    report.config.path.display().to_string()
                } else {
                    report.config.error.clone().unwrap_or_default()
                },
            ),
            ("Hook DLL", dll),
            (
                "Host",
                match host {
                    host::HostState::Running if report.host_cache_active => {
                        "running (speculative cache active)".into()
                    }
                    host::HostState::Running => "running".into(),
                    host::HostState::RunningOtherIntegrity => {
                        "running (another integrity level)".into()
                    }
                    host::HostState::Stopped => "stopped".into(),
                },
            ),
            (
                "Classic menu",
                report.classic.as_ref().map_or_else(
                    || "unknown".into(),
                    |status| {
                        if status.classic_menu_enabled {
                            "on".into()
                        } else {
                            "off".into()
                        }
                    },
                ),
            ),
            ("Blocked handlers", report.blocked_handlers.to_string()),
            (
                "Kill switch",
                if report.kill_switch_active {
                    "ACTIVE (hook disabled by DISABLE_HOOK)".into()
                } else {
                    "off".into()
                },
            ),
            ("Cache metrics", metrics_line(report.cache_metrics.as_ref())),
        ]));
    }
    Ok(ExitCode::SUCCESS)
}

fn metrics_line(summary: Option<&CacheSummary>) -> String {
    let Some(summary) = summary else {
        return "no snapshot yet (start the host and use the menu)".into();
    };
    let hit_rate = summary
        .hit_rate
        .map_or_else(|| "n/a".to_string(), |rate| format!("{:.1}%", rate * 100.0));
    let age = if summary.fresh {
        String::new()
    } else {
        format!(", stale {:.0} s", summary.snapshot_age_ms as f64 / 1000.0)
    };
    format!(
        "{hit_rate} hit, click-to-menu p50 {:.2} ms / p95 {:.2} ms ({} samples), {} cached, {} prefetches{age}",
        summary.click_to_menu_p50_ms,
        summary.click_to_menu_p95_ms,
        summary.samples,
        summary.cached_menus,
        summary.prefetches_built
    )
}
