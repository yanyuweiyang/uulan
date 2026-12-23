//! Frame-rate pacer anchored to capture timestamps (ported from `sqlpxc/airhand`'s `pace.rs`).
//!
//! Instead of scheduling `now + 1/fps` after each encode finishes (which accumulates encode
//! jitter until a full refresh is skipped), this maintains a timeline driven by capture
//! timestamps:
//! - Allows launching up to `period / 4` early so on-time refreshes never wait;
//! - Tracks slightly faster displays (e.g. 60.001 Hz / 119.99 Hz) by pulling the timeline
//!   forward by at most `period / 64` per frame;
//! - Restarts immediately after an idle pause without bursting caught-up frames.

use std::time::{Duration, Instant};

pub struct Pacer {
    period: Duration,
    next: Option<Instant>,
}

impl Pacer {
    pub fn new(fps: u32) -> Self {
        Self { period: period(fps), next: None }
    }

    pub fn set_fps(&mut self, fps: u32) {
        self.period = period(fps);
    }

    /// How long to wait from `now` before submitting the next picture.
    pub fn wait(&self, now: Instant) -> Duration {
        self.next
            .and_then(|next| next.checked_sub(self.period / 4))
            .map_or(Duration::ZERO, |earliest| earliest.saturating_duration_since(now))
    }

    /// Records that a picture captured at `stamp` was submitted.
    pub fn done(&mut self, stamp: Instant) {
        let base = match self.next {
            Some(next) => stamp.max(next.checked_sub(self.period / 64).unwrap_or(next)),
            None => stamp,
        };
        self.next = Some(base + self.period);
    }
}

fn period(fps: u32) -> Duration {
    Duration::from_secs(1) / fps.max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture(fps: u32, hz: f64, secs: u64) -> Vec<(u64, u64)> {
        let source = (1e9 / hz).round() as u64;
        let t0 = Instant::now();
        let at = |ns: u64| t0 + Duration::from_nanos(ns);
        let mut p = Pacer::new(fps);
        let start = 1_000_000_000;
        let mut now = start;
        let mut got: Vec<(u64, u64)> = Vec::new();
        while now < start + secs * 1_000_000_000 {
            now += p.wait(at(now)).as_nanos() as u64;
            let latest = now / source * source;
            let stamp = if got.last().is_none_or(|&(s, _)| latest > s) {
                latest
            } else {
                latest + source
            };
            now = now.max(stamp);
            got.push((stamp, now));
            p.done(at(stamp));
            now += 3_000_000;
        }
        got
    }

    #[test]
    fn matched_refresh_never_accumulates_delay() {
        for (fps, hz) in [(60, 60.0), (60, 59.94), (60, 60.001), (120, 120.0)] {
            let got = capture(fps, hz, 5);
            let source = (1e9 / hz).round() as u64;
            for w in got.windows(2).skip(1) {
                assert_eq!(w[1].0 - w[0].0, source, "{fps}/{hz}: skipped at {w:?}");
                assert_eq!(w[1].1, w[1].0, "{fps}/{hz}: delayed at {w:?}");
            }
        }
    }

    #[test]
    fn restarts_immediately_after_idle_pause() {
        let t0 = Instant::now();
        let mut p = Pacer::new(120);
        assert_eq!(p.wait(t0), Duration::ZERO);
        p.done(t0);
        assert!(p.wait(t0) > Duration::from_millis(4));
        let later = t0 + Duration::from_secs(5);
        assert_eq!(p.wait(later), Duration::ZERO);
        p.done(later);
        assert!(p.wait(later) > Duration::from_millis(4));
    }
}
