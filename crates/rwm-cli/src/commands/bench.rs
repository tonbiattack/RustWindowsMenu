use std::process::ExitCode;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::cli::BenchArgs;
use crate::error::CliResult;
use crate::idle::{self, IdleReport};
use crate::metrics::{self, Counters, LatencySummary};
use crate::output::{print, print_json};
use crate::probe::{self, ProbeRequest};
use crate::target;
use rwm_core::inspect::BenchReport;
use rwm_core::ipc_cache::{now_tick_ms, SharedCacheClient, SharedCacheHost, ShowRequest};

pub fn run(args: &BenchArgs) -> CliResult<ExitCode> {
    let _resolved = target::resolve(&args.target)?;
    let request = BenchArgs {
        target: args.target.clone(),
        runs: args.runs,
        idle_seconds: None,
        json: true,
        timeout_ms: args.timeout_ms,
    };
    let value = probe::run(
        &ProbeRequest::Bench(request),
        Duration::from_millis(args.timeout_ms),
        "bench",
    )?;
    let report: BenchReport = serde_json::from_value(value)?;
    let cache = speculative_cache();
    let idle = args.idle_seconds.map(idle::measure).transpose()?;
    let output = BenchOutput {
        report: &report,
        speculative_cache: cache,
        idle,
    };
    if args.json {
        print_json(&output)?;
    } else {
        let ipc_ms = measure_cache_handoff_ms();
        print(&render(&output, ipc_ms));
    }
    Ok(ExitCode::SUCCESS)
}

#[derive(Serialize)]
struct BenchOutput<'a> {
    #[serde(flatten)]
    report: &'a BenchReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    speculative_cache: Option<SpeculativeCache>,
    #[serde(skip_serializing_if = "Option::is_none")]
    idle: Option<IdleReport>,
}

/// Counters from the *running* host, read from the snapshot it flushes every 5 s.
///
/// Explorer-side fallbacks never reach the host, so `hit_rate` describes only the
/// clicks the host was asked about.
#[derive(Serialize)]
struct SpeculativeCache {
    host_pid: u32,
    uptime_ms: u64,
    snapshot_age_ms: u64,
    fresh: bool,
    counters: Counters,
    hit_rate: Option<f64>,
    latency: LatencySummary,
    cached_menus: usize,
}

fn speculative_cache() -> Option<SpeculativeCache> {
    let snapshot = metrics::load()?;
    Some(SpeculativeCache {
        host_pid: snapshot.host_pid,
        uptime_ms: snapshot.uptime_ms,
        snapshot_age_ms: metrics::snapshot_age_ms(&snapshot),
        fresh: metrics::is_fresh(&snapshot),
        hit_rate: snapshot.counters.hit_rate(),
        counters: snapshot.counters,
        latency: snapshot.latency,
        cached_menus: snapshot.cache_entries,
    })
}

fn measure_cache_handoff_ms() -> Option<f64> {
    let name = format!(r"Local\RwmBenchShm_{}", std::process::id());
    let host = SharedCacheHost::create_named(&name).ok()?;
    host.set_host_info(std::process::id(), 0x1010);
    let now = now_tick_ms();
    let hash = 0xDEAD_BEEF_CAFE_BABEu64;
    host.publish_slots(&[(hash, now + 60_000)]);
    let client = SharedCacheClient::open_named(&name)?;
    let req = ShowRequest {
        request_seq: 0,
        key_hash: hash,
        clipboard_seq: 1,
        anchor_x: 100,
        anchor_y: 100,
        defview_hwnd: 1,
        explorer_root_hwnd: 2,
        no_animation: true,
    };
    const ROUNDS: u32 = 200;
    let start = Instant::now();
    for _ in 0..ROUNDS {
        let ready = client.is_ready_or_in_flight(hash, now);
        std::hint::black_box(ready);
        let _ = client.try_write_show(&req);
        let read = host.read_show();
        std::hint::black_box(read);
    }
    Some(start.elapsed().as_secs_f64() * 1000.0 / f64::from(ROUNDS))
}

