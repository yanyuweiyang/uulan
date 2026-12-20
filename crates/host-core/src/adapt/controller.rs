//! Adjust bitrate to link capacity while keeping the negotiated frame rate.

use uulan_core::proto::{REASON_NETWORK, REASON_PROBE, REASON_ROLLBACK};

/// Aggregated 1-second metrics.
#[derive(Clone, Copy, Debug, Default)]
pub struct OneSecMetrics {
    // Host side (always available).
    pub cap_frames: u32,
    pub enc_frames: u32,
    pub enc_superseded: u32,
    pub enc_queue_p95_us: u64,
    pub encode_p95_us: u64,
    pub send_queue_p95_us: u64,
    pub send_errors: u32,

    // Viewer side (valid only when `client_fresh`).
    pub client_fresh: bool,
    pub rtt_min_us: u64,
    pub rtt_p95_us: u64,
    pub queue_p95_us: u64,
    pub decode_p95_us: u64,
    pub drops_net: u32,
    pub drops_decode: u32,
    pub pkts_expected: u32,
    pub pkts_missing_orig: u32,
    pub pkts_expected_big: u32,
    pub pkts_missing_big: u32,
    pub decode_queue_max: u16,
    /// The pace controller can't slow the send rate any further, so viewer loss now means the
    /// bitrate itself is too high for the link.
    pub pace_at_floor: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateChange {
    pub old_fps: u32,
    pub old_kbps: u32,
    pub new_fps: u32,
    pub new_kbps: u32,
    pub net_cap_kbps: u32,
    pub reason: u8,
    pub revision: u32,
}

#[derive(Clone, Copy, Debug)]
struct Probe {
    pre_net_cap: u32,
    remaining: i32,
}

/// Queueing delay above the base RTT that a link only has when it can't carry the bitrate.
const LONG_QUEUE_US: u64 = 40_000;
/// Loss that means a queue of any length is overflowing.
const OVERFLOW_LOSS: f64 = 0.2;
/// A cut takes two reports to show up (a little less: they don't come exactly 500 ms apart).
const FAST_CUT_HOLD_US: u64 = 900_000;

#[derive(Debug)]
pub struct AdaptiveController {
    ceiling_kbps: u32,
    wan_mode: bool,
    floor_kbps: u32,
    starved_kbps: u32,

    fps: u32,
    kbps: u32,
    revision: u32,

    baseline_rtt_us: u64,
    /// Queueing delay in the viewer's last report.
    last_queue_us: u64,
    fast_hold_until_us: u64,
    bad_net: u32,
    clean: u32,

    settle_until_us: u64,
    increase_hold_until_us: u64,

    probe: Option<Probe>,
    bitrate_backoff_s: u64,
    bitrate_suppress_until_us: u64,
    last_net_bad: bool,
    initial_kbps: u32,
    start_net_cap_kbps: u32,
    net_clean_secs: u32,
}

impl AdaptiveController {
    /// The session's negotiated targets already include the host's limits.
    pub fn new(width: u32, height: u32, negotiated_fps: u32, negotiated_kbps: u32, now_us: u64, wan_mode: bool) -> Self {
        let fps = negotiated_fps.max(10);
        let ceiling_kbps = negotiated_kbps.max(2_000);
        let is_4k = width as u64 * height as u64 > 2560 * 1600;
        let floor_kbps = if wan_mode {
            ceiling_kbps.min(2_000)
        } else if is_4k && ceiling_kbps >= 8_000 {
            8_000
        } else {
            ceiling_kbps.min(2_000)
        };

        // WAN starts conservatively and probes up to the negotiated ceiling.
        let kbps = if wan_mode { ceiling_kbps.min(10_000) } else { ceiling_kbps };
        AdaptiveController {
            ceiling_kbps,
            wan_mode,
            floor_kbps,
            starved_kbps: (width as u64 * height as u64 * 3 / 2000) as u32,
            fps,
            kbps,
            revision: 1,
            baseline_rtt_us: 0,
            last_queue_us: 0,
            fast_hold_until_us: 0,
            bad_net: 0,
            clean: 0,
            // Hardware encoders take a second or two to clock up after a cold start: the first
            // seconds would otherwise read as encode-bound.
            settle_until_us: now_us + 4_000_000,
            increase_hold_until_us: now_us + 8_000_000,
            probe: None,
            bitrate_backoff_s: 30,
            bitrate_suppress_until_us: 0,
            last_net_bad: false,
            initial_kbps: kbps,
            start_net_cap_kbps: kbps,
            net_clean_secs: 0,
        }
    }

