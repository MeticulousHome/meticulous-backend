//! Bounded, credential-free diagnostics for in-flight blocking work, slow
//! profile listings, and slow config saves.
//!
//! Emits nothing during normal operation. Warnings fire only when an in-flight
//! blocking worker stalls past a threshold, a `/profile/list` request is slow
//! or triggers synchronous `profile_order` repairs, or `ConfigStore::save()`
//! exceeds its latency threshold.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

/// Threshold after which an in-flight blocking worker is reported as stalled.
pub const STALL_THRESHOLD: Duration = Duration::from_secs(15);
/// Minimum interval between repeated stall warnings.
pub const STALL_LOG_COOLDOWN: Duration = Duration::from_secs(30);
/// Threshold for logging a slow `GET /api/v1/profile/list` response.
pub const SLOW_PROFILE_LIST_THRESHOLD: Duration = Duration::from_secs(1);
/// Minimum interval between repeated profile-list diagnostic warnings.
pub const PROFILE_LIST_LOG_COOLDOWN: Duration = Duration::from_secs(10);
/// Thresholds for logging a slow `ConfigStore::save()`.
pub const SLOW_CONFIG_SAVE_THRESHOLD: Duration = Duration::from_millis(500);
pub const SLOW_CONFIG_LOCK_THRESHOLD: Duration = Duration::from_millis(200);

/// Categories of tracked blocking work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockingKind {
    WifiConfig,
    ProfileLoad,
    Backlight,
}

impl BlockingKind {
    pub fn as_str(self) -> &'static str {
        match self {
            BlockingKind::WifiConfig => "wifi_config",
            BlockingKind::ProfileLoad => "profile_load",
            BlockingKind::Backlight => "backlight",
        }
    }
}

#[derive(Debug, Clone)]
struct InFlightJob {
    id: u64,
    kind: BlockingKind,
    submitted_at: Instant,
    started_at: Option<Instant>,
}

/// Point-in-time summary of tracked blocking jobs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockingSnapshot {
    pub total_in_flight: usize,
    pub queued: usize,
    pub running: usize,
    pub oldest_kind: Option<BlockingKind>,
    pub oldest_age_ms: u64,
    pub oldest_queue_ms: u64,
    pub wifi_active: usize,
    pub profile_load_active: usize,
    pub backlight_active: usize,
}

/// Tracks in-flight blocking tasks off `App` without global state.
#[derive(Default)]
pub struct BlockingDiagnostics {
    next_id: AtomicU64,
    jobs: Mutex<Vec<InFlightJob>>,
    last_stall_log: Mutex<Option<Instant>>,
    last_profile_list_log: Mutex<Option<Instant>>,
}

impl BlockingDiagnostics {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Register a job as submitted to `spawn_blocking`. Dropping the returned
    /// guard removes the entry even on cancellation or panic.
    pub fn submit(self: &Arc<Self>, kind: BlockingKind) -> BlockingJobGuard {
        self.submit_at(kind, Instant::now())
    }

    pub(crate) fn submit_at(
        self: &Arc<Self>,
        kind: BlockingKind,
        submitted_at: Instant,
    ) -> BlockingJobGuard {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.jobs.lock().push(InFlightJob {
            id,
            kind,
            submitted_at,
            started_at: None,
        });
        BlockingJobGuard {
            tracker: Arc::clone(self),
            id,
        }
    }

    fn mark_started_at(&self, id: u64, started_at: Instant) {
        if let Some(job) = self.jobs.lock().iter_mut().find(|j| j.id == id) {
            job.started_at = Some(started_at);
        }
    }

    fn finish(&self, id: u64) {
        let mut jobs = self.jobs.lock();
        if let Some(index) = jobs.iter().position(|j| j.id == id) {
            jobs.swap_remove(index);
        }
    }

    pub fn snapshot(&self) -> BlockingSnapshot {
        self.snapshot_at(Instant::now())
    }

