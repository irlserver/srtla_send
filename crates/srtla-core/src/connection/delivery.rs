//! What a link delivers and what is still on its path, from the link's own
//! feedback only.
//!
//! The in-flight count cannot answer the second question. A packet stuck in a slow
//! link's queue leaves that count as soon as its resend arrives over another link,
//! because the cumulative SRT ACK clears it everywhere. The slow link then looks
//! empty and gets more.

use std::collections::VecDeque;

/// Shortest span one rate sample covers.
const SAMPLE_MS: u64 = 500;

/// Most packets remembered as on the path. It bounds the memory of a link that is
/// alone and dead, so an in-flight cap has to stay below it.
pub const ON_PATH_MAX: usize = 8_192;

#[derive(Debug, Clone, Default)]
pub struct Delivery {
    sample_start_ms: Option<u64>,
    sample_packets: usize,
    recent_pps: [f64; 2],
    /// Sequence and send time of what has not left the path yet, oldest first.
    on_path: VecDeque<(u32, u64)>,
}

impl Delivery {
    pub fn on_send(&mut self, seq: u32, now_ms: u64) {
        if self.on_path.len() == ON_PATH_MAX {
            self.on_path.pop_front();
        }
        self.on_path.push_back((seq, now_ms));
    }

    /// The link's own SRTLA ACK for `seqs` arrived.
    ///
    /// A path delivers in order, so everything sent before the newest of them has
    /// arrived too or is lost. A rate sample always ends on an ACK, so it does not
    /// matter how many packets the receiver puts in one ACK.
    pub fn on_ack(&mut self, seqs: &[u32], now_ms: u64) {
        let arrived = seqs
            .iter()
            .rev()
            .find_map(|seq| self.on_path.iter().position(|(sent, _)| sent == seq));
        if let Some(newest) = arrived {
            self.on_path.drain(..=newest);
        }

        // The first ACK only starts the clock: what it reports arrived earlier.
        let Some(start_ms) = self.sample_start_ms else {
            self.sample_start_ms = Some(now_ms);
            return;
        };
        self.sample_packets += seqs.len();
        let elapsed_ms = now_ms.saturating_sub(start_ms);
        if elapsed_ms >= SAMPLE_MS {
            let pps = self.sample_packets as f64 * 1000.0 / elapsed_ms as f64;
            self.recent_pps = [self.recent_pps[1], pps];
            self.sample_start_ms = Some(now_ms);
            self.sample_packets = 0;
        }
    }

    /// The echo of a keepalive sent at `sent_ms` arrived, so nothing sent before it
    /// is still on the path. This clears lost packets when no ACK follows them.
    pub fn on_keepalive_echo(&mut self, sent_ms: u64) {
        while self.on_path.front().is_some_and(|(_, at)| *at < sent_ms) {
            self.on_path.pop_front();
        }
    }

    /// Packets per second the receiver reports as arrived on this link. The higher
    /// of the last two samples, so one short gap does not halve the in-flight cap.
    pub fn pps(&self) -> f64 {
        self.recent_pps[0].max(self.recent_pps[1])
    }

    pub fn packets_on_path(&self) -> i32 {
        self.on_path.len() as i32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rate_after(ack_every: usize, gap_ms: u64, acks: u64) -> f64 {
        let mut delivery = Delivery::default();
        for i in 0..=acks {
            delivery.on_ack(&vec![0; ack_every], 1_000 + i * gap_ms);
        }
        delivery.pps()
    }

    #[test]
    fn the_rate_does_not_depend_on_packets_per_ack() {
        for (ack_every, gap_ms) in [(1, 10), (10, 100), (40, 400)] {
            let pps = rate_after(ack_every, gap_ms, 200);
            assert!((pps - 100.0).abs() < 1.0, "{ack_every} per ACK: {pps}");
        }
    }

    #[test]
    fn acks_that_arrive_together_all_count() {
        let mut delivery = Delivery::default();
        for burst in 0..10 {
            for _ in 0..50 {
                delivery.on_ack(&[0; 10], 1_000 + burst * 500);
            }
        }
        assert_eq!(delivery.pps(), 1_000.0);
    }

    #[test]
    fn a_link_slower_than_one_ack_per_sample_is_measured_exactly() {
        // 80 kbit/s: ten packets take 1.3 s.
        assert!((rate_after(10, 1_300, 5) - 7.7).abs() < 0.1);
    }

    #[test]
    fn two_slow_samples_bring_the_rate_down() {
        let mut delivery = Delivery::default();
        for i in 0..=20 {
            delivery.on_ack(&[0; 50], 1_000 + i * 100);
        }
        assert!(delivery.pps() > 400.0);
        delivery.on_ack(&[0; 5], 3_600);
        assert!(delivery.pps() > 400.0, "one gap is not a slower link");
        delivery.on_ack(&[0; 5], 4_200);
        assert!(delivery.pps() < 20.0);
    }

    #[test]
    fn an_ack_clears_what_was_sent_before_it() {
        let mut delivery = Delivery::default();
        for seq in 0..10 {
            delivery.on_send(seq, 1_000);
        }
        // 2 was lost.
        delivery.on_ack(&[0, 1, 3, 4], 1_100);
        assert_eq!(delivery.packets_on_path(), 5);
        // Not one of this link's packets.
        delivery.on_ack(&[100], 1_200);
        assert_eq!(delivery.packets_on_path(), 5);
    }

    #[test]
    fn a_keepalive_echo_clears_lost_packets() {
        let mut delivery = Delivery::default();
        delivery.on_send(1, 1_000);
        delivery.on_send(2, 1_010);
        delivery.on_send(3, 1_020);
        delivery.on_keepalive_echo(1_010);
        assert_eq!(delivery.packets_on_path(), 2);
    }
}