    pub(super) fn is_wan(&self) -> bool {
        self.wan_mode
    }

    pub(super) fn switch_path(&mut self, direct: bool, now_us: u64) -> Option<RateChange> {
        self.reset_streaks();
        self.baseline_rtt_us = 0;
        self.last_queue_us = 0;
        self.last_net_bad = false;
        self.probe = None;
        self.fast_hold_until_us = 0;
        self.net_clean_secs = 0;
        self.bitrate_backoff_s = 30;
        self.bitrate_suppress_until_us = 0;
        let cap = if direct { self.ceiling_kbps } else { self.start_net_cap_kbps };
        self.apply(cap, REASON_NETWORK, now_us, false)
    }

    pub fn fps(&self) -> u32 {
        self.fps
    }
    pub fn kbps(&self) -> u32 {
        self.kbps
    }
    pub fn revision(&self) -> u32 {
        self.revision
    }
    pub fn net_cap_kbps(&self) -> u32 {
        self.kbps
    }
    /// Bitrate the session started with (the resolution step-down compares against it).
    pub fn initial_kbps(&self) -> u32 {
        self.initial_kbps
    }
    /// Below this a picture of the session's size gets too few bits, and a smaller one looks better:
    /// 12 Mbit/s at 4K, 5.5 at 1440p, 3 at 1080p.
    pub fn starved_kbps(&self) -> u32 {
        self.starved_kbps
    }
    /// The last evaluated window looked network-congested (loss or queueing delay).
    pub fn last_net_bad(&self) -> bool {
        self.last_net_bad
    }

    /// One viewer report (every ~500 ms), before the window it belongs to is evaluated. A queue
    /// that is long or overflowing holds the picture back by its whole length, and loses
    /// keyframes once it is full: the bitrate is cut at once, also during a settle time, and again
    /// every second until the queue drains.
    pub fn on_report(&mut self, rtt_min_us: u64, expected: u32, missing: u32, now_us: u64) -> Option<RateChange> {
        if rtt_min_us > 0 && (self.baseline_rtt_us == 0 || rtt_min_us < self.baseline_rtt_us) {
            self.baseline_rtt_us = rtt_min_us;
        }
        let base = self.baseline_rtt_us;
        if base == 0 {
            return None;
        }
        let loss = if expected >= 200 { missing.min(expected) as f64 / expected as f64 } else { 0.0 };
        // No round trip at all in the report: the pings were lost with the video.
        let queue = if rtt_min_us > 0 { rtt_min_us.saturating_sub(base) } else { self.last_queue_us };
        let last = std::mem::replace(&mut self.last_queue_us, queue);
        let overflowing = loss > OVERFLOW_LOSS && (rtt_min_us == 0 || queue > base.max(10_000));
        let long = rtt_min_us > 0 && queue > base.max(LONG_QUEUE_US);
        if !long && !overflowing {
            return None;
        }
        self.net_clean_secs = 0;
        // Shrinking already: the last cut was enough, the rest only has to drain. A few ms less
        // is no sign of that in a short queue.
        let draining = last.saturating_sub(queue) > (last * 15 / 100).max(10_000);
        if now_us < self.fast_hold_until_us || draining {
            return None;
        }
        self.fast_hold_until_us = now_us + FAST_CUT_HOLD_US;
        if let Some(p) = self.probe.take() {
            return self.rollback(p, now_us);
        }
        let cap = self.kbps * 70 / 100;
        self.reset_streaks();
        self.apply(cap, REASON_NETWORK, now_us, false)
    }

