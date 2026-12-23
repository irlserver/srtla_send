//! Batch send optimization for SRTLA connections
//!
//! This module implements packet batching inspired by Moblin's implementation:
//! - Buffers up to 16 data packets before sending (default Normal regime)
//! - Flushes on 15ms timer to ensure low latency
//! - Flushes each batch with a single `sendmmsg` (one syscall per batch)
//!
//! At 10 Mbps with ~1300 byte packets:
//! - Without batching: ~960 syscalls/second per connection
//! - With batching: ~60-67 batch sends/second per connection (~15x reduction)
//!
//! The syscall saving is the whole point of the queue, and until `sendmmsg`
//! landed it did not exist: `flush` looped over the queue issuing one `send`
//! per packet, so batching bought nothing but added up to `FLUSH_INTERVAL_MS`
//! of latency. Anything that trades scheduling quality for "batch integrity"
//! (holding the scheduler on one link so batches stay contiguous) is therefore
//! paying for a benefit that only exists while this stays a real batch syscall.
//!
//! ## Adaptive batch regimes
//!
//! Three regimes drive the size threshold based on observed link load:
//!
//! - `LowActivity` (≤ 500 kbps): batch=4. Less buffering per tick on
//!   idle links so a sudden burst flushes promptly.
//! - `Normal` (default, 500 kbps – 5 Mbps): batch=16. The proven
//!   Moblin sweet spot.
//! - `HighLoad` (> 5 Mbps): batch=32. Bigger batches amortise socket
//!   syscalls better.
//!
//! Flush interval stays at 15 ms across regimes — going longer on
//! idle links would add latency when traffic returns, going shorter
//! under load would defeat the syscall-amortisation we batch for.
//! Housekeeping picks the regime from each connection's
//! `current_bitrate_bps` snapshot.

/// Max datagrams per `sendmmsg` batch, so the largest batch regime fits in one
/// syscall.
pub const BATCH_SEND_SIZE: usize = 32;

/// Most packets one link keeps queued. A link whose send buffer is full keeps
/// what the kernel refused. Its score falls with every packet in the queue, so
/// other links take over long before this limit. It is reached when a stalled
/// link is the only one, and then a packet that waits longer arrives too late.
const MAX_QUEUED_PACKETS: usize = 256;

/// One queued datagram: `(bytes, seq, queue_time_ms)`. `seq` is `Some` for
/// tracked data packets and `None` for untracked ones.
pub type QueuedDatagram<'a> = (&'a [u8], Option<u32>, u64);

#[derive(Copy, Clone, Debug)]
struct QueuedPacket {
    offset: u32,
    len: u32,
    seq: Option<u32>,
    queue_time_ms: u64,
}

/// Bitrate above which a connection is treated as high-load.
pub const HIGH_LOAD_THRESHOLD_BPS: f64 = 5_000_000.0;
/// Bitrate at or below which a connection is treated as low-activity.
pub const LOW_ACTIVITY_THRESHOLD_BPS: f64 = 500_000.0;

/// Batch-size thresholds per regime. We don't vary the flush interval
/// because going longer on idle links would add latency on traffic
/// resumption and going shorter under load would erase the syscall
/// amortisation we batch for.
const BATCH_SIZE_LOW_ACTIVITY: usize = 4;
const BATCH_SIZE_NORMAL: usize = 16;
const BATCH_SIZE_HIGH_LOAD: usize = 32;

/// Default size threshold. Public so existing tests can reference it
/// and to make the steady-state value easy to find.
#[allow(dead_code)]
pub const BATCH_SIZE_THRESHOLD: usize = BATCH_SIZE_NORMAL;

/// Maximum time in milliseconds between flushes (Moblin uses 15ms)
const FLUSH_INTERVAL_MS: u64 = 15;

/// Adaptive batch-size regime. Driven by observed per-link bitrate.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum BatchRegime {
    /// Quiet link (≤ 500 kbps). Smaller batches keep latency low when
    /// traffic resumes.
    LowActivity,
    /// Normal cellular IRL operating range.
    #[default]
    Normal,
    /// Heavy stream (> 5 Mbps). Bigger batches reduce syscall pressure.
    HighLoad,
}

