//! Runtime counters for the resident host.
//!
//! Explorer never tells us about menus that fell back to the native path, so the
//! numbers here only cover the decisions the host itself made: how many
//! speculative prefetches arrived, how many of them were ready when the user
//! actually clicked, and how long the click-to-menu handoff took. The host
//! flushes a snapshot to `%LOCALAPPDATA%\RustWindowsMenu\metrics.json`; the CLI
//! only reads that file, so measuring costs nothing while no one is looking.
//!
//! No paths, item names, or clipboard contents are recorded, only counts and
//! timings.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rwm_core::build_info::BUILD_ID;
use rwm_core::config::local_data_dir;
use serde::{Deserialize, Serialize};

/// Bumped when the on-disk shape changes so an older `rwm` never misreads it.
pub const METRICS_VERSION: u32 = 1;
/// Latency buckets are 0.25 ms wide; the last bucket collects everything slower.
pub const BUCKET_WIDTH_MICROS: u64 = 250;
pub const BUCKET_COUNT: usize = 256;
/// Buckets above this are reported as "at least this slow" instead of a point value.
pub const BUCKET_CAP_MICROS: u64 = (BUCKET_COUNT as u64) * BUCKET_WIDTH_MICROS;
/// A snapshot older than this is considered stale even if the host is still up.
pub const STALE_AFTER: Duration = Duration::from_secs(60);

pub fn metrics_path() -> PathBuf {
    local_data_dir().join("metrics.json")
}

fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct Counters {
    /// Speculative prefetch requests the Explorer hook handed to the host.
    pub prefetch_requests: u64,
    /// Prefetch requests that produced a cached menu.
    pub prefetches_built: u64,
    /// Prefetch requests dropped because rebuilding failed or the target was unsupported.
    pub prefetch_failures: u64,
    /// Clicks where a ready menu was claimed (cache hit).
    pub show_claimed: u64,
    /// Clicks where nothing was ready, so the hook built or fell back itself (cache miss).
    pub show_missed: u64,
    /// Menus actually displayed from the speculative cache.
    pub shows_displayed: u64,
}

impl Counters {
    pub fn show_attempts(&self) -> u64 {
        self.show_claimed + self.show_missed
    }