    /// Evaluates one 1-second window and reports bitrate changes.
    pub fn tick(&mut self, m: &OneSecMetrics, now_us: u64) -> Option<RateChange> {
        if m.client_fresh && m.rtt_min_us > 0 {
            if self.baseline_rtt_us == 0 || m.rtt_min_us < self.baseline_rtt_us {
                self.baseline_rtt_us = m.rtt_min_us;
            } else {
                // Slow upward drift tracking (5 %).
                self.baseline_rtt_us = (self.baseline_rtt_us * 19 + m.rtt_min_us) / 20;
            }
        }
        let base = self.baseline_rtt_us;
        let active = m.enc_frames >= 10;
        let frame_us = 1_000_000 / self.fps.max(1) as u64;
        let loss_rate = if m.pkts_expected > 0 { m.pkts_missing_orig as f64 / m.pkts_expected as f64 } else { 0.0 };

        // 1. Network-bound: the local send queue and send errors always; viewer loss when fresh.
        let local_net_bad = m.send_queue_p95_us > 5_000 || m.send_errors >= 3;
        let rtt_threshold = base + (base / 2).max(2_000);
        // Viewer loss cuts the bitrate only once pacing is at its floor: until then the pace
        // controller handles it (bursts, not the average rate, are what a slow hop drops).
        let loss_bad = m.client_fresh
            && m.pace_at_floor
            && ((m.pkts_expected >= 200 && loss_rate > 0.01 && m.rtt_p95_us > rtt_threshold) || m.drops_net > 0);
        // Delay-based (Wi-Fi): access-point queues fill long before packets drop. A standing
        // queue raises every round trip of the window, so judge by the smallest one (the viewer
        // pings every 50 ms). A radio that leaves the channel now and then (AWDL, power save)
        // raises only some: their p95 jumps while the minimum stays low.
        let queue_us = m.rtt_min_us.saturating_sub(base);
        let delay_bad =
            m.client_fresh && m.rtt_min_us > 0 && base > 0 && if self.wan_mode {
                queue_us > (base * 3 / 4).max(30_000)
            } else {
                queue_us > base.max(10_000) || m.rtt_min_us > 25_000
            };
        let client_net_bad = loss_bad || delay_bad;
        self.last_net_bad = client_net_bad || local_net_bad;
        let net_bad = local_net_bad || client_net_bad;
        if net_bad || (m.client_fresh && loss_rate >= 0.01) {
            self.net_clean_secs = 0;
        } else if m.client_fresh {
            self.net_clean_secs += 1;
        }

        // 2. Encode-bound: genuine drops (> 5 % and at least 4 frames superseded), or a sustained
        // queue stall together with deep in-flight residence (two frames in flight read as ~2x the
        // interval normally).
        let superseded = if m.cap_frames >= 10 { m.enc_superseded as f64 / m.cap_frames as f64 } else { 0.0 };
        let drop_bad = m.enc_superseded >= 4 && superseded > 0.05;
        let enc_bad = drop_bad
            || (m.enc_queue_p95_us > frame_us.max(10_000) && m.encode_p95_us > frame_us * 180 / 100);

        // 3. Decode-bound (viewer side, only when fresh).
        let dec_bad = m.client_fresh
            && ((m.queue_p95_us > frame_us * 50 / 100 && m.decode_p95_us > frame_us * 80 / 100)
                || (m.drops_decode > 0 && (m.decode_p95_us > frame_us * 65 / 100 || m.decode_queue_max > 3)));

        // An active probe is observed for 3 s.
        if let Some(mut p) = self.probe {
            if !m.client_fresh {
                self.probe = None;
                return self.rollback(p, now_us);
            }
            if !active {
                return None;
            }
            if net_bad || enc_bad || dec_bad {
                self.probe = None;
                return self.rollback(p, now_us);
            }
            p.remaining -= 1;
            if p.remaining <= 0 {
                self.bitrate_backoff_s = 30;
                self.probe = None;
                self.increase_hold_until_us = now_us + 8_000_000;
                self.clean = 0;
            } else {
                self.probe = Some(p);
            }
            return None;
        }

        // Nothing changed since the start: that settle time is for the encoder's clock, the link is
        // judged even so (a session that asks for more than it carries would wait 4 s congested).
        let starting = self.revision == 1;
        if now_us < self.settle_until_us && !(starting && net_bad) {
            self.reset_streaks();
            return None;
        }

        // After a network cut, once the link has been clean for 10 s go back toward the starting
        // cap, busy or not: probes need a busy window, which a desktop seldom has. Each step is
        // watched as a probe, though: where the link can't carry it (the session asked for more
        // than it has), it goes back at the first bad window and is tried again only after a
        // backoff, instead of a congested second or two every 13 s.
        if self.kbps < self.start_net_cap_kbps
            && self.net_clean_secs >= 10
            && now_us >= self.increase_hold_until_us
            && now_us >= self.bitrate_suppress_until_us
        {
            self.net_clean_secs = 0;
            self.reset_streaks();
            let cap = self.start_net_cap_kbps.min((self.kbps + 2_000).max(self.kbps * 125 / 100));
            self.probe = Some(Probe { pre_net_cap: self.kbps, remaining: 3 });
            return self.apply(cap, REASON_PROBE, now_us, true);
        }

        if !active {
            return None;
        }

        self.bad_net = if net_bad { self.bad_net + 1 } else { 0 };
        // Priority 1: network-bound cuts the bitrate 20 %.
        if self.bad_net >= 2 {
            let cap = (self.kbps * 80 / 100).max(self.floor_kbps);
            self.reset_streaks();
            if cap < self.kbps {
                return self.apply(cap, REASON_NETWORK, now_us, false);
            }
            return None;
        }

        // Recovery needs fresh telemetry and an expired hold-down.
        if !m.client_fresh || now_us < self.increase_hold_until_us {
            self.clean = 0;
            return None;
        }

        let full_busy = m.enc_frames as f64 >= self.fps as f64 * 0.75;
        let healthy = !net_bad
            && !enc_bad
            && !dec_bad
            && m.enc_queue_p95_us < 7_000
            && superseded < 0.01
            && m.decode_p95_us < frame_us * 70 / 100
            && m.queue_p95_us < frame_us * 25 / 100
            && m.drops_net == 0
            && m.drops_decode == 0
            && loss_rate < 0.002;
        if !healthy {
            self.clean = 0;
            return None;
        }
        if full_busy {
            self.clean += 1;
        } else if m.cap_frames > 0 && m.enc_frames * 20 < m.cap_frames * 19 {
            self.clean = 0;
        }
        if self.clean < 6 {
            return None;
        }

        if full_busy && self.kbps < self.ceiling_kbps && now_us >= self.bitrate_suppress_until_us {
            // A clean WAN starts far below its negotiated ceiling. Keep steps
            // bounded and under the existing probe/rollback observation window.
            let step = if self.wan_mode {
                (self.kbps / 5).clamp(500, 5_000)
            } else {
                (self.kbps / 20).clamp(500, 5_000)
            };
            let cand_cap = self.ceiling_kbps.min(self.kbps + step);
            self.probe = Some(Probe { pre_net_cap: self.kbps, remaining: 3 });
            self.clean = 0;
            return self.apply(cand_cap, REASON_PROBE, now_us, true);
        }
        None
    }