    pub(crate) fn snapshot_at(&self, now: Instant) -> BlockingSnapshot {
        let jobs = self.jobs.lock();
        let mut queued = 0usize;
        let mut running = 0usize;
        let mut wifi_active = 0usize;
        let mut profile_load_active = 0usize;
        let mut backlight_active = 0usize;
        let mut oldest: Option<(BlockingKind, u64, u64)> = None;

        for job in jobs.iter() {
            match job.kind {
                BlockingKind::WifiConfig => wifi_active += 1,
                BlockingKind::ProfileLoad => profile_load_active += 1,
                BlockingKind::Backlight => backlight_active += 1,
            }
            let age_ms = now.saturating_duration_since(job.submitted_at).as_millis() as u64;
            let queue_ms = match job.started_at {
                Some(started) => {
                    running += 1;
                    started
                        .saturating_duration_since(job.submitted_at)
                        .as_millis() as u64
                }
                None => {
                    queued += 1;
                    age_ms
                }
            };
            if oldest.is_none_or(|(_, max_age, _)| age_ms > max_age) {
                oldest = Some((job.kind, age_ms, queue_ms));
            }
        }

        BlockingSnapshot {
            total_in_flight: jobs.len(),
            queued,
            running,
            oldest_kind: oldest.map(|(k, _, _)| k),
            oldest_age_ms: oldest.map_or(0, |(_, age, _)| age),
            oldest_queue_ms: oldest.map_or(0, |(_, _, q)| q),
            wifi_active,
            profile_load_active,
            backlight_active,
        }
    }

    /// Emit at most one redacted warning per `cooldown` when any tracked
    /// blocking job has stayed in flight for at least `threshold`.
    pub fn maybe_log_stalled(&self, now: Instant, threshold: Duration, cooldown: Duration) -> bool {
        let snapshot = self.snapshot_at(now);
        let threshold_ms = threshold.as_millis() as u64;
        if snapshot.total_in_flight == 0 || snapshot.oldest_age_ms < threshold_ms {
            return false;
        }
        {
            let mut last = self.last_stall_log.lock();
            if last.is_some_and(|prev| now.saturating_duration_since(prev) < cooldown) {
                return false;
            }
            *last = Some(now);
        }
        let kind = snapshot.oldest_kind.map_or("none", BlockingKind::as_str);
        tracing::warn!(
            "blocking_work stalled in_flight={} queued={} running={} oldest_kind={} \
             oldest_age_ms={} oldest_queue_ms={} wifi_active={} profile_load_active={} \
             backlight_active={}",
            snapshot.total_in_flight,
            snapshot.queued,
            snapshot.running,
            kind,
            snapshot.oldest_age_ms,
            snapshot.oldest_queue_ms,
            snapshot.wifi_active,
            snapshot.profile_load_active,
            snapshot.backlight_active,
        );
        true
    }

    /// Log a redacted summary when `GET /api/v1/profile/list` is slow or
    /// performs synchronous `profile_order` repairs.
    pub fn maybe_log_profile_list(
        &self,
        now: Instant,
        elapsed: Duration,
        full: bool,
        count: usize,
        bytes: usize,
        order_repairs: usize,
    ) -> bool {
        if elapsed < SLOW_PROFILE_LIST_THRESHOLD && order_repairs == 0 {
            return false;
        }
        {
            let mut last = self.last_profile_list_log.lock();
            if last
                .is_some_and(|prev| now.saturating_duration_since(prev) < PROFILE_LIST_LOG_COOLDOWN)
            {
                return false;
            }
            *last = Some(now);
        }
        let snapshot = self.snapshot_at(now);
        tracing::warn!(
            "profile_list diagnostic elapsed_ms={} full={} count={} bytes={} order_repairs={} \
             blocking_in_flight={} blocking_queued={}",
            elapsed.as_millis() as u64,
            full,
            count,
            bytes,
            order_repairs,
            snapshot.total_in_flight,
            snapshot.queued,
        );
        true
    }
}

/// RAII guard for one tracked blocking job.
pub struct BlockingJobGuard {
    tracker: Arc<BlockingDiagnostics>,
    id: u64,
}

impl BlockingJobGuard {
    /// Mark that the job entered `spawn_blocking`'s worker closure.
    pub fn mark_started(&self) {
        self.tracker.mark_started_at(self.id, Instant::now());
    }

    #[cfg(test)]
    fn mark_started_at(&self, started_at: Instant) {
        self.tracker.mark_started_at(self.id, started_at);
    }
}

impl Drop for BlockingJobGuard {
    fn drop(&mut self) {
        self.tracker.finish(self.id);
    }
}

