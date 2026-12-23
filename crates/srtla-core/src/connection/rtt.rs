use srtla_protocol::Keepalive;
use tracing::debug;

use crate::ewma::Ewma;
use crate::kalman::{KalmanConfig, KalmanFilter};
use crate::windowed_min::WindowedMin;

/// Span of the fast minimum-RTT window: the recent propagation floor.
const FAST_WINDOW_MS: u64 = 3_000;
/// Span of the slow minimum-RTT window: the long-term floor. Long enough that
/// a link carrying a standing queue still remembers the floor it had before
/// the queue built, which is what the BDP in-flight cap is sized from.
const SLOW_WINDOW_MS: u64 = 30_000;

/// Upper bound on a round trip we are willing to believe. Anything longer is
/// a clock jump or a packet-log entry that outlived its send, not a path
/// measurement, and folding it in would poison the estimator for minutes.
const MAX_PLAUSIBLE_RTT_MS: u64 = 10_000;

/// EWMA weight for the mean-absolute-successive-difference (MASD) of
/// RTT. MASD is the average step size between consecutive samples; it
/// measures jitter without being fooled by a slow standing-queue ramp
/// (a steady climb has small successive steps). A small alpha averages
/// over roughly the fast window.
const RTT_MASD_ALPHA: f64 = 0.1;

/// Queue-building trips when the delay gradient (recent floor lifted
/// above the long-term floor) exceeds this many MASD units. A genuine
/// standing queue lifts the short-window minimum while MASD stays low,
/// so the ratio crosses; pure jitter lifts MASD in step with any
/// gradient, so it does not.
const GRAD_TRIP_SIGMA: f64 = 3.0;

/// Floor on the queue-building trip threshold as a fraction of the
/// link's own minimum RTT, so a near-zero MASD on a very clean link
/// still needs a meaningful absolute gradient (5% of baseline) to trip.
const GRAD_TRIP_FLOOR_FRACTION: f64 = 0.05;

fn plausible_round_trip(sent_ms: u64, now_ms: u64) -> Option<u64> {
    let rtt = now_ms.saturating_sub(sent_ms);
    (rtt != 0 && rtt <= MAX_PLAUSIBLE_RTT_MS).then_some(rtt)
}

/// Whether an echoed keepalive is genuine *delivery proof*, whether or not a
/// tracker armed a measurement for it. Every keepalive carries its own send
/// timestamp; the echo counts when that stamp is not in the future and not
/// older than the plausibility bound. `false` for a bare or malformed echo.
/// Deliberately looser than the RTT-sample guard
/// ([`RttTracker::record_round_trip`]) at the bottom end: an echo that returns inside the same millisecond (LAN, loopback,
/// veth) is a 0 ms round trip, which the RTT filter rightly refuses as a
/// sample but which still proves the path delivered. Refusing it as proof
/// left a stall-latched link on a sub-millisecond path unable to hold fresh
/// proof between its sparse probe ACKs, so it could never finish its dwell.
pub fn keepalive_echo_proves_delivery(data: &[u8], now_ms: u64) -> bool {
    Keepalive::timestamp(data)
        .is_some_and(|sent_ms| sent_ms <= now_ms && now_ms - sent_ms <= MAX_PLAUSIBLE_RTT_MS)
}