impl BatchRegime {
    /// Stable string used in stats / telemetry.
    pub fn as_str(self) -> &'static str {
        match self {
            BatchRegime::LowActivity => "low_activity",
            BatchRegime::Normal => "normal",
            BatchRegime::HighLoad => "high_load",
        }
    }

    /// Pick the regime for a given bitrate (bits per second). Hysteresis
    /// is applied at the call site (housekeeping uses [`from_bps`] as a
    /// debounced selector — see `connection::SrtlaConnection::recompute_batch_regime`).
    pub fn from_bps(bps: f64) -> Self {
        if bps > HIGH_LOAD_THRESHOLD_BPS {
            BatchRegime::HighLoad
        } else if bps <= LOW_ACTIVITY_THRESHOLD_BPS {
            BatchRegime::LowActivity
        } else {
            BatchRegime::Normal
        }
    }

    fn batch_size(self) -> usize {
        match self {
            BatchRegime::LowActivity => BATCH_SIZE_LOW_ACTIVITY,
            BatchRegime::Normal => BATCH_SIZE_NORMAL,
            BatchRegime::HighLoad => BATCH_SIZE_HIGH_LOAD,
        }
    }
}

/// Batch sender that queues packets and flushes them efficiently.
///
/// Stores packet bytes in a single contiguous slab (`buf`) so idle links hold
/// zero bytes and active batches stay tightly packed in cache.
#[derive(Debug)]
pub struct BatchSender {
    /// Contiguous payload bytes for all queued packets.
    buf: Vec<u8>,

    /// Metadata (byte slice bounds, sequence number, queue time) per queued packet.
    entries: Vec<QueuedPacket>,

    /// How many of `entries` the kernel refused in the last flush.
    refused: usize,

    /// `now_ms()` of the last flush. Drives the 15ms time-flush window against
    /// the injected monotonic clock — no wall/`Instant` clock lives here so the
    /// queue is pure, testable state and the actual send lifts to the shell.
    last_flush_ms: u64,

    /// Current batch regime. Updated by housekeeping when the
    /// connection's bitrate crosses a threshold.
    regime: BatchRegime,
}

impl Default for BatchSender {
    fn default() -> Self {
        Self::new()
    }
}

