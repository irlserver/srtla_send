//! Pure, hot-path configuration snapshot (core).
//!
//! Split out of `config` so the scheduler core can consume a config view without
//! the shell coupling that `DynamicConfig` carries (the control dispatcher and
//! `SharedStats`). The live `DynamicConfig::snapshot()` builds one of these once
//! per select iteration; this type depends only on `SchedulingMode`.

use crate::mode::SchedulingMode;

/// In-flight packet backlog at or above which a link is a stall candidate
/// under the `stall_deselect` guard (default on).
pub const STALL_MIN_IN_FLIGHT_PACKETS: i32 = 32;

/// How many data packets the receiver takes in on one link before it answers
/// with an SRTLA ACK (`RECV_ACK_INT` in `srtla_rec`). Any ten consecutive
/// packets a link delivers produce at least one ACK on that link.
pub const RECEIVER_ACK_INTERVAL_PACKETS: u32 = 10;

/// Payload packets a link may be handed after its last delivery proof before
/// it is a stall candidate, whatever its in-flight backlog.
///
/// The backlog alone cannot see a dead path at moderate rates: NAKs and
/// cumulative SRT ACKs, both of which reach the sender over the healthy links,
/// prune the dead link's packet log within a round trip, so its in-flight
/// count stays far below [`STALL_MIN_IN_FLIGHT_PACKETS`] while every packet it
/// carries is lost. This counter only resets on proof the link itself earned.
///
/// Five receiver ACK intervals. A live link earns an SRTLA ACK for every ten
/// packets it delivers and a keepalive echo once a second, so reaching this
/// count with [`STALL_UNPROVEN_STALE_FLOOR_MS`] elapsed takes a keepalive echo
/// and several SRTLA ACKs in a row going missing. With fewer, a link carrying
/// 15 to 30 packets/s with a few percent loss on both links could be held out
/// on one lost echo and two lost ACKs, because at that rate the count and the
/// floor are reached at about the same time. A dead link fills the count
/// sooner, because each loss it causes counts too (see [`STALL_LOSS_WEIGHT`]).
pub const STALL_MIN_UNPROVEN_SENDS: u32 = 5 * RECEIVER_ACK_INTERVAL_PACKETS;

/// How many more unproven sends a reported loss counts as, on a link that has
/// proven nothing since. A dead link loses every packet and a live one a few
/// percent, so this mostly speeds up the dead one. At 4, live links with 15 %
/// loss and 20 packets/s were held out again and again.
pub const STALL_LOSS_WEIGHT: u32 = 2;

/// Floor (ms) on the staleness window for the unproven-send arm of the stall
/// signal: one keepalive period plus half of one.
///
/// A link that carries little payload may have the keepalive echo as its only
/// steady proof, and echoes arrive a keepalive period apart plus round-trip
/// and timer jitter. A window equal to that period gated such links on jitter
/// alone. The margin matches [`STALL_REJOIN_PROOF_FLOOR_MS`], which judges a
/// held-out link on the same echoes. It costs about half a second of detection
/// against the 1 s RTT-scaled floor: a dead link is held out about 1.5 s after
/// its last proof. The backlog arm keeps the RTT-scaled window.
pub const STALL_UNPROVEN_STALE_FLOOR_MS: u64 = srtla_protocol::IDLE_TIME * 1000 + 500;

/// Time a burst of unproven sends must have had to draw feedback before it
/// counts: this multiple of the smoothed RTT, measured from the oldest
/// unproven send, and at least [`STALL_UNPROVEN_FEEDBACK_FLOOR_MS`]. One
/// round trip plus the same again for the receiver's ACK batching and jitter.
pub const STALL_UNPROVEN_FEEDBACK_RTT_MULT: u64 = 2;

/// Floor (ms) on that feedback time, for links with a very short or not yet
/// measured round trip.
pub const STALL_UNPROVEN_FEEDBACK_FLOOR_MS: u64 = 100;