/// RTT measurement and tracking.
///
/// Uses a 2-state Kalman filter [value, velocity] as the primary smooth RTT
/// estimator (replaces EWMA). The Kalman filter naturally tracks trends,
/// providing both a smoothed value (ms) and a velocity (ms/sample — the
/// filter has no `dt` term, so the trend is per measurement, not per second).
#[derive(Debug, Clone)]
pub struct RttTracker {
    pub last_keepalive_sent_ms: u64,
    pub waiting_for_keepalive_response: bool,
    pub last_rtt_measurement_ms: u64,
    /// Kalman filter: primary smooth RTT with trend detection.
    /// `.value()` = smoothed RTT in ms, `.velocity()` = ms/sample trend.
    pub kalman_rtt: KalmanFilter,
    pub rtt_jitter_ms: f64,
    pub prev_rtt_ms: f64,
    /// Smoothed RTT change rate in ms/sample (symmetric alpha=0.2).
    pub rtt_avg_delta: Ewma,
    /// Dual-window minimum RTT baseline. Computed as min(fast_window_min, slow_window_min).
    pub rtt_min_ms: f64,
    /// Minimum over the last [`FAST_WINDOW_MS`] only. The recent propagation floor.
    pub rtt_min_fast_ms: f64,
    /// Minimum over the last [`SLOW_WINDOW_MS`] only. The long-term floor.
    pub rtt_min_slow_ms: f64,
    /// Mean absolute successive difference of RTT (ms): the jitter-immune
    /// queue-build detector compares the floor gradient against it.
    pub rtt_masd_ms: f64,
    pub estimated_rtt_ms: f64,
    rtt_min_fast_window: WindowedMin,
    rtt_min_slow_window: WindowedMin,
}

impl Default for RttTracker {
    fn default() -> Self {
        Self {
            last_keepalive_sent_ms: 0,
            waiting_for_keepalive_response: false,
            last_rtt_measurement_ms: 0,
            kalman_rtt: KalmanFilter::new(KalmanConfig::for_rtt()),
            rtt_jitter_ms: 0.0,
            prev_rtt_ms: 0.0,
            rtt_avg_delta: Ewma::new(0.2),
            rtt_min_ms: 200.0,
            rtt_min_fast_ms: 200.0,
            rtt_min_slow_ms: 200.0,
            rtt_masd_ms: 0.0,
            estimated_rtt_ms: 0.0,
            rtt_min_fast_window: WindowedMin::new(FAST_WINDOW_MS),
            rtt_min_slow_window: WindowedMin::new(SLOW_WINDOW_MS),
        }
    }
}

impl RttTracker {
    /// Reset all RTT tracking state to initial values.
    /// Used during reconnection to start with a clean slate.
    pub fn reset(&mut self) {
        self.last_rtt_measurement_ms = 0;
        self.kalman_rtt.reset();
        self.rtt_jitter_ms = 0.0;
        self.prev_rtt_ms = 0.0;
        self.rtt_avg_delta.reset();
        self.rtt_min_ms = 200.0;
        self.rtt_min_fast_ms = 200.0;
        self.rtt_min_slow_ms = 200.0;
        self.rtt_masd_ms = 0.0;
        self.estimated_rtt_ms = 0.0;
        self.last_keepalive_sent_ms = 0;
        self.waiting_for_keepalive_response = false;
        self.rtt_min_fast_window.reset();
        self.rtt_min_slow_window.reset();
    }

    /// Fold one round trip into the smoothed RTT, rejecting samples that
    /// cannot be real. Returns the accepted sample in ms, or `None`.
    ///
    /// Every per-link RTT source funnels through here — the SRT cumulative
    /// ACK, the SRTLA per-packet ACK, and the keepalive echo — so all three
    /// apply the same guard and, more importantly, all three actually reach
    /// the estimator. A source that computes a round trip and then drops it
    /// leaves the smoothed RTT frozen on any path where it is the only
    /// probe, which silently blinds every consumer downstream (stall
    /// gating, the weak-link delay tiers, the BDP in-flight cap).
    ///
    /// `rtt == 0` is rejected as hard as an implausibly long one: a same-ms
    /// reply or a future timestamp from clock skew would seed `rtt_min_ms`
    /// at zero and make the link look infinitely fast.
    pub fn record_round_trip(&mut self, sent_ms: u64, now_ms: u64) -> Option<u64> {
        let rtt = plausible_round_trip(sent_ms, now_ms)?;
        self.update_estimate(rtt, now_ms);
        Some(rtt)
    }