impl BatchSender {
    /// Create a new batch sender (allocates lazily on first queued packet).
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            entries: Vec::new(),
            refused: 0,
            last_flush_ms: 0,
            regime: BatchRegime::default(),
        }
    }

    /// Whether the queue takes no more packets.
    #[inline]
    pub fn is_full(&self) -> bool {
        self.entries.len() >= MAX_QUEUED_PACKETS
    }

    /// Queue a data packet for batched sending.
    ///
    /// Returns true if the queue should be flushed: a whole batch arrived since
    /// the last flush. Packets the kernel refused do not count, so a link with a
    /// full send buffer is not flushed again for every single packet.
    #[inline]
    pub fn queue_packet(&mut self, data: &[u8], seq: Option<u32>, current_time_ms: u64) -> bool {
        let offset = self.buf.len() as u32;
        let len = data.len() as u32;
        self.buf.extend_from_slice(data);
        self.entries.push(QueuedPacket {
            offset,
            len,
            seq,
            queue_time_ms: current_time_ms,
        });

        self.entries.len() - self.refused >= self.regime.batch_size()
    }

    /// Update the batch regime from the connection's observed bitrate (bps).
    /// Called from housekeeping each tick; cheap when unchanged.
    pub fn update_regime_for_bps(&mut self, bps: f64) {
        self.regime = BatchRegime::from_bps(bps);
    }

    /// Update the batch regime directly (tests only).
    #[cfg(test)]
    pub fn set_regime(&mut self, regime: BatchRegime) {
        self.regime = regime;
    }

    /// Current batch regime (for telemetry).
    #[inline]
    pub fn regime(&self) -> BatchRegime {
        self.regime
    }

    /// Check if the queue needs flushing based on time.
    ///
    /// `now_ms` is the injected monotonic clock; a flush is due once the queue
    /// has held packets for at least [`FLUSH_INTERVAL_MS`].
    #[inline]
    pub fn needs_time_flush(&self, now_ms: u64) -> bool {
        !self.entries.is_empty() && now_ms.saturating_sub(self.last_flush_ms) >= FLUSH_INTERVAL_MS
    }

    /// Check if there are any packets queued
    #[inline]
    pub fn has_queued_packets(&self) -> bool {
        !self.entries.is_empty()
    }

    /// Number of data packets currently queued (not yet flushed).
    /// Used by `get_score()` so the selection algorithm sees the true load,
    /// matching the C behaviour where `reg_pkt()` increments in_flight per packet.
    #[inline]
    pub fn queued_count(&self) -> i32 {
        self.entries.len() as i32
    }

    /// The queued datagrams, oldest first.
    pub fn iter(&self) -> impl Iterator<Item = QueuedDatagram<'_>> {
        self.entries.iter().map(|e| {
            let start = e.offset as usize;
            (
                &self.buf[start..start + e.len as usize],
                e.seq,
                e.queue_time_ms,
            )
        })
    }

    /// Forget the refused packets for which `is_delivered` holds. A link that takes
    /// packets again must not start with a burst that other links have replaced.
    pub fn discard_refused(&mut self, is_delivered: impl Fn(u32) -> bool) {
        if self.refused == 0 {
            return;
        }
        let mut refused = self.refused;
        let mut end = 0;
        self.entries.retain_mut(|entry| {
            let was_refused = refused > 0;
            refused = refused.saturating_sub(1);
            if was_refused && entry.seq.is_some_and(&is_delivered) {
                return false;
            }
            // Close the gap, or the bytes pile up while the socket takes nothing.
            let start = entry.offset as usize;
            self.buf.copy_within(start..start + entry.len as usize, end);
            entry.offset = end as u32;
            end += entry.len as usize;
            true
        });
        self.buf.truncate(end);
    }

    /// Record a flush at `now_ms` that sent the oldest `sent` packets. The rest
    /// stays queued for the next one.
    pub fn finish_flush(&mut self, sent: usize, now_ms: u64) {
        self.last_flush_ms = now_ms;
        self.refused = self.entries.len() - sent;
        if self.refused == 0 {
            self.buf.clear();
            self.entries.clear();
            return;
        }
        let bytes_sent = self.entries[sent].offset;
        if bytes_sent == 0 {
            return;
        }
        self.buf.drain(..bytes_sent as usize);
        self.entries.drain(..sent);
        for entry in &mut self.entries {
            entry.offset -= bytes_sent;
        }
    }

    /// Reset the batch sender state (for reconnection)
    pub fn reset(&mut self) {
        self.buf.clear();
        self.entries.clear();
        self.refused = 0;
        self.last_flush_ms = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_batch_sender_queue() {
        let mut sender = BatchSender::new();
        let data = [0u8; 100];

        // Queue should not trigger flush until threshold
        for i in 0..BATCH_SIZE_THRESHOLD - 1 {
            assert!(!sender.queue_packet(&data, Some(i as u32), 0));
            assert_eq!(sender.entries.len(), i + 1);
        }

        // This one should trigger flush
        assert!(sender.queue_packet(&data, Some(15), 0));
        assert_eq!(sender.entries.len(), BATCH_SIZE_THRESHOLD);
    }

    #[test]
    fn test_batch_sender_time_flush() {
        let mut sender = BatchSender::new();
        let data = [0u8; 100];

        sender.queue_packet(&data, Some(1), 0);
        assert!(!sender.needs_time_flush(0)); // Just queued at t=0, shouldn't need flush
        assert!(!sender.needs_time_flush(FLUSH_INTERVAL_MS - 1)); // Under the window

        // Once FLUSH_INTERVAL_MS has elapsed against the injected clock.
        assert!(sender.needs_time_flush(FLUSH_INTERVAL_MS));
        assert!(sender.needs_time_flush(20));
    }

    #[test]
    fn test_batch_sender_reset() {
        let mut sender = BatchSender::new();
        let data = [0u8; 100];

        sender.queue_packet(&data, Some(1), 0);
        sender.queue_packet(&data, Some(2), 0);

        sender.reset();

        assert!(sender.entries.is_empty());
        assert!(sender.buf.is_empty());
    }

    #[test]
    fn refused_packets_stay_queued_in_order() {
        let mut sender = BatchSender::new();
        for i in 0..BATCH_SIZE_THRESHOLD as u32 {
            sender.queue_packet(&i.to_be_bytes(), Some(i), 0);
        }
        sender.finish_flush(5, 10);

        let last = BATCH_SIZE_THRESHOLD as u32;
        for i in last..last + BATCH_SIZE_THRESHOLD as u32 - 1 {
            assert!(
                !sender.queue_packet(&i.to_be_bytes(), Some(i), 10),
                "no flush before another whole batch"
            );
        }
        let i = 2 * last - 1;
        assert!(sender.queue_packet(&i.to_be_bytes(), Some(i), 10));
        assert!(
            sender
                .iter()
                .map(|(data, seq, _)| (data.to_vec(), seq))
                .eq((5..2 * last).map(|i| (i.to_be_bytes().to_vec(), Some(i))))
        );

        sender.finish_flush(sender.entries.len(), 20);
        assert!(!sender.has_queued_packets() && sender.buf.is_empty());
    }

    #[test]
    fn only_refused_packets_are_discarded_when_delivered_elsewhere() {
        let mut sender = BatchSender::new();
        let queue = |sender: &mut BatchSender, seqs: std::ops::Range<u32>| {
            for i in seqs {
                sender.queue_packet(&i.to_be_bytes(), Some(i), 0);
            }
        };
        queue(&mut sender, 0..8);
        sender.finish_flush(2, 10);
        queue(&mut sender, 8..12);

        // A new session may start below the last ACK of the old one, so a packet
        // that was never offered to the kernel is always sent.
        sender.discard_refused(|seq| seq <= 4 || seq >= 10);
        sender.finish_flush(1, 20);
        assert!(
            sender
                .iter()
                .map(|(data, ..)| data.to_vec())
                .eq((6..12u32).map(|i| i.to_be_bytes().to_vec()))
        );
    }

    #[test]
    fn regime_from_bps_thresholds() {
        assert_eq!(
            BatchRegime::from_bps(100_000.0),
            BatchRegime::LowActivity,
            "well below 500 kbps → LowActivity"
        );
        assert_eq!(
            BatchRegime::from_bps(LOW_ACTIVITY_THRESHOLD_BPS),
            BatchRegime::LowActivity,
            "exactly at the threshold stays LowActivity"
        );
        assert_eq!(
            BatchRegime::from_bps(2_000_000.0),
            BatchRegime::Normal,
            "between thresholds → Normal"
        );
        assert_eq!(
            BatchRegime::from_bps(HIGH_LOAD_THRESHOLD_BPS),
            BatchRegime::Normal,
            "exactly at the high threshold stays Normal — only past it"
        );
        assert_eq!(
            BatchRegime::from_bps(HIGH_LOAD_THRESHOLD_BPS + 1.0),
            BatchRegime::HighLoad,
            "just above 5 Mbps → HighLoad"
        );
    }

    #[test]
    fn batch_size_threshold_per_regime() {
        let mut sender = BatchSender::new();
        let data = [0u8; 100];

        // LowActivity: flushes after 4 packets.
        sender.set_regime(BatchRegime::LowActivity);
        for i in 0..3 {
            assert!(!sender.queue_packet(&data, Some(i as u32), 0));
        }
        assert!(sender.queue_packet(&data, Some(3), 0));
        sender.reset();

        // HighLoad: flushes after 32.
        sender.set_regime(BatchRegime::HighLoad);
        for i in 0..31 {
            assert!(!sender.queue_packet(&data, Some(i as u32), 0));
        }
        assert!(sender.queue_packet(&data, Some(31), 0));
    }

    #[test]
    fn discarded_packets_free_their_bytes() {
        let mut sender = BatchSender::new();
        sender.queue_packet(b"control", None, 0);
        sender.queue_packet(b"one", Some(1), 0);
        sender.queue_packet(b"two", Some(2), 0);
        sender.finish_flush(0, 0);

        sender.discard_refused(|seq| seq == 1);

        assert_eq!(sender.buf, b"controltwo");
        let left: Vec<_> = sender.iter().map(|(data, seq, _)| (data, seq)).collect();
        assert_eq!(left, [(&b"control"[..], None), (&b"two"[..], Some(2))]);
    }
}