/// Emit a redacted warning if a `ConfigStore::save()` exceeded latency bounds.
pub fn maybe_log_slow_config_save(
    lock_wait: Duration,
    write_dur: Duration,
    hooks_dur: Duration,
) -> bool {
    let total = lock_wait + write_dur + hooks_dur;
    if total < SLOW_CONFIG_SAVE_THRESHOLD && lock_wait < SLOW_CONFIG_LOCK_THRESHOLD {
        return false;
    }
    tracing::warn!(
        "config_save slow total_ms={} lock_wait_ms={} write_ms={} hooks_ms={}",
        total.as_millis() as u64,
        lock_wait.as_millis() as u64,
        write_dur.as_millis() as u64,
        hooks_dur.as_millis() as u64,
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Protects hung-worker visibility: a blocking task that never finishes
    /// must still be reported with its category, queue vs. running state, and
    /// age, and must rate-limit repeated warnings and clear when dropped.
    #[test]
    fn tracks_queued_running_and_stalled_jobs_and_clears_on_drop() {
        let diag = BlockingDiagnostics::new();
        let t0 = Instant::now();

        let wifi = diag.submit_at(BlockingKind::WifiConfig, t0);
        let load = diag.submit_at(BlockingKind::ProfileLoad, t0 + Duration::from_secs(2));
        let backlight = diag.submit_at(BlockingKind::Backlight, t0 + Duration::from_secs(3));
        wifi.mark_started_at(t0 + Duration::from_millis(250));

        let snap = diag.snapshot_at(t0 + Duration::from_secs(20));
        assert_eq!(snap.total_in_flight, 3);
        assert_eq!(snap.running, 1);
        assert_eq!(snap.queued, 2);
        assert_eq!(snap.oldest_kind, Some(BlockingKind::WifiConfig));
        assert_eq!(snap.oldest_age_ms, 20_000);
        assert_eq!(snap.oldest_queue_ms, 250);
        assert_eq!(snap.wifi_active, 1);
        assert_eq!(snap.profile_load_active, 1);
        assert_eq!(snap.backlight_active, 1);

        // Below threshold: silent.
        assert!(!diag.maybe_log_stalled(
            t0 + Duration::from_secs(5),
            STALL_THRESHOLD,
            STALL_LOG_COOLDOWN,
        ));
        // Past threshold: emits once, then rate-limits during cooldown.
        assert!(diag.maybe_log_stalled(
            t0 + Duration::from_secs(20),
            STALL_THRESHOLD,
            STALL_LOG_COOLDOWN,
        ));
        assert!(!diag.maybe_log_stalled(
            t0 + Duration::from_secs(30),
            STALL_THRESHOLD,
            STALL_LOG_COOLDOWN,
        ));
        assert!(diag.maybe_log_stalled(
            t0 + Duration::from_secs(55),
            STALL_THRESHOLD,
            STALL_LOG_COOLDOWN,
        ));

        drop(wifi);
        drop(load);
        drop(backlight);
        let empty = diag.snapshot_at(t0 + Duration::from_secs(60));
        assert_eq!(empty.total_in_flight, 0);
        assert_eq!(empty.oldest_kind, None);
        assert!(!diag.maybe_log_stalled(
            t0 + Duration::from_secs(90),
            STALL_THRESHOLD,
            STALL_LOG_COOLDOWN,
        ));
    }

    /// Protects profile-list and config-save slow diagnostics: fast healthy
    /// operations stay silent while slow responses or order repairs trigger
    /// rate-limited warnings.
    #[test]
    fn profile_list_and_config_save_diagnostics_gate_on_thresholds() {
        let diag = BlockingDiagnostics::new();
        let t0 = Instant::now();

        assert!(!diag.maybe_log_profile_list(t0, Duration::from_millis(50), true, 10, 4096, 0));
        assert!(diag.maybe_log_profile_list(t0, Duration::from_millis(50), true, 10, 4096, 2));
        // Cooldown suppresses immediate repeat.
        assert!(!diag.maybe_log_profile_list(
            t0 + Duration::from_secs(2),
            Duration::from_secs(2),
            true,
            10,
            4096,
            0,
        ));
        // Fires again after cooldown for a slow request without repairs.
        assert!(diag.maybe_log_profile_list(
            t0 + Duration::from_secs(15),
            Duration::from_secs(2),
            false,
            10,
            2048,
            0,
        ));

        assert!(!maybe_log_slow_config_save(
            Duration::from_millis(10),
            Duration::from_millis(20),
            Duration::from_millis(5),
        ));
        assert!(maybe_log_slow_config_save(
            Duration::from_millis(250),
            Duration::from_millis(10),
            Duration::from_millis(5),
        ));
        assert!(maybe_log_slow_config_save(
            Duration::from_millis(5),
            Duration::from_millis(450),
            Duration::from_millis(100),
        ));
    }
}
