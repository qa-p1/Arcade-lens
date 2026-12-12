//! Instant surfaces (PERF-3): the time from the capture shortcut (or the tray's capture) to the capture overlay's
//! first painted frame, reported as `status.firstFrameMs = {last, p95, samples}` in Link's `app.status` and in
//! `--status`.
//!
//! The background instance starts the clock when it opens a capture ([`requested`]); the capture process, a separate
//! window process, tells it over IPC once its first frame is on screen ([`FIRST_FRAME_COMMAND`]), and the background
//! instance records the time between the two ([`painted`]). Only the background instance's own captures count: a
//! capture another app asked for over Link has no shortcut behind it.
//!
//! `FirstFrameStats` mirrors `arcade_link::perf::FirstFrameStats` (Link 1.3.5): same window, same nearest-rank 95th
//! percentile, same JSON. Lens moves to Link's type when its Link pin moves past 1.3.5.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// PERF-3's budget, at the 95th percentile.
#[allow(dead_code)]
pub const FIRST_FRAME_BUDGET_MS: u32 = 100;
/// How many recent shows the percentile covers.
pub const FIRST_FRAME_WINDOW: usize = 20;
/// The IPC line a capture process sends to the background instance once its first frame is painted.
pub const FIRST_FRAME_COMMAND: &str = "first-frame";
/// A capture that took longer than this to paint failed or was abandoned; its report is not a sample.
const STALE: Duration = Duration::from_secs(10);

/// The last [`FIRST_FRAME_WINDOW`] shortcut-to-first-frame times, in milliseconds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FirstFrameStats {
    samples: VecDeque<u32>,
}

impl FirstFrameStats {
    pub const fn new() -> FirstFrameStats {
        FirstFrameStats { samples: VecDeque::new() }
    }

    /// Adds one show's time, dropping the oldest beyond the window.
    pub fn record(&mut self, ms: u32) {
        if self.samples.len() == FIRST_FRAME_WINDOW {
            self.samples.pop_front();
        }
        self.samples.push_back(ms);
    }

    /// Adds `d`, rounded up to whole milliseconds.
    pub fn record_duration(&mut self, d: Duration) -> u32 {
        let ms = d.as_micros().div_ceil(1000).min(u32::MAX as u128) as u32;
        self.record(ms);
        ms
    }

    pub fn last(&self) -> Option<u32> {
        self.samples.back().copied()
    }

    /// The 95th percentile (nearest rank: the `ceil(0.95 n)`-th smallest) of the samples kept.
    pub fn p95(&self) -> Option<u32> {
        if self.samples.is_empty() {
            return None;
        }
        let mut sorted: Vec<u32> = self.samples.iter().copied().collect();
        sorted.sort_unstable();
        let rank = (sorted.len() * 95).div_ceil(100).max(1);
        Some(sorted[rank - 1])
    }

    pub fn samples(&self) -> usize {
        self.samples.len()
    }

    /// `{"last": ms, "p95": ms, "samples": n}`; `last` and `p95` are null before the first show.
    pub fn to_json(&self) -> Value {
        json!({"last": self.last(), "p95": self.p95(), "samples": self.samples()})
    }
}

/// The open clock and the samples, in the background instance.
struct Clock {
    pending: Option<Instant>,
    stats: FirstFrameStats,
}

static CLOCK: Mutex<Clock> = Mutex::new(Clock { pending: None, stats: FirstFrameStats::new() });

fn clock() -> std::sync::MutexGuard<'static, Clock> {
    CLOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// The shortcut or the tray asked for a capture: start the clock.
pub fn requested() {
    clock().pending = Some(Instant::now());
}

/// A capture process painted its first frame: record the time since [`requested`]. Returns the sample, or `None`
/// when no capture of ours was waiting for one (a Link capture) or it was too old to be this capture's.
pub fn painted() -> Option<u32> {
    painted_at(Instant::now())
}

fn painted_at(now: Instant) -> Option<u32> {
    let mut c = clock();
    let since = c.pending.take()?;
    let d = now.checked_duration_since(since)?;
    if d > STALE {
        return None;
    }
    Some(c.stats.record_duration(d))
}

/// `status.firstFrameMs`.
pub fn json() -> Value {
    clock().stats.to_json()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_stats_report_nulls() {
        assert_eq!(FirstFrameStats::new().to_json(), json!({"last": null, "p95": null, "samples": 0}));
    }

    #[test]
    fn p95_is_the_nearest_rank_over_the_last_twenty() {
        let mut s = FirstFrameStats::new();
        for ms in 1..=25 {
            s.record(ms);
        }
        // 6..=25 are kept; ceil(0.95 * 20) = 19th smallest = 24.
        assert_eq!(s.samples(), FIRST_FRAME_WINDOW);
        assert_eq!(s.last(), Some(25));
        assert_eq!(s.p95(), Some(24));
        let mut one = FirstFrameStats::new();
        one.record(42);
        assert_eq!(one.p95(), Some(42));
    }

    #[test]
    fn durations_round_up_to_whole_milliseconds() {
        let mut s = FirstFrameStats::new();
        assert_eq!(s.record_duration(Duration::from_micros(80_001)), 81);
        assert_eq!(s.record_duration(Duration::from_millis(80)), 80);
    }

    /// One test drives the process-wide clock, so the steps can't race each other.
    #[test]
    fn the_clock_counts_only_our_own_recent_captures() {
        // No capture asked for: a Link capture's first frame is not a sample.
        clock().pending = None;
        assert_eq!(painted(), None);
        // A capture that never painted doesn't turn into a later capture's sample.
        let start = Instant::now();
        clock().pending = Some(start);
        assert_eq!(painted_at(start + STALE + Duration::from_millis(1)), None);
        assert_eq!(painted(), None, "the stale clock was consumed");
        // The normal case: one sample, then the clock is closed.
        let before = clock().stats.samples();
        clock().pending = Some(start);
        assert_eq!(painted_at(start + Duration::from_millis(37)), Some(37));
        assert_eq!(painted(), None);
        let j = json();
        assert_eq!(j["last"], json!(37));
        assert_eq!(j["samples"].as_u64(), Some((before + 1).min(FIRST_FRAME_WINDOW) as u64));
    }
}