fn render(output: &BenchOutput<'_>, ipc_ms: Option<f64>) -> String {
    let report = output.report;
    let ipc_text = ipc_ms.map_or_else(String::new, |ms| format!(" (IPC handoff {ms:.4} ms)"));
    let mut text = format!(
        "Target: {}\nCold root: {:.3} ms (query {:.3} ms)\nWarm root p50/p95: {:.3}/{:.3} ms\nWarm query p50/p95: {:.3}/{:.3} ms\nEager submenu: {:.3} ms; lazy loading saves this on open\nMSIX packaged verbs: {}\n\nv0.3 Speculative cache hit (hover / selection prebuilt):\n  0.000 ms shell query wait{ipc_text}\n\nPerceived remaining latency after button hold:\n",
        report.target.display(),
        report.native_cold_root_ms,
        report.native_cold_query_ms,
        report.native_warm_root.p50_ms,
        report.native_warm_root.p95_ms,
        report.native_warm_query.p50_ms,
        report.native_warm_query.p95_ms,
        report.eager_submenu_ms,
        report.msix_count
    );
    for latency in &report.simulated_latency {
        let hold = f64::from(latency.hold_ms);
        let v03_p50 = (report.native_warm_root.p50_ms - hold).max(0.0);
        let v03_p95 = (report.native_warm_root.p95_ms - hold).max(0.0);
        text.push_str(&format!(
            "  {:>3} ms hold: v0.3 (t=0 ms) p50 {:.3} / p95 {:.3} ms | fallback (15 ms arm) p50 {:.3} / p95 {:.3} ms\n",
            latency.hold_ms, v03_p50, v03_p95, latency.p50_ms, latency.p95_ms
        ));
    }
    text.push_str("\nSlow handlers:\n");
    for handler in report
        .handlers
        .iter()
        .filter(|handler| handler.warm_ms.is_some_and(|ms| ms >= 30.0))
    {
        text.push_str(&format!(
            "  {:.3} ms {} {}\n",
            handler.warm_ms.unwrap(),
            handler.name,
            handler.clsid
        ));
    }
    text.push_str(&render_cache(output.speculative_cache.as_ref()));
    text.push_str(&render_idle(output.idle.as_ref()));
    text
}

fn render_cache(cache: Option<&SpeculativeCache>) -> String {
    let Some(cache) = cache else {
        return "\nSpeculative cache: no snapshot from a running rwm-host (start it with `rwm start`).\n"
            .to_string();
    };
    let counters = &cache.counters;
    let mut text = format!(
        "\nSpeculative cache (host pid {} up {:.0} s, snapshot {:.1} s old{}):\n  Prefetches requested/built/failed: {}/{}/{}\n  Clicks claimed/missed: {}/{}",
        cache.host_pid,
        cache.uptime_ms as f64 / 1000.0,
        cache.snapshot_age_ms as f64 / 1000.0,
        if cache.fresh { "" } else { ", STALE" },
        counters.prefetch_requests,
        counters.prefetches_built,
        counters.prefetch_failures,
        counters.show_claimed,
        counters.show_missed
    );
    match cache.hit_rate {
        Some(rate) => text.push_str(&format!(" -> hit rate {:.1}%\n", rate * 100.0)),
        None => text.push_str(" -> hit rate n/a (no right-click recorded yet)\n"),
    }
    text.push_str(&format!(
        "  Click-to-menu p50/p95: {:.3}/{:.3} ms over {} samples\n  Menus cached at snapshot: {}\n  Explorer-side native fallbacks are invisible here; see `rwm doctor` for hook state.\n",
        cache.latency.p50_ms,
        cache.latency.p95_ms,
        cache.latency.samples,
        cache.cached_menus
    ));
    text
}

fn render_idle(idle: Option<&IdleReport>) -> String {
    let Some(idle) = idle else {
        return String::new();
    };
    let mut text = format!(
        "\nIdle cost over {:.1} s (no menu interaction):\n",
        idle.window_ms as f64 / 1000.0
    );
    for sample in idle.host.iter().chain(idle.explorer.iter()) {
        text.push_str(&format!(
            "  {:<10} pid {:<6} CPU {:>5.2}%  working set {:.1} MB (delta {} KB)\n",
            sample.name,
            sample.pid,
            sample.cpu_percent,
            sample.working_set_mb,
            sample.working_set_delta_kb
        ));
    }
    if idle.host.is_none() {
        text.push_str("  rwm-host not running; RWM contributes no idle cost while stopped.\n");
    }
    match idle.prefetch_requests_during_window {
        Some(0) => text.push_str("  Speculative prefetches while idle: 0\n"),
        Some(count) => text.push_str(&format!(
            "  Speculative prefetches while idle: {count} (unexpected without hover/selection)\n"
        )),
        None => {}
    }
    text
}
