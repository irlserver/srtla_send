//! Critical-packet priority sidecar.
//!
//! srtla_send's scheduler normally picks a link per packet by quality /
//! capacity / RTT. An upstream encoder that knows it is about to push a
//! keyframe (IDR / SPS / PPS burst) can open a short "critical window"
//! during which the scheduler routes packets to the highest-quality link
//! instead. This gives must-land video data the most reliable path at
//! the moment it matters most.
//!
//! The window is signalled over a dedicated UDP sidecar socket rather
//! than the JSON-RPC control channel. Same-host loopback UDP shares the
//! network stack path with the actual SRT data, so priority events are
//! ordered tightly against the packets they describe. The out-of-band
//! JSON-RPC socket, by contrast, could arrive microseconds late and miss
//! the earliest critical packets.
//!
//! ## Wire format
//!
//! One request per UDP datagram, 5 bytes fixed:
//!
//! ```text
//! byte 0 : 0xC1 — magic / version tag ("Critical v1")
//! bytes 1..5 : u32 big-endian — window length in milliseconds
//! ```
//!
//! srtla_send caps `window_ms` at [`MAX_WINDOW_MS`] and stores
//! `now + window_ms` as the critical deadline.
//! `is_critical_now()` returns true while `now < deadline`. Overlapping
//! windows extend the deadline monotonically (fetch_max) so a fresh
//! hint can only ever push the deadline forward, never shrink it.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Magic byte identifying a priority-sidecar v1 datagram. Rejecting any
/// other leading byte lets us reuse the port for future framing later.
pub const PROTO_MAGIC: u8 = 0xc1;

/// Datagram length in bytes: `[magic u8][window_ms u32 big-endian]`.
pub const DATAGRAM_LEN: usize = 5;

/// Longest window one datagram can open. Real keyframe windows are 30 to 80 ms
/// (see `docs/KEYFRAME_PRIORITY.md`). The deadline only moves forward, so
/// without a cap one bad datagram (or a length written little endian) would
/// route everything through the best-path override, and so onto one link,
/// until the process restarts.
pub const MAX_WINDOW_MS: u64 = 2_000;

/// Shared state reflecting the most recent critical-window deadline plus
/// observability counters. Cloned freely; all mutation is via atomics.
#[derive(Clone, Default)]
pub struct CriticalWindow {
    deadline_ms: Arc<AtomicU64>,
    windows_received: Arc<AtomicU64>,
    /// Set when a malformed datagram arrives. Surfaced in telemetry so a
    /// silently-dropped client becomes visible to operators.
    malformed_datagrams: Arc<AtomicU64>,
    /// Datagrams whose window exceeded [`MAX_WINDOW_MS`] and was cut down to
    /// it. Nonzero usually means an encoder writes the length little endian.
    clamped_windows: Arc<AtomicU64>,
}

impl CriticalWindow {
    pub fn new() -> Self {
        Self::default()
    }

    /// Open a window of `window_ms` starting at `now_ms`, capped at
    /// [`MAX_WINDOW_MS`]. Returns `true` when the window was capped.
    pub fn open_window(&self, now_ms: u64, window_ms: u64) -> bool {
        let clamped = window_ms > MAX_WINDOW_MS;
        if clamped {
            self.clamped_windows.fetch_add(1, Ordering::Relaxed);
        }
        self.extend_to(now_ms + window_ms.min(MAX_WINDOW_MS));
        clamped
    }

    /// Push the critical deadline forward (fetch_max). Ignores older
    /// deadlines, which keeps back-dated messages from shortening the
    /// active window.
    pub fn extend_to(&self, deadline_ms: u64) {
        self.deadline_ms.fetch_max(deadline_ms, Ordering::Relaxed);
        self.windows_received.fetch_add(1, Ordering::Relaxed);
    }

    /// Scheduler hot-path check. Cheap: one relaxed atomic load.
    #[inline]
    pub fn is_critical_now(&self, now_ms: u64) -> bool {
        self.deadline_ms.load(Ordering::Relaxed) > now_ms
    }

    pub fn windows_received(&self) -> u64 {
        self.windows_received.load(Ordering::Relaxed)
    }

    pub fn malformed_datagrams(&self) -> u64 {
        self.malformed_datagrams.load(Ordering::Relaxed)
    }

    pub fn clamped_windows(&self) -> u64 {
        self.clamped_windows.load(Ordering::Relaxed)
    }

    /// Record a malformed sidecar datagram. Kept here because the counter is
    /// private to this type; the (shell-side) listener calls it.
    pub fn record_malformed(&self) {
        self.malformed_datagrams.fetch_add(1, Ordering::Relaxed);
    }