/// Packets a link must have sent since its last SRTLA ACK before it can be
/// judged to deliver nothing (see `SrtlaConnection::delivers_nothing`).
///
/// Twice the receiver's ACK interval. A link that sent fewer may be live and
/// simply not have filled one ACK interval yet, so an idle or barely used link
/// is never judged by this.
pub const NO_DELIVERY_MIN_SENDS: u32 = 2 * RECEIVER_ACK_INTERVAL_PACKETS;

/// Least time (ms) since the link had sent that many before it is judged to
/// deliver nothing. Keepalive echoes do not count against it: a path can
/// echo keepalives and lose every data packet.
pub const NO_DELIVERY_MIN_MS: u64 = 2_000;

/// Multiple of the smoothed RTT the same wait is stretched to on a slow path,
/// so a link with a long round trip has time to answer first.
pub const NO_DELIVERY_RTT_MULT: u64 = 2;

/// Time (ms) between re-tests of a link that delivers nothing. A re-test is
/// one receiver ACK interval of duplicate probes in a row, so a path that
/// works again earns an SRTLA ACK within a round trip of the re-test. The
/// regular one-in-[`STALL_PROBE_ONE_IN_N`] cadence would need a thousand
/// packets of stream for the same ten arrivals.
pub const NO_DELIVERY_RETEST_MS: u64 = 5_000;

/// Ceiling (ms) on the delivery-proof staleness window under
/// `stall_deselect`. The effective window is RTT-adaptive —
/// `clamp(STALL_STALE_RTT_MULT x smoothed RTT, STALL_STALE_FLOOR_MS, this)` —
/// so a fast link is pulled within hundreds of ms of going dark instead of
/// always waiting the full ceiling; the reaction window is exactly the run of
/// packets that will arrive late (reorder holes) at the receiver. A link with
/// no RTT baseline yet falls back to the ceiling. Kept well below
/// `CONN_TIMEOUT` (5 s): deselect is a selection penalty ONLY, never a
/// liveness/timeout shortcut.
pub const STALL_ACK_STALE_MS: u64 = 3000;

/// Multiplier on smoothed RTT for the adaptive staleness window. Delivery
/// proof on a loaded link normally arrives every RTT (earned SRTLA ACKs), so
/// four missed round-trips is a strong stall signal without tripping on a
/// single lost ACK.
pub const STALL_STALE_RTT_MULT: u64 = 4;

/// Floor (ms) on the adaptive staleness window. Sits above the 400-800 ms
/// HARQ stalls that are routine on bonded cellular, so a normal
/// retransmission pause never gates a link.
pub const STALL_STALE_FLOOR_MS: u64 = 1000;

/// Floor (ms) on the freshness window a stall-latched link's delivery proof is
/// judged against while it serves its rejoin dwell. A latched link carries no
/// payload, so the only proof guaranteed to keep arriving is the keepalive
/// echo, once per `IDLE_TIME`. The bare staleness floor
/// ([`STALL_STALE_FLOOR_MS`]) equals that period, so judged on it each echo
/// lands just after the previous one went stale and a low-RTT link can never
/// finish its dwell. Half a housekeeping tick of headroom absorbs tick jitter
/// and RTT variation between consecutive echoes. Engaging the latch still uses
/// the bare staleness window.
pub const STALL_REJOIN_PROOF_FLOOR_MS: u64 = srtla_protocol::IDLE_TIME * 1000 + 500;

/// Rejoin dwell as a multiple of the effective staleness window. A gated link
/// must hold continuous fresh delivery proof this long before it rejoins the
/// rotation: quick to drop, conservative to rejoin, so a still-marginal link
/// cannot flap back in and re-glitch the stream.
pub const STALL_REJOIN_DWELL_MULT: u64 = 2;

/// Ceiling on the rejoin-dwell backoff multiplier (see
/// [`crate::connection::stall_rejoin_backoff_next`]). At the floor staleness
/// window this caps the wait between retries at ~32s: long enough that a
/// chronically failing link stops costing the stream a transition every few
/// seconds, short enough that a link recovering after a long outage is still
/// picked back up within a shot.
pub const STALL_REJOIN_BACKOFF_MAX: u32 = 16;