    pub fn update_estimate(&mut self, rtt_ms: u64, now_ms: u64) {
        let current_rtt = rtt_ms as f64;

        // Initialize on first measurement
        if !self.kalman_rtt.is_initialized() {
            self.kalman_rtt.update(current_rtt);
            self.prev_rtt_ms = current_rtt;
            self.estimated_rtt_ms = current_rtt;
            self.rtt_min_ms = current_rtt;
            self.rtt_min_fast_ms = current_rtt;
            self.rtt_min_slow_ms = current_rtt;
            self.rtt_masd_ms = 0.0;
            self.rtt_min_fast_window.update(now_ms, current_rtt);
            self.rtt_min_slow_window.update(now_ms, current_rtt);
            self.last_rtt_measurement_ms = now_ms;
            return;
        }

        // Kalman filter: primary smooth RTT with trend detection
        self.kalman_rtt.update(current_rtt);

        // Track RTT change rate
        let delta_rtt = current_rtt - self.prev_rtt_ms;
        self.rtt_avg_delta.update(delta_rtt);
        // Mean absolute successive difference (jitter magnitude). A slow
        // standing-queue ramp has small successive steps, so MASD stays
        // low even as the floor lifts — that asymmetry is what makes the
        // queue-build detector immune to jitter.
        self.rtt_masd_ms =
            self.rtt_masd_ms * (1.0 - RTT_MASD_ALPHA) + delta_rtt.abs() * RTT_MASD_ALPHA;
        self.prev_rtt_ms = current_rtt;

        // Dual-window minimum RTT baseline tracking, windowed by time because
        // the sample rate follows the link's ACK rate (see `windowed_min`).
        // Fast window adapts quickly to cellular handovers.
        // Slow window retains the true floor during stable periods.
        // Baseline = min(fast_min, slow_min).
        let fast_min = self.rtt_min_fast_window.update(now_ms, current_rtt);
        let slow_min = self.rtt_min_slow_window.update(now_ms, current_rtt);
        self.rtt_min_fast_ms = fast_min;
        self.rtt_min_slow_ms = slow_min;
        self.rtt_min_ms = fast_min.min(slow_min);

        // Track peak deviation with exponential decay
        self.rtt_jitter_ms *= 0.99;
        if delta_rtt.abs() > self.rtt_jitter_ms {
            self.rtt_jitter_ms = delta_rtt.abs();
        }

        // Smoothed RTT from Kalman
        self.estimated_rtt_ms = self.kalman_rtt.value();
        self.last_rtt_measurement_ms = now_ms;
    }

    pub fn is_stable(&self) -> bool {
        self.rtt_avg_delta.value().abs() < 1.0
    }

    /// Jitter-immune delay gradient (ms): how far the recent (fast)
    /// propagation floor has lifted above the long-term (slow) floor.
    /// A pure-jitter link keeps both minima at the propagation floor, so
    /// the gradient stays near zero; a genuine standing queue lifts the
    /// recent floor above the long-term one. Clamped at zero (a falling
    /// RTT is not queue building).
    pub fn rtt_gradient_ms(&self) -> f64 {
        (self.rtt_min_fast_ms - self.rtt_min_slow_ms).max(0.0)
    }

    /// True when the delay gradient indicates a standing queue forming,
    /// rather than jitter. Trips when the gradient exceeds
    /// `GRAD_TRIP_SIGMA` MASD units, floored at `GRAD_TRIP_FLOOR_FRACTION`
    /// of the link's own minimum RTT so a very clean link still needs a
    /// meaningful absolute rise. Returns false until the baseline is
    /// established.
    pub fn queue_building_suspected(&self) -> bool {
        if !self.kalman_rtt.is_initialized() || !self.rtt_min_ms.is_finite() {
            return false;
        }
        let trip =
            (GRAD_TRIP_SIGMA * self.rtt_masd_ms).max(GRAD_TRIP_FLOOR_FRACTION * self.rtt_min_ms);
        self.rtt_gradient_ms() > trip
    }