    /// Test-only: force a window from synchronous code without talking to
    /// the sidecar socket.
    #[cfg(test)]
    pub fn force_window(&self, deadline_ms: u64) {
        self.extend_to(deadline_ms);
    }
}

/// Pick the highest-quality connection for a packet that lands inside a
/// critical window. Among connected, schedulable links that the scheduler has
/// not held out of the payload rotation, returns the one with the best quality
/// multiplier; `None` if there is no such link, or if there is nothing to rank
/// by (caller falls back to normal selection). This is the action taken while
/// [`CriticalWindow::is_critical_now`] is true.
///
/// "Nothing to rank by" means two or more eligible links all carry the same
/// multiplier. That is always the case in classic mode, which never refreshes
/// the quality cache (only enhanced selection writes it), so every link sits at
/// the default 1.0. Picking a winner there would be decided by the strict `>`
/// below, i.e. the lowest index: every retransmit and every keyframe-window
/// packet would go to link 0 whatever its window, in-flight count or operator
/// weight. Returning `None` hands those packets to the normal scheduler, which
/// is what the C srtla_send and Moblin do — a retransmit is scheduled like any
/// other packet. The same holds in enhanced mode when every link is equally
/// good: there is no best path to prefer, so the scheduler decides.
///
/// Links the scheduler has gated — stall-gated black holes, and links held out
/// for being late — are skipped, and that exclusion matters more here than
/// anywhere else. This override exists to put the *most* latency-sensitive
/// traffic (keyframes, and retransmits filling a hole the receiver is already
/// waiting on) on the best path; routing it onto a link that was just declared
/// too late to carry ordinary payload inverts the intent exactly.
///
/// The quality multiplier alone cannot be trusted to prevent that, because a
/// held-out link carries no unique payload and therefore accrues no NAKs — NAK
/// attribution runs through the sequence tracker, which never records duplicate
/// probes — so its multiplier decays to a pristine 1.0 while the link actually
/// carrying the stream absorbs every NAK. Left unchecked, the excluded link
/// wins this comparison *systematically*, not occasionally.
///
/// Links over their in-flight cap are skipped for a related reason. Enhanced
/// selection skips a capped link before it refreshes that link's quality cache,
/// so the multiplier stops updating while the link stays over the cap. The skip
/// here is unconditional, unlike in enhanced selection. When every link is
/// capped this returns `None` and the normal scheduler decides.
pub fn select_best_quality_idx(
    conns: &[crate::connection::SrtlaConnection],
    now_ms: u64,
) -> Option<usize> {
    let mut best_idx = None;
    let mut best_quality = f64::NEG_INFINITY;
    let mut first_quality: Option<f64> = None;
    let mut all_equal = true;
    let mut eligible = 0usize;

    for (i, conn) in conns.iter().enumerate() {
        if !conn.is_eligible_for_priority_override(now_ms)
            || crate::selection::enhanced::in_flight_cap_exceeded(conn)
        {
            continue;
        }
        let q = conn.quality_cache.multiplier;
        eligible += 1;
        match first_quality {
            None => first_quality = Some(q),
            Some(f) if f != q => all_equal = false,
            Some(_) => {}
        }
        if q > best_quality {
            best_quality = q;
            best_idx = Some(i);
        }
    }

    if eligible > 1 && all_equal {
        return None;
    }
    best_idx
}

/// The best-path override as the packet handler applies it: the link
/// [`select_best_quality_idx`] would pick, but only while quality scoring is
/// active (`ConfigSnapshot::effective_quality_enabled`).
///
/// Only enhanced selection with quality scoring on refreshes the quality cache.
/// In classic mode, and in enhanced mode with quality scoring off, the
/// multipliers are either the default 1.0 on every link or values frozen at
/// whatever they were when scoring stopped (a runtime switch to classic, or
/// `set_quality` turning it off). Ranking on them would override the scheduler
/// (and the operator's link weights) with stale data and pin every retransmit
/// and critical-window packet to one link, so in those cases this returns
/// `None` and the scheduler's choice stands.
pub fn select_best_path_override_idx(
    conns: &[crate::connection::SrtlaConnection],
    now_ms: u64,
    quality_active: bool,
) -> Option<usize> {
    if !quality_active {
        return None;
    }
    select_best_quality_idx(conns, now_ms)
}