/// How long a rejoin must last, as a multiple of the effective staleness
/// window, to count as having held. Matches the base rejoin dwell
/// ([`STALL_REJOIN_DWELL_MULT`]) plus the drop dwell: anything shorter and the
/// link re-stalled inside the time it took to rejoin, which is the oscillation
/// the backoff exists to damp. Deliberately measured against the *base* dwell,
/// not the backed-off one, so the bar to clear does not rise with the penalty.
pub const STALL_REJOIN_PROBATION_MULT: u64 = STALL_REJOIN_DWELL_MULT + 1;

/// Size at which the outstanding-probe log starts expiring entries. A probe is
/// only removed by its own SRTLA ACK, which may never arrive, so the log needs
/// a bound. Well above the number a link can have outstanding at the 1-in-N
/// probe rate even at a multi-second RTT.
pub const PROBE_LOG_SOFT_CAP: usize = 128;

/// Age at which an unanswered probe is dropped from that log. Matches the
/// longest round trip the RTT estimator will accept: past it, no arriving ACK
/// could produce a usable measurement anyway.
pub const PROBE_LOG_MAX_AGE_MS: u64 = 10_000;

/// Share a link starts the post-rejoin ramp at, as a fraction of its natural
/// selection score. Non-zero so a rejoining link is always ranked (it must
/// carry *something* to reveal how it behaves under load), and comfortably
/// above the quality-gate penalty so a healthy rejoiner still outranks a link
/// that is actively failing.
pub const STALL_REJOIN_RAMP_FLOOR: f64 = 0.05;

/// Duplicate-probe rate on a stall-gated link: one copy of every Nth routed
/// data packet is also sent on each gated link. The copies are redundant (the
/// SRT receiver dedups by sequence number), so a late or lost probe cannot
/// stall the receiver buffer, but a delivered one earns the link an SRTLA ACK
/// — real data-sized delivery proof, where keepalives alone only prove the
/// path echoes 38-byte control frames. ~1% overhead at the default.
pub const STALL_PROBE_ONE_IN_N: u32 = 100;

/// Floor (ms) for the fast silence-pull window. A *loaded* link receives
/// SRTLA ACKs continuously, so total inbound silence this long with a full
/// backlog is abnormal on any sane path; an idle link is never pulled (its
/// only inbound is the 1 s keepalive echo, so gaps are normal there). The
/// pull is transient — it clears on the very next inbound byte — which is
/// why it may react an order of magnitude faster than the sticky latch.
pub const SILENCE_PULL_FLOOR_MS: u64 = 250;

/// Multiplier on smoothed RTT for the silence-pull window, so a satellite
/// path is not pulled for a silence that is shorter than its own round trip.
/// Capped at the effective staleness window — beyond that the latch owns
/// the decision.
pub const SILENCE_PULL_RTT_MULT: u64 = 2;

/// Unproven payload sends after which a link owes its receiver ACKs: four
/// receiver ACK intervals. The silence pull above never fires on a link whose
/// uplink alone has failed, because `srtla_rec` sends SRT ACKs and NAKs on
/// every link and those keep refreshing its inbound liveness. What such a link
/// stops getting is its *own* SRTLA ACKs. The count restarts at a proof that
/// can land anywhere in the receiver's ten-packet ACK cycle, so the next ACK
/// may be due within a few sends: four intervals means at least three ACKs in
/// a row went missing. Three intervals (two in a row) pulled live links with
/// 10 % loss on their packets and their ACKs (see
/// `both_lossy_links_at_low_rates_keep_their_place`).
pub const UNACKED_PULL_MIN_UNPROVEN_SENDS: u32 = 4 * RECEIVER_ACK_INTERVAL_PACKETS;

/// Floor (ms) on how long after that send the last of those ACKs may be late
/// before the link is pulled (see [`UNACKED_PULL_JITTER_MULT`]).
pub const UNACKED_PULL_FLOOR_MS: u64 = 150;