    fn reset_streaks(&mut self) {
        self.bad_net = 0;
        self.clean = 0;
    }

    fn rollback(&mut self, p: Probe, now_us: u64) -> Option<RateChange> {
        self.bitrate_suppress_until_us = now_us + self.bitrate_backoff_s * 1_000_000;
        self.bitrate_backoff_s = (self.bitrate_backoff_s * 2).min(120);
        self.reset_streaks();
        self.apply(p.pre_net_cap, REASON_ROLLBACK, now_us, false)
    }

    fn apply(&mut self, net_cap: u32, reason: u8, now_us: u64, probe: bool) -> Option<RateChange> {
        let old_kbps = self.kbps;
        let kbps = net_cap.clamp(self.floor_kbps, self.ceiling_kbps);
        self.kbps = kbps;
        if !probe {
            self.settle_until_us = now_us + 2_000_000;
            self.increase_hold_until_us = now_us + 8_000_000;
        }
        if kbps == old_kbps {
            return None;
        }
        self.revision = self.revision.wrapping_add(1);
        Some(RateChange { old_fps: self.fps, old_kbps, new_fps: self.fps, new_kbps: kbps, net_cap_kbps: kbps, reason, revision: self.revision })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn busy(fps: u32) -> OneSecMetrics {
        OneSecMetrics {
            cap_frames: fps,
            enc_frames: fps,
            client_fresh: true,
            rtt_min_us: 2_000,
            rtt_p95_us: 3_000,
            encode_p95_us: 3_000,
            pkts_expected: 5_000,
            ..Default::default()
        }
    }

    #[test]
    fn negotiated_targets_at_start() {
        let c = AdaptiveController::new(2560, 1440, 120, 200_000, 0, false);
        assert_eq!((c.fps(), c.kbps()), (120, 200_000));
        let c = AdaptiveController::new(3840, 2160, 75, 400_000, 0, false);
        assert_eq!(c.fps(), 75);
        assert_eq!(c.kbps(), 400_000); // 4K starts at what was asked for, too
        assert_eq!(c.floor_kbps, 8_000);
    }

    #[test]
    fn healthy_wan_probes_bitrate_at_fixed_fps() {
        let mut c = AdaptiveController::new(2560, 1440, 120, 50_000, 0, true);
        let mut first = None;
        for sec in 2..120 {
            let mut m = busy(c.fps());
            m.rtt_min_us = 91_000;
            m.rtt_p95_us = 95_000;
            if let Some(r) = c.tick(&m, sec * 1_000_000) {
                first.get_or_insert(r);
            }
            if c.kbps() > 10_000 { break; }
        }
        let first = first.expect("probe");
        assert_eq!((first.new_fps, first.new_kbps), (120, 12_000));
        assert_eq!((c.fps(), c.kbps()), (120, 12_000));
    }

    #[test]
    fn wan_baseline_and_queue_growth() {
        let high_fps = AdaptiveController::new(2560, 1440, 144, 100_000, 0, true);
        assert_eq!((high_fps.fps(), high_fps.kbps()), (144, 10_000));

        let mut c = AdaptiveController::new(3840, 2160, 60, 100_000, 0, true);
        assert_eq!((c.floor_kbps, c.kbps(), c.ceiling_kbps), (2_000, 10_000, 100_000));
        let mut m = busy(60);
        m.rtt_min_us = 60_000;
        m.rtt_p95_us = 60_000;
        for t in 5..8 {
            c.tick(&m, t * 1_000_000);
            assert!(!c.last_net_bad());
            assert!(c.kbps() >= 10_000);
        }
        m.rtt_min_us = 120_000;
        m.rtt_p95_us = 120_000;
        c.tick(&m, 8_000_000);
        c.tick(&m, 9_000_000);
        assert!(c.last_net_bad());
    }

    #[test]
    fn standing_queue_cuts_bitrate_after_two_windows() {
        let mut c = AdaptiveController::new(1920, 1080, 60, 100_000, 0, false);
        let mut t = 5_000_000;
        assert_eq!(c.tick(&busy(60), t), None); // baseline 2 ms
        let mut q = busy(60);
        q.rtt_min_us = 30_000;
        t += 1_000_000;
        assert_eq!(c.tick(&q, t), None);
        t += 1_000_000;
        let r = c.tick(&q, t).unwrap();
        assert_eq!((r.reason, r.new_kbps), (REASON_NETWORK, 80_000));
        assert!(c.last_net_bad());
    }

    #[test]
    fn a_long_queue_is_cut_at_once_until_it_drains() {
        let mut c = AdaptiveController::new(1920, 1080, 60, 100_000, 0, false);
        let mut t = 0;
        let mut report = |c: &mut AdaptiveController, rtt_us, missing| {
            t += 500_000;
            c.on_report(rtt_us, 5_000, missing, t).map(|r| (r.reason, r.new_kbps))
        };
        // Within the 4 s the encoder gets to settle.
        assert_eq!(report(&mut c, 2_000, 0), None);
        assert_eq!(report(&mut c, 60_000, 0), Some((REASON_NETWORK, 70_000)));
        // The cut has to show up first.
        assert_eq!(report(&mut c, 200_000, 2_000), None);
        assert_eq!(report(&mut c, 200_000, 2_000), Some((REASON_NETWORK, 49_000)));
        // Draining: enough.
        assert_eq!(report(&mut c, 160_000, 0), None);
        assert_eq!(report(&mut c, 110_000, 0), None);
        assert_eq!(report(&mut c, 60_000, 0), None);
        assert_eq!(report(&mut c, 2_000, 0), None);
        assert_eq!(c.kbps(), 49_000);
    }

    #[test]
    fn a_short_queue_is_cut_at_once_only_when_it_overflows() {
        let mut c = AdaptiveController::new(1920, 1080, 60, 100_000, 0, false);
        assert_eq!(c.on_report(2_000, 5_000, 0, 500_000), None);
        // 15 ms of queue: left to the 1 s windows.
        assert_eq!(c.on_report(17_000, 5_000, 0, 1_000_000), None);
        // Loss without a queue (Wi-Fi bursts): not the bitrate.
        assert_eq!(c.on_report(2_000, 5_000, 2_000, 1_500_000), None);
        assert_eq!(c.on_report(17_000, 5_000, 2_000, 2_000_000).unwrap().new_kbps, 70_000);
        // Still overflowing: a few ms less are no draining queue.
        assert_eq!(c.on_report(17_000, 5_000, 2_000, 2_500_000), None);
        assert_eq!(c.on_report(13_000, 5_000, 2_000, 2_990_000).unwrap().new_kbps, 49_000);
    }

    #[test]
    fn encoder_and_decoder_pressure_keep_negotiated_fps() {
        for wan in [false, true] {
            let mut c = AdaptiveController::new(1920, 1080, 144, 100_000, 0, wan);
            let mut slow_encode = busy(144);
            slow_encode.enc_frames = 70;
            slow_encode.enc_superseded = 74;
            let mut slow_decode = busy(144);
            slow_decode.drops_decode = 25;
            slow_decode.decode_queue_max = 15;
            for (i, m) in [slow_encode, slow_decode].iter().enumerate() {
                for sec in 0..10 {
                    c.tick(m, (5 + 10 * i as u64 + sec) * 1_000_000);
                    assert_eq!(c.fps(), 144);
                }
            }
        }
    }

    #[test]
    fn probe_rolls_back_with_backoff() {
        // Below its ceiling (80 of 400 Mbit/s), not to go back to it: a clean busy link probes upward.
        let mut c = AdaptiveController::new(3840, 2160, 60, 400_000, 0, false);
        (c.start_net_cap_kbps, c.kbps) = (80_000, 80_000);
        let mut t = 5_000_000;
        let mut probe = None;
        for _ in 0..30 {
            t += 1_000_000;
            if let Some(r) = c.tick(&busy(60), t) {
                probe = Some(r);
                break;
            }
        }
        let p = probe.expect("a probe");
        assert_eq!((p.reason, p.old_kbps, p.new_kbps), (REASON_PROBE, 80_000, 84_000));
        let mut q = busy(60);
        q.rtt_min_us = 30_000;
        t += 1_000_000;
        let r = c.tick(&q, t).unwrap();
        assert_eq!((r.reason, r.new_kbps), (REASON_ROLLBACK, 80_000));
        assert_eq!(c.bitrate_backoff_s, 60);
    }

    #[test]
    fn recovers_toward_start_when_idle_and_clean() {
        let mut c = AdaptiveController::new(1920, 1080, 60, 100_000, 0, false);
        let mut t = 5_000_000;
        let mut q = busy(60);
        c.tick(&busy(60), t);
        q.rtt_min_us = 30_000;
        for _ in 0..2 {
            t += 1_000_000;
            c.tick(&q, t);
        }
        assert_eq!(c.net_cap_kbps(), 80_000);
        let idle = OneSecMetrics { client_fresh: true, rtt_min_us: 2_000, ..Default::default() };
        let mut up = None;
        for _ in 0..20 {
            t += 1_000_000;
            if let Some(r) = c.tick(&idle, t) {
                up = Some(r);
                break;
            }
        }
        assert_eq!(up.unwrap().new_kbps, 100_000);
    }

    #[test]
    fn a_recovery_step_the_link_cant_carry_goes_back_at_once_and_waits() {
        let mut c = AdaptiveController::new(1920, 1080, 60, 100_000, 0, false);
        let mut t = 5_000_000;
        c.tick(&busy(60), t);
        let mut q = busy(60);
        q.rtt_min_us = 30_000;
        for _ in 0..2 {
            t += 1_000_000;
            c.tick(&q, t);
        }
        assert_eq!(c.net_cap_kbps(), 80_000);
        // Clean for 10 s: a step back up...
        let mut up = None;
        for _ in 0..20 {
            t += 1_000_000;
            if let Some(r) = c.tick(&busy(60), t) {
                up = Some(r);
                break;
            }
        }
        assert_eq!(up.unwrap().new_kbps, 100_000);
        // ...the link doesn't carry: back at the first congested second, not after two.
        t += 1_000_000;
        let r = c.tick(&q, t).unwrap();
        assert_eq!((r.reason, r.new_kbps), (REASON_ROLLBACK, 80_000));
        // And not tried again for 30 s.
        let mut again = None;
        for i in 0..60 {
            t += 1_000_000;
            if let Some(r) = c.tick(&busy(60), t) {
                again = again.or(Some((i, r.new_kbps)));
            }
        }
        let (i, kbps) = again.unwrap();
        assert!(i >= 29, "after {i} s");
        assert_eq!(kbps, 100_000);
    }

    #[test]
    fn a_start_the_link_doesnt_carry_is_cut_while_the_encoder_settles() {
        let mut c = AdaptiveController::new(3840, 2160, 144, 179_000, 0, false);
        let mut q = busy(144);
        c.tick(&q, 1_000_000); // baseline 2 ms
        q.rtt_min_us = 30_000;
        assert_eq!(c.tick(&q, 2_000_000), None);
        let r = c.tick(&q, 3_000_000).unwrap();
        assert_eq!((r.reason, r.new_kbps), (REASON_NETWORK, 143_200));
        // The encoder is still given its time.
        let mut e = busy(144);
        e.enc_frames = 70;
        e.enc_superseded = 74;
        let mut c = AdaptiveController::new(3840, 2160, 144, 179_000, 0, false);
        for s in 1..4 {
            assert_eq!(c.tick(&e, s * 1_000_000), None);
        }
    }
}