/// The best link other than `lost_on` for a packet that `lost_on` lost, or
/// `None` if no other link may carry it.
///
/// The encoder resends what the receiver reported as lost. A link that has just
/// died still looks as good as before, so without this rule its resends go into
/// it again until the stall guard notices, and at a short SRT latency they are
/// then too late. A link over its in-flight cap still counts here: one more
/// packet costs it less than a second loss of the same packet costs the viewer.
pub fn select_resend_idx(
    conns: &[crate::connection::SrtlaConnection],
    lost_on: usize,
    now_ms: u64,
) -> Option<usize> {
    conns
        .iter()
        .enumerate()
        .filter(|(i, c)| *i != lost_on && c.is_eligible_for_priority_override(now_ms))
        .map(|(i, c)| (i, c.effective_base_score(now_ms)))
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(i, _)| i)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_critical_respects_deadline() {
        let w = CriticalWindow::new();
        assert!(!w.is_critical_now(100));
        w.force_window(500);
        assert!(w.is_critical_now(100));
        assert!(w.is_critical_now(499));
        assert!(!w.is_critical_now(500));
        assert!(!w.is_critical_now(501));
    }

    #[test]
    fn extend_to_is_monotonic() {
        let w = CriticalWindow::new();
        w.force_window(200);
        w.force_window(100); // older: ignored
        w.force_window(300); // newer: applied
        assert!(w.is_critical_now(250));
        assert!(w.is_critical_now(299));
        assert!(!w.is_critical_now(300));
        assert_eq!(w.windows_received(), 3);
    }

    #[test]
    fn open_window_within_the_cap_is_applied_as_sent() {
        let w = CriticalWindow::new();
        assert!(!w.open_window(10_000, 50));
        assert!(w.is_critical_now(10_049));
        assert!(!w.is_critical_now(10_050));
        assert_eq!(w.clamped_windows(), 0);
        assert_eq!(w.windows_received(), 1);
    }

    #[test]
    fn open_window_clamps_an_oversized_window() {
        let w = CriticalWindow::new();
        // u32::MAX ms is about 49.7 days: the largest window the wire format
        // can carry.
        assert!(w.open_window(10_000, u32::MAX as u64));
        assert!(w.is_critical_now(10_000 + MAX_WINDOW_MS - 1));
        assert!(!w.is_critical_now(10_000 + MAX_WINDOW_MS));
        assert_eq!(w.clamped_windows(), 1);
    }

    #[test]
    fn best_quality_idx_picks_highest() {
        use crate::test_helpers::create_test_connections;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conns = rt.block_on(create_test_connections(3));
        let now = crate::utils::now_ms();

        conns[0].quality_cache.multiplier = 0.8;
        conns[1].quality_cache.multiplier = 1.1;
        conns[2].quality_cache.multiplier = 0.95;

        assert_eq!(select_best_quality_idx(&conns, now), Some(1));
    }

    #[test]
    fn best_quality_idx_skips_disconnected() {
        use crate::test_helpers::create_test_connections;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conns = rt.block_on(create_test_connections(3));
        let now = crate::utils::now_ms();

        conns[0].quality_cache.multiplier = 0.8;
        conns[1].quality_cache.multiplier = 1.1;
        conns[1].connected = false; // best quality but disconnected
        conns[2].quality_cache.multiplier = 0.95;

        assert_eq!(select_best_quality_idx(&conns, now), Some(2));
    }

    #[test]
    fn best_quality_idx_empty() {
        let conns: Vec<crate::connection::SrtlaConnection> = vec![];
        assert_eq!(select_best_quality_idx(&conns, 0), None);
    }

    #[test]
    fn best_quality_idx_declines_when_every_link_has_the_default_multiplier() {
        use crate::test_helpers::create_test_connections;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let conns = rt.block_on(create_test_connections(3));
        let now = crate::utils::now_ms();

        // Classic mode never refreshes the quality cache, so every link sits
        // at the default multiplier. A winner here would be "lowest index",
        // which overrides the scheduler (and the operator's link weights) for
        // every retransmit and keyframe-window packet.
        assert!(conns.iter().all(|c| c.quality_cache.multiplier == 1.0));
        assert_eq!(select_best_quality_idx(&conns, now), None);
    }

    #[test]
    fn best_quality_idx_declines_on_a_tie_but_ranks_one_better_link() {
        use crate::test_helpers::create_test_connections;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conns = rt.block_on(create_test_connections(2));
        let now = crate::utils::now_ms();

        conns[0].quality_cache.multiplier = 0.9;
        conns[1].quality_cache.multiplier = 0.9;
        assert_eq!(select_best_quality_idx(&conns, now), None);

        // Enhanced mode with real quality information: the better link wins,
        // whatever its index.
        conns[1].quality_cache.multiplier = 1.1;
        assert_eq!(select_best_quality_idx(&conns, now), Some(1));
    }

    #[test]
    fn best_path_override_is_off_in_classic_mode_even_with_stale_multipliers() {
        use crate::config_snapshot::ConfigSnapshot;
        use crate::mode::SchedulingMode;
        use crate::test_helpers::create_test_connections;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conns = rt.block_on(create_test_connections(2));
        let now = crate::utils::now_ms();

        // Multipliers left unequal by enhanced selection before a runtime
        // switch to classic: no tie, so the quality ranking alone would pick
        // link 1.
        conns[0].quality_cache.multiplier = 0.6;
        conns[1].quality_cache.multiplier = 1.1;
        assert_eq!(select_best_quality_idx(&conns, now), Some(1));

        let classic = ConfigSnapshot {
            mode: SchedulingMode::Classic,
            ..ConfigSnapshot::default()
        };
        let enhanced = ConfigSnapshot::default();

        // Classic never consults the cache: the scheduler's choice stands.
        assert_eq!(
            select_best_path_override_idx(&conns, now, classic.effective_quality_enabled()),
            None
        );
        // Enhanced still prefers the better link.
        assert_eq!(
            select_best_path_override_idx(&conns, now, enhanced.effective_quality_enabled()),
            Some(1)
        );
    }

    #[test]
    fn best_path_override_is_off_in_enhanced_mode_with_quality_off() {
        use crate::config_snapshot::ConfigSnapshot;
        use crate::test_helpers::create_test_connections;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conns = rt.block_on(create_test_connections(2));
        let now = crate::utils::now_ms();

        // Multipliers frozen at unequal values when quality scoring was turned
        // off. Nothing refreshes them any more, so ranking on them would send
        // every critical packet to link 1 indefinitely.
        conns[0].quality_cache.multiplier = 0.6;
        conns[1].quality_cache.multiplier = 1.1;
        assert_eq!(select_best_quality_idx(&conns, now), Some(1));

        let enhanced_quality_off = ConfigSnapshot {
            quality_enabled: false,
            ..ConfigSnapshot::default()
        };
        assert_eq!(
            select_best_path_override_idx(
                &conns,
                now,
                enhanced_quality_off.effective_quality_enabled()
            ),
            None
        );
    }

    #[test]
    fn best_quality_idx_skips_links_held_out_of_the_rotation() {
        use crate::test_helpers::create_test_connections;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conns = rt.block_on(create_test_connections(3));
        let now = crate::utils::now_ms();

        // The held-out links have pristine quality precisely *because* they are
        // held out: carrying no unique payload, they accrue no NAKs, while the
        // link doing the work absorbs them all. Without the gate check they
        // would win the override and take the keyframes.
        conns[0].quality_cache.multiplier = 1.0;
        conns[0].stall_gated = true;
        conns[1].quality_cache.multiplier = 1.0;
        conns[1].quality_excluded = true;
        conns[2].quality_cache.multiplier = 0.4;

        assert_eq!(
            select_best_quality_idx(&conns, now),
            Some(2),
            "critical traffic must go to the link that is actually carrying, however battered, \
             not to one the scheduler just excluded"
        );
    }

    #[test]
    fn best_quality_idx_skips_links_over_their_in_flight_cap() {
        use crate::selection::enhanced::in_flight_cap_exceeded;
        use crate::test_helpers::create_test_connections;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conns = rt.block_on(create_test_connections(2));
        let now = crate::utils::now_ms();

        // Link 1 has the better multiplier, but it is over its in-flight cap,
        // so enhanced selection has stopped refreshing it. Link 0 has no rate
        // target yet and therefore no cap.
        conns[0].quality_cache.multiplier = 0.6;
        conns[1].quality_cache.multiplier = 1.1;
        conns[1].cc_target_bps = 1_000_000;
        conns[1].in_flight_packets = 100;

        assert!(in_flight_cap_exceeded(&conns[1]));
        assert!(!in_flight_cap_exceeded(&conns[0]));
        assert_eq!(select_best_quality_idx(&conns, now), Some(0));
    }

    #[test]
    fn best_quality_idx_declines_when_every_link_is_held_out() {
        use crate::test_helpers::create_test_connections;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conns = rt.block_on(create_test_connections(2));
        let now = crate::utils::now_ms();

        conns[0].stall_gated = true;
        conns[1].quality_excluded = true;

        // `None` hands the decision back to normal selection, which has its own
        // never-empty-the-pool guarantees. The override must not invent a
        // carrier here.
        assert_eq!(select_best_quality_idx(&conns, now), None);
    }

    #[test]
    fn a_resend_goes_to_the_best_other_link() {
        use crate::test_helpers::create_test_connections;
        use crate::utils::now_ms;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conns = rt.block_on(create_test_connections(3));
        let now = now_ms();
        conns[0].in_flight_packets = 0;
        conns[1].in_flight_packets = 20;
        conns[2].in_flight_packets = 5;
        assert_eq!(select_resend_idx(&conns, 0, now), Some(2));

        conns[2].stall_gated = true;
        assert_eq!(select_resend_idx(&conns, 0, now), Some(1));

        conns[1].connected = false;
        assert_eq!(select_resend_idx(&conns, 0, now), None);
    }
}