/// The wait is the link's smoothed RTT plus this many times its RTT jitter
/// (the mean absolute difference between successive samples), at least
/// [`UNACKED_PULL_FLOOR_MS`]. Judged on each link's own RTT, so a link that is
/// steadily 150 ms slower than its siblings waits that much longer.
pub const UNACKED_PULL_JITTER_MULT: f64 = 4.0;

/// Duplicate-probe cadence on a link pulled for missing ACKs: one in this many
/// routed packets. Higher than [`STALL_PROBE_ONE_IN_N`] so that a link pulled
/// by mistake earns its next SRTLA ACK (one per ten packets received) within a
/// fraction of a second instead of waiting for its keepalive echo. The pull
/// lasts until then, so the extra copies cost little.
pub const UNACKED_PULL_PROBE_ONE_IN_N: u32 = 10;

/// Default per-link liveness timeout (ms): silence past this tears the link
/// down for re-registration. Matches the classic `CONN_TIMEOUT` behavior;
/// runtime-tunable so an operator (or belacoder, which knows the SRT latency
/// budget) can scale it to `max(default, 2 x latency)` — tearing down a link
/// the receiver buffer could have ridden out trades a warm resume for a cold
/// re-handshake.
pub const CONN_TIMEOUT_MS: u64 = srtla_protocol::CONN_TIMEOUT * 1000;

/// Clamp bounds for the runtime-configurable liveness timeout. The floor
/// keeps a misconfigured client from turning every RTT spike into a
/// teardown; the ceiling keeps a dead link from squatting its slot.
pub const CONN_TIMEOUT_MS_MIN: u64 = 1_000;
pub const CONN_TIMEOUT_MS_MAX: u64 = 60_000;

/// Snapshot of configuration for efficient hot-path access.
/// Call `DynamicConfig::snapshot()` once per select iteration to avoid
/// multiple atomic loads per packet in the hot path.
#[derive(Clone, Copy, Debug)]
pub struct ConfigSnapshot {
    pub mode: SchedulingMode,
    pub quality_enabled: bool,
    /// Stalled-link deselect (default ON). On, the selection layer excludes a
    /// link whose in-flight backlog is high while its last delivery proof has
    /// gone stale, provided at least one healthier link can carry the traffic.
    /// Off (`--no-stall-deselect`), selection is byte-for-byte unchanged.
    pub stall_deselect: bool,
    /// In-flight threshold for `stall_deselect` (default [`STALL_MIN_IN_FLIGHT_PACKETS`]).
    pub stall_min_in_flight: i32,
    /// Ceiling in ms on the RTT-adaptive delivery-proof staleness window for
    /// `stall_deselect` (default [`STALL_ACK_STALE_MS`]; see
    /// [`SrtlaConnection::effective_stall_stale_ms`](crate::connection::SrtlaConnection::effective_stall_stale_ms)).
    pub stall_ack_stale_ms: u64,
    /// Per-link liveness timeout in ms (default [`CONN_TIMEOUT_MS`]). Silence
    /// past this tears the link down and re-registers it.
    pub conn_timeout_ms: u64,
    /// One-way delivery budget in ms: the TSBPD receive delay the far-end SRT
    /// listener declared in its handshake response, so the deadline a packet on
    /// any link has to beat. Zero until the handshake crosses (and on a peer
    /// that runs without TSBPD), in which case consumers fall back to
    /// estimating a budget from their own RTT samples.
    pub negotiated_latency_ms: u32,
}

impl Default for ConfigSnapshot {
    fn default() -> Self {
        Self {
            mode: SchedulingMode::Enhanced,
            quality_enabled: true,
            stall_deselect: true,
            stall_min_in_flight: STALL_MIN_IN_FLIGHT_PACKETS,
            stall_ack_stale_ms: STALL_ACK_STALE_MS,
            conn_timeout_ms: CONN_TIMEOUT_MS,
            negotiated_latency_ms: 0,
        }
    }
}

impl ConfigSnapshot {
    /// Check if quality scoring is effective for the current mode.
    /// Quality scoring only applies to enhanced mode.
    #[inline]
    pub fn effective_quality_enabled(&self) -> bool {
        self.quality_enabled && !self.mode.is_classic()
    }
}
