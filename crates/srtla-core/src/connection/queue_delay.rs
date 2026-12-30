//! Standing-queue detection from data-packet round trips.
//!
//! A queue in front of a link's bottleneck lifts every round trip on that
//! link, the fastest ones included. Jitter does not: some packets still get
//! through at the propagation delay. So the detector compares the floor of the
//! last [`FAST_WINDOW_MS`] with the floor of the last [`SLOW_WINDOW_MS`], and
//! calls the difference a queue when it is larger than the path's own jitter
//! allows.
//!
//! Two kinds of sample would mislead it, and it takes neither:
//!
//! - Keepalive round trips. A data packet waits in this sender's batch queue
//!   until the next flush and is stamped when it was queued, so its round trip
//!   carries that wait. A keepalive goes out at once. A floor made of
//!   keepalives (an idle link) sits below the floor the same path shows once it
//!   carries data, which reads as a queue that is not there.
//! - The entries of one SRTLA ACK as separate jitter readings. One ACK answers
//!   up to ten packets that arrived together, so their round trips step by a
//!   millisecond or less. Counted one by one they make the path look nearly
//!   jitter-free, and ordinary jitter then trips the detector. Each ACK, or
//!   each millisecond of arrivals, gives one jitter reading: its lowest round
//!   trip.

use crate::windowed_min::WindowedMin;

/// Span of the recent floor.
pub const FAST_WINDOW_MS: u64 = 3_000;
/// Span of the long-term floor: long enough to remember the floor from before
/// a queue built.
pub const SLOW_WINDOW_MS: u64 = 30_000;

/// EWMA weight of the jitter reading, per ACK.
const JITTER_ALPHA: f64 = 0.1;
/// A queue is suspected when the floor rose by more than this many jitter
/// units...
const JITTER_SIGMA: f64 = 3.0;
/// ...and by more than this share of the long-term floor, so a link with
/// almost no jitter still needs a real rise.
const MIN_RISE_FRACTION: f64 = 0.05;

/// See the module docs.
#[derive(Debug, Clone)]
pub struct QueueDelayDetector {
    fast: WindowedMin,
    slow: WindowedMin,
    /// Mean step between consecutive ACK readings (ms).
    jitter_ms: f64,
    /// The ACK being read: when it arrived and its lowest round trip so far.
    reading: Option<(u64, f64)>,
    /// The previous ACK's reading.
    prev_reading: Option<f64>,
}

impl Default for QueueDelayDetector {
    fn default() -> Self {
        Self {
            fast: WindowedMin::new(FAST_WINDOW_MS),
            slow: WindowedMin::new(SLOW_WINDOW_MS),
            jitter_ms: 0.0,
            reading: None,
            prev_reading: None,
        }
    }
}

impl QueueDelayDetector {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Fold in one data-packet round trip that arrived at `now_ms`.
    pub fn record(&mut self, now_ms: u64, rtt_ms: f64) {
        self.fast.update(now_ms, rtt_ms);
        self.slow.update(now_ms, rtt_ms);
        match &mut self.reading {
            Some((at, low)) if *at == now_ms => *low = low.min(rtt_ms),
            reading => {
                if let Some((_, low)) = reading.take() {
                    if let Some(prev) = self.prev_reading {
                        self.jitter_ms = self.jitter_ms * (1.0 - JITTER_ALPHA)
                            + (low - prev).abs() * JITTER_ALPHA;
                    }
                    self.prev_reading = Some(low);
                }
                *reading = Some((now_ms, rtt_ms));
            }
        }
    }

    /// How far the recent floor sits above the long-term floor (ms), 0 before
    /// the link carried data.
    pub fn rise_ms(&self) -> f64 {
        match (self.fast.get(), self.slow.get()) {
            (Some(fast), Some(slow)) => (fast - slow).max(0.0),
            _ => 0.0,
        }
    }

    /// The path's jitter as the detector reads it (ms).
    pub fn jitter_ms(&self) -> f64 {
        self.jitter_ms
    }

    /// Whether a standing queue is suspected. See the module docs.
    pub fn queue_suspected(&self) -> bool {
        let Some(slow) = self.slow.get() else {
            return false;
        };
        let rise = self.rise_ms();
        rise > JITTER_SIGMA * self.jitter_ms && rise > MIN_RISE_FRACTION * slow
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: u64 = 1_000_000;

    /// One ACK of `n` entries every `step_ms` for `span_ms` after `t`, ACK `k`
    /// with round trips `rtt(k)` plus up to `n - 1` ms within the batch.
    fn feed(
        d: &mut QueueDelayDetector,
        t: u64,
        step_ms: u64,
        span_ms: u64,
        n: u64,
        rtt: impl Fn(u64) -> f64,
    ) -> u64 {
        let mut now = t;
        let mut k = 0;
        while now < t + span_ms {
            now += step_ms;
            for e in 0..n {
                d.record(now, rtt(k) + e as f64 / 10.0);
            }
            k += 1;
        }
        now
    }

    /// A repeatable spread of 0 to `n - 1`.
    fn spread(k: u64, n: u64) -> f64 {
        (k.wrapping_mul(2_654_435_761) % n) as f64
    }

    #[test]
    fn a_flat_path_with_batched_acks_and_jitter_is_not_a_queue() {
        // As in a bond test trace: ACKs of ten, 31 to 60 ms.
        let mut d = QueueDelayDetector::default();
        feed(&mut d, T0, 50, 60_000, 10, |k| 31.0 + spread(k, 30));
        assert!(
            !d.queue_suspected(),
            "rise {} jitter {}",
            d.rise_ms(),
            d.jitter_ms()
        );
    }

    #[test]
    fn a_growing_queue_is_caught_within_the_recent_window() {
        let mut d = QueueDelayDetector::default();
        let t = feed(&mut d, T0, 50, 20_000, 10, |k| 40.0 + spread(k, 10));
        let mut now = t;
        let mut caught = None;
        for k in 0..100u64 {
            now += 50;
            // The floor climbs 50 ms a second.
            let queue = (now - t) as f64 / 20.0;
            for e in 0..10 {
                d.record(now, 40.0 + queue + spread(k, 10) + e as f64 / 10.0);
            }
            if caught.is_none() && d.queue_suspected() {
                caught = Some(now - t);
            }
        }
        // The recent floor rises once the samples from before the queue have
        // left its window.
        let caught = caught.expect("the queue is caught");
        assert!(caught <= FAST_WINDOW_MS, "caught after {caught} ms");
    }
}