    /// The smoothed RTT, 0 until the first sample.
    ///
    /// The filter overshoots on a sharp drop and can stay below zero for
    /// several samples. An estimate under the lowest recent sample is never
    /// right, so that sample is the floor.
    pub fn smooth_rtt_ms(&self) -> f64 {
        if self.kalman_rtt.is_initialized() {
            self.kalman_rtt.value().max(self.rtt_min_fast_ms)
        } else {
            0.0
        }
    }

    pub fn velocity(&self) -> f64 {
        self.kalman_rtt.velocity()
    }

    /// The lowest recent sample, 0 until the first one.
    pub fn rejoin_rtt_ms(&self) -> f64 {
        if self.kalman_rtt.is_initialized() {
            self.rtt_min_fast_ms
        } else {
            0.0
        }
    }

    pub fn clear_pending_keepalive(&mut self) {
        self.last_keepalive_sent_ms = 0;
        self.waiting_for_keepalive_response = false;
    }

    /// Arm an RTT keepalive measurement when one is not already in flight and
    /// the last measurement is stale (> 3 s) or absent.
    pub fn maybe_record_keepalive_sent(&mut self, now_ms: u64) {
        if !self.waiting_for_keepalive_response
            && (self.last_rtt_measurement_ms == 0
                || now_ms.saturating_sub(self.last_rtt_measurement_ms) > 3000)
        {
            self.record_keepalive_sent(now_ms);
        }
    }

    pub fn record_keepalive_sent(&mut self, now_ms: u64) {
        self.last_keepalive_sent_ms = now_ms;
        self.waiting_for_keepalive_response = true;
    }

    pub fn handle_keepalive_response(
        &mut self,
        data: &[u8],
        label: &str,
        now_ms: u64,
    ) -> Option<u64> {
        if !self.waiting_for_keepalive_response {
            return None;
        }
        if let Some(ts) = Keepalive::timestamp(data) {
            let now = now_ms;
            if let Some(rtt) = self.record_round_trip(ts, now) {
                self.waiting_for_keepalive_response = false;
                debug!(
                    "{}: RTT from keepalive: {}ms (kalman: {:.1}ms, velocity: {:.2}ms/sample, \
                     jitter: {:.1}ms)",
                    label,
                    rtt,
                    self.kalman_rtt.value(),
                    self.kalman_rtt.velocity(),
                    self.rtt_jitter_ms
                );
                return Some(rtt);
            }
        }
        self.waiting_for_keepalive_response = false;
        None
    }

