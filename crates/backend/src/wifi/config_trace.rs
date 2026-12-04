//! Monotonic timing and a bounded log budget for correlated Wi-Fi config GETs.

use std::time::{Duration, Instant};

use super::WifiManager;

const ADMISSIONS_PER_MINUTE: usize = 30;
const WINDOW: Duration = Duration::from_secs(60);

impl WifiManager {
    pub(crate) fn admit_config_trace(&self) -> bool {
        let mut admissions = self.config_trace_admissions.lock();
        let now = Instant::now();
        while admissions
            .front()
            .is_some_and(|at| now.duration_since(*at) >= WINDOW)
        {
            admissions.pop_front();
        }
        if admissions.len() >= ADMISSIONS_PER_MINUTE {
            return false;
        }
        admissions.push_back(now);
        true
    }
}

#[derive(Default)]
pub(crate) struct ConfigTimings {
    pub settings: Option<Duration>,
    pub device: Option<Duration>,
    pub health: Option<Duration>,
    pub known: KnownWifiTimings,
}

#[derive(Default)]
pub(crate) struct KnownWifiTimings {
    pub migration: Option<Duration>,
    pub lists: usize,
    pub list_time: Duration,
    pub security_queries: usize,
    pub security_time: Duration,
    pub security_max: Duration,
}

pub(crate) fn measure<T>(duration: Option<&mut Option<Duration>>, work: impl FnOnce() -> T) -> T {
    let start = duration.as_ref().map(|_| Instant::now());
    let result = work();
    if let Some((duration, start)) = duration.zip(start) {
        *duration = Some(start.elapsed());
    }
    result
}