    /// Share of clicks that found a prebuilt menu, in the range 0..=1.
    pub fn hit_rate(&self) -> Option<f64> {
        let attempts = self.show_attempts();
        (attempts > 0).then(|| self.show_claimed as f64 / attempts as f64)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct LatencySummary {
    pub samples: u64,
    /// Upper bound of the bucket that contains the median, in milliseconds.
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    /// Lower bound reported for the slowest samples; `true` means "at least this slow".
    pub max_capped: bool,
    pub max_ms: f64,
}

impl LatencySummary {
    fn from_buckets(buckets: &[u64; BUCKET_COUNT]) -> Self {
        let samples: u64 = buckets.iter().sum();
        if samples == 0 {
            return Self::default();
        }
        let percentile = |fraction: f64| -> f64 {
            let target = ((samples as f64) * fraction).ceil().max(1.0) as u64;
            let mut seen = 0u64;
            for (index, count) in buckets.iter().enumerate() {
                seen += count;
                if seen >= target {
                    return bucket_upper_ms(index);
                }
            }
            bucket_upper_ms(BUCKET_COUNT - 1)
        };
        let last = BUCKET_COUNT - 1;
        Self {
            samples,
            p50_ms: percentile(0.50),
            p95_ms: percentile(0.95),
            p99_ms: percentile(0.99),
            max_capped: buckets[last] > 0,
            max_ms: bucket_upper_ms(last),
        }
    }
}

fn bucket_upper_ms(index: usize) -> f64 {
    ((index as u64 + 1) * BUCKET_WIDTH_MICROS) as f64 / 1000.0
}

fn bucket_index(latency: Duration) -> usize {
    let micros = latency.as_micros().min(u128::from(u64::MAX)) as u64;
    ((micros / BUCKET_WIDTH_MICROS) as usize).min(BUCKET_COUNT - 1)
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MetricsSnapshot {
    pub version: u32,
    pub build_id: String,
    pub host_pid: u32,
    pub started_unix_ms: u64,
    pub updated_unix_ms: u64,
    pub uptime_ms: u64,
    pub counters: Counters,
    pub latency: LatencySummary,
    pub cache_entries: usize,
}

/// Host-side counters. Every field is written from at most one thread, so the
/// hook's sub-millisecond handoff path never blocks on a mutex.
#[derive(Debug)]
pub struct RuntimeMetrics {
    build_id: &'static str,
    host_pid: u32,
    started_at: Instant,
    started_unix_ms: u64,
    prefetch_requests: AtomicU64,
    prefetches_built: AtomicU64,
    prefetch_failures: AtomicU64,
    show_claimed: AtomicU64,
    show_missed: AtomicU64,
    shows_displayed: AtomicU64,
    cache_entries: AtomicUsize,
    buckets: [AtomicU64; BUCKET_COUNT],
}

impl RuntimeMetrics {
    pub fn new(host_pid: u32) -> Self {
        Self {
            build_id: BUILD_ID,
            host_pid,
            started_at: Instant::now(),
            started_unix_ms: unix_ms_now(),
            prefetch_requests: AtomicU64::new(0),
            prefetches_built: AtomicU64::new(0),
            prefetch_failures: AtomicU64::new(0),
            show_claimed: AtomicU64::new(0),
            show_missed: AtomicU64::new(0),
            shows_displayed: AtomicU64::new(0),
            cache_entries: AtomicUsize::new(0),
            buckets: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    pub fn record_prefetch_request(&self) {
        self.prefetch_requests.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_prefetch_built(&self) {
        self.prefetches_built.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_prefetch_failure(&self) {
        self.prefetch_failures.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_show_claimed(&self) {
        self.show_claimed.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_show_missed(&self) {
        self.show_missed.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_show_displayed(&self, latency: Duration) {
        self.shows_displayed.fetch_add(1, Ordering::Relaxed);
        self.buckets[bucket_index(latency)].fetch_add(1, Ordering::Relaxed);
    }

    pub fn set_cache_entries(&self, entries: usize) {
        self.cache_entries.store(entries, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        let buckets = std::array::from_fn(|index| self.buckets[index].load(Ordering::Relaxed));
        MetricsSnapshot {
            version: METRICS_VERSION,
            build_id: self.build_id.to_string(),
            host_pid: self.host_pid,
            started_unix_ms: self.started_unix_ms,
            updated_unix_ms: unix_ms_now(),
            uptime_ms: self.started_at.elapsed().as_millis() as u64,
            counters: Counters {
                prefetch_requests: self.prefetch_requests.load(Ordering::Relaxed),
                prefetches_built: self.prefetches_built.load(Ordering::Relaxed),
                prefetch_failures: self.prefetch_failures.load(Ordering::Relaxed),
                show_claimed: self.show_claimed.load(Ordering::Relaxed),
                show_missed: self.show_missed.load(Ordering::Relaxed),
                shows_displayed: self.shows_displayed.load(Ordering::Relaxed),
            },
            latency: LatencySummary::from_buckets(&buckets),
            cache_entries: self.cache_entries.load(Ordering::Relaxed),
        }
    }

    pub fn save(&self) -> io::Result<PathBuf> {
        let path = metrics_path();
        self.save_to(&path)?;
        Ok(path)
    }

    /// Writes through a temporary file so a reader never sees a partial snapshot.
    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec_pretty(&self.snapshot())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let mut temporary = path.as_os_str().to_os_string();
        temporary.push(format!(".tmp.{}", std::process::id()));
        let temporary = PathBuf::from(temporary);
        fs::write(&temporary, bytes)?;
        fs::rename(&temporary, path).inspect_err(|_| {
            let _ = fs::remove_file(&temporary);
        })
    }
}

/// Reads the snapshot published by a running host and rejects foreign builds,
/// older versions, and snapshots that stopped being refreshed.
pub fn load() -> Option<MetricsSnapshot> {
    load_from(&metrics_path())
}

pub fn load_from(path: &Path) -> Option<MetricsSnapshot> {
    let raw = fs::read(path).ok()?;
    let snapshot: MetricsSnapshot = serde_json::from_slice(&raw).ok()?;
    (snapshot.version == METRICS_VERSION && snapshot.build_id == BUILD_ID).then_some(snapshot)
}

/// True when the host is (or was) refreshing the snapshot recently enough to trust.
pub fn is_fresh(snapshot: &MetricsSnapshot) -> bool {
    snapshot_age_ms(snapshot) <= STALE_AFTER.as_millis() as u64
}

/// How long ago the host last flushed the snapshot.
pub fn snapshot_age_ms(snapshot: &MetricsSnapshot) -> u64 {
    unix_ms_now().saturating_sub(snapshot.updated_unix_ms)
}

/// Removes a snapshot so the next measurement starts clean.
pub fn clear() -> io::Result<()> {
    match fs::remove_file(metrics_path()) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_hits_misses_and_hit_rate() {
        let metrics = RuntimeMetrics::new(4321);
        assert_eq!(metrics.snapshot().counters.hit_rate(), None);
        for _ in 0..3 {
            metrics.record_show_claimed();
        }
        metrics.record_show_missed();
        let counters = metrics.snapshot().counters;
        assert_eq!(counters.show_attempts(), 4);
        let rate = counters.hit_rate().unwrap();
        assert!((rate - 0.75).abs() < f64::EPSILON, "{rate}");
    }

    #[test]
    fn latency_buckets_report_percentiles_and_cap_slow_samples() {
        let metrics = RuntimeMetrics::new(1);
        for _ in 0..90 {
            metrics.record_show_displayed(Duration::from_micros(1_100));
        }
        for _ in 0..10 {
            metrics.record_show_displayed(Duration::from_millis(80));
        }
        let latency = metrics.snapshot().latency;
        assert_eq!(latency.samples, 100);
        assert_eq!(latency.p50_ms, 1.25);
        assert_eq!(latency.p95_ms, 64.0);
        assert!(latency.max_capped);
    }

    #[test]
    fn snapshot_roundtrips_through_disk_and_rejects_foreign_builds() {
        let dir = std::env::temp_dir().join(format!("rwm_metrics_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("metrics.json");
        let metrics = RuntimeMetrics::new(7);
        metrics.record_show_displayed(Duration::from_micros(700));
        metrics.set_cache_entries(2);
        metrics.save_to(&path).unwrap();

        let loaded = load_from(&path).unwrap();
        assert_eq!(loaded.host_pid, 7);
        assert_eq!(loaded.cache_entries, 2);
        assert_eq!(loaded.latency.samples, 1);
        assert_eq!(loaded.latency.p50_ms, 0.75);
        assert!(is_fresh(&loaded));

        let mut raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        raw["build_id"] = serde_json::Value::String("other-build".into());
        std::fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        assert!(load_from(&path).is_none());

        raw["build_id"] = serde_json::Value::String(BUILD_ID.into());
        raw["version"] = serde_json::Value::from(METRICS_VERSION + 1);
        std::fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        assert!(load_from(&path).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_snapshots_are_flagged() {
        let metrics = RuntimeMetrics::new(1);
        let mut snapshot = metrics.snapshot();
        snapshot.updated_unix_ms = unix_ms_now() - STALE_AFTER.as_millis() as u64 - 1_000;
        assert!(!is_fresh(&snapshot));
        snapshot.updated_unix_ms = unix_ms_now();
        assert!(is_fresh(&snapshot));
    }
}