    pub fn needs_measurement(
        &self,
        connected: bool,
        connection_established_ms: u64,
        now_ms: u64,
    ) -> bool {
        if connection_established_ms == 0 {
            return false;
        }

        connected
            && !self.waiting_for_keepalive_response
            && (self.last_rtt_measurement_ms == 0
                || now_ms.saturating_sub(self.last_rtt_measurement_ms) > 3000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Fixed virtual clock: injected `now` means these tests read no real clock.
    const T0: u64 = 1_000_000;

    /// Feed `rtt` every `step_ms` for `span_ms`, starting after `t`. Returns
    /// the clock at the last sample.
    fn feed(tracker: &mut RttTracker, t: u64, rtt: u64, step_ms: u64, span_ms: u64) -> u64 {
        let mut now = t;
        while now < t + span_ms {
            now += step_ms;
            tracker.update_estimate(rtt, now);
        }
        now
    }

    #[test]
    fn test_dual_window_adapts_to_handover() {
        let mut tracker = RttTracker::default();

        // Establish baseline at 50ms
        let t = feed(&mut tracker, T0, 50, 100, 1_000);
        assert!(
            (tracker.rtt_min_ms - 50.0).abs() < 1.0,
            "baseline should be ~50ms, got {}",
            tracker.rtt_min_ms
        );

        // Simulate cellular handover: RTT jumps to 120ms for longer than the
        // slow window.
        feed(&mut tracker, t, 120, 100, SLOW_WINDOW_MS + 1_000);

        assert!(
            (tracker.rtt_min_ms - 120.0).abs() < 1.0,
            "baseline should have adapted to ~120ms after handover, got {}",
            tracker.rtt_min_ms
        );
    }

    #[test]
    fn test_dual_window_tracks_minimum() {
        let mut tracker = RttTracker::default();

        tracker.update_estimate(100, T0);
        tracker.update_estimate(80, T0 + 10);
        tracker.update_estimate(60, T0 + 20);
        tracker.update_estimate(90, T0 + 30);
        tracker.update_estimate(70, T0 + 40);

        assert!(
            (tracker.rtt_min_ms - 60.0).abs() < 1.0,
            "baseline should track minimum of 60ms, got {}",
            tracker.rtt_min_ms
        );
    }

    #[test]
    fn test_dual_window_reset_clears_windows() {
        let mut tracker = RttTracker::default();

        let t = feed(&mut tracker, T0, 50, 10, 200);
        assert!((tracker.rtt_min_ms - 50.0).abs() < 1.0);

        tracker.reset();

        assert!((tracker.rtt_min_ms - 200.0).abs() < f64::EPSILON);

        tracker.update_estimate(80, t + 10);
        assert!(
            (tracker.rtt_min_ms - 80.0).abs() < 1.0,
            "after reset + new measurement, baseline should be 80ms, got {}",
            tracker.rtt_min_ms
        );
    }

    #[test]
    fn test_dual_window_fast_window_forgets_old_minimum() {
        let mut tracker = RttTracker::default();

        tracker.update_estimate(20, T0);

        let t = feed(&mut tracker, T0, 100, 100, FAST_WINDOW_MS + 1_000);

        assert!(
            (tracker.rtt_min_fast_ms - 100.0).abs() < 1.0,
            "fast window should have forgotten the 20ms sample, got {}",
            tracker.rtt_min_fast_ms
        );
        assert!(
            (tracker.rtt_min_ms - 20.0).abs() < 1.0,
            "slow window should still hold 20ms minimum, got {}",
            tracker.rtt_min_ms
        );

        feed(&mut tracker, t, 100, 100, SLOW_WINDOW_MS);

        assert!(
            (tracker.rtt_min_ms - 100.0).abs() < 1.0,
            "after both windows expired, baseline should be 100ms, got {}",
            tracker.rtt_min_ms
        );
    }

    #[test]
    fn test_ack_rate_samples_keep_the_floor_under_a_standing_queue() {
        // Issue #25: per-packet SRTLA ACKs feed hundreds of samples a second.
        // A bloated link that settles into a 600ms standing queue must keep
        // reporting the propagation floor it measured before the queue built,
        // or the BDP in-flight cap grows with the queue it should be bounding.
        let mut tracker = RttTracker::default();
        let t = feed(&mut tracker, T0, 40, 5, 500);
        feed(&mut tracker, t, 600, 2, 10_000);
        assert!(
            (tracker.rtt_min_ms - 40.0).abs() < 1.0,
            "rtt_min must stay at the 40ms floor, got {}",
            tracker.rtt_min_ms
        );
        assert!(
            tracker.queue_building_suspected(),
            "a standing queue at ACK rate must trip the detector (gradient={:.1}, masd={:.1})",
            tracker.rtt_gradient_ms(),
            tracker.rtt_masd_ms
        );
    }

    #[test]
    fn test_queue_building_ignores_pure_jitter() {
        let mut tracker = RttTracker::default();
        // High-amplitude jitter around a stable floor: both the fast and
        // slow minima sit on the 40ms floor, so the gradient stays ~0
        // even though MASD is large.
        for i in 0..80u64 {
            let rtt = if i % 2 == 0 { 40 } else { 60 };
            tracker.update_estimate(rtt, T0 + i * 100);
        }
        assert!(
            !tracker.queue_building_suspected(),
            "pure jitter must not be read as a standing queue (gradient={:.1}, masd={:.1})",
            tracker.rtt_gradient_ms(),
            tracker.rtt_masd_ms
        );
    }

    #[test]
    fn test_queue_building_trips_on_standing_queue() {
        let mut tracker = RttTracker::default();
        // Establish a low long-term floor.
        let mut t = feed(&mut tracker, T0, 20, 100, 3_000);
        assert!(!tracker.queue_building_suspected());
        // Steady ramp (small successive steps -> low MASD) that lifts the
        // recent floor well above the long-term floor still held by the
        // slow window.
        let mut rtt = 20u64;
        for _ in 0..60 {
            rtt += 2;
            t += 100;
            tracker.update_estimate(rtt, t);
        }
        assert!(
            tracker.queue_building_suspected(),
            "a sustained delay ramp must trip the detector (gradient={:.1}, masd={:.1})",
            tracker.rtt_gradient_ms(),
            tracker.rtt_masd_ms
        );
    }

    #[test]
    fn test_kalman_smooths_rtt() {
        let mut tracker = RttTracker::default();

        // Feed stable RTT
        for _ in 0..50 {
            tracker.update_estimate(50, T0);
        }
        assert!(
            (tracker.estimated_rtt_ms - 50.0).abs() < 1.0,
            "Kalman should converge to stable value: {}",
            tracker.estimated_rtt_ms
        );

        // Feed rising RTT — velocity should go positive
        for _ in 0..20 {
            tracker.update_estimate(80, T0);
        }
        assert!(
            tracker.kalman_rtt.velocity() > 0.0 || tracker.estimated_rtt_ms > 60.0,
            "should track rising RTT: est={}, vel={}",
            tracker.estimated_rtt_ms,
            tracker.kalman_rtt.velocity()
        );
    }

    #[test]
    fn test_keepalive_zero_rtt_rejected() {
        // A keepalive reply whose timestamp is >= now (same-ms reply or future
        // timestamp from clock skew) yields rtt == 0 via saturating_sub. A 0ms RTT
        // is not a real sample and must be rejected, or it would initialize the
        // filter and seed rtt_min_ms = 0, making the link look artificially fast.
        // Parity with the ACK path (ack_nak.rs).
        let mut tracker = RttTracker::default();
        assert!((tracker.rtt_min_ms - 200.0).abs() < f64::EPSILON);

        tracker.record_keepalive_sent(T0);
        assert!(tracker.waiting_for_keepalive_response);

        let future_ts = T0 + 1_000_000;
        let mut pkt = [0u8; 10];
        pkt[0..2].copy_from_slice(&srtla_protocol::SRTLA_TYPE_KEEPALIVE.to_be_bytes());
        pkt[2..10].copy_from_slice(&future_ts.to_be_bytes());

        let rtt = tracker.handle_keepalive_response(&pkt, "test", T0);

        assert_eq!(rtt, None, "zero-RTT keepalive must be rejected");
        assert!(
            !tracker.kalman_rtt.is_initialized(),
            "zero-RTT keepalive must not initialize the Kalman filter"
        );
        assert!(
            (tracker.rtt_min_ms - 200.0).abs() < f64::EPSILON,
            "rtt_min_ms must stay at the default baseline, got {}",
            tracker.rtt_min_ms
        );
        assert!(
            !tracker.waiting_for_keepalive_response,
            "the keepalive-wait flag must be cleared after a rejected reply"
        );
    }

    #[test]
    fn a_sharp_drop_never_reads_as_unmeasured() {
        for (high, low) in [(300, 50), (1_000, 50), (3_000, 60)] {
            let mut tracker = RttTracker::default();
            assert_eq!(tracker.smooth_rtt_ms(), 0.0);
            for i in 0..20 {
                tracker.update_estimate(high, T0 + i * 3_000);
            }
            for i in 20..50 {
                tracker.update_estimate(low, T0 + i * 3_000);
                assert!(
                    tracker.smooth_rtt_ms() >= low as f64,
                    "{high} -> {low} ms: {}",
                    tracker.smooth_rtt_ms()
                );
            }
        }
    }
}
