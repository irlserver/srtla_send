//! Weak-link classifier.
//!
//! Computes a per-connection `weak: bool` flag using a three-tier delay
//! cascade and entering/leaving thresholds with hysteresis. The result is
//! consumed by Enhanced selection as an admission gate (a weak link's
//! routing score is crushed but the link stays rankable).
//!
//! ## Algorithm
//!
//! 1. Establish a per-stream max delay budget. Preferably the receive
//!    buffer the SRT peer declared in its handshake, doubled onto the
//!    round-trip scale the tiers are compared on; failing that (no
//!    handshake seen yet, or a peer without TSBPD) derive one locally as
//!    `max(longest_rtt * 3, 500ms)` capped at `5000ms`.
//! 2. Three delay tiers: `best = 40%`, `safe = 50%`, `max = 60%` of the
//!    estimate, capped at 2.5s / 2.5s / 5s.
//! 3. Bucket each link's recent throughput by which tier its RTT meets.
//!    Pick the tightest tier where >=85% of throughput still fits, with
//!    a 50%/25% cascade fallback for degraded conditions.
//! 4. Mark a link weak if either:
//!    - its RTT exceeds the chosen tier (high latency) or a standing
//!      queue is forming, sustained for `WEAK_SUSTAIN_TICKS` consecutive
//!      housekeeping ticks. Both signals flip on a single evaluation, so
//!      the streak latch filters one-tick (~1s) blips before the gate
//!      demotes routing weight, or
//!    - it was given data and none of it arrived (see
//!      `SrtlaConnection::delivers_nothing`). Keepalive echoes cannot clear
//!      this, because a path can echo them and lose every data packet. It is
//!      held off unique payload like a late link and gets duplicate probes, and
//!      the first SRTLA ACK on it clears the verdict, or
//!    - its share of total throughput stays below the entering
//!      threshold for `SHARE_SUSTAIN_TICKS` ticks while its path is at
//!      least half full. Once weak, the link stays weak until its share
//!      rises above the (much higher) leaving threshold or a probation
//!      re-test clears it.
//!
//! ## Tuning
//!
//! Numbers below are starting points picked to be conservative. Real-
//! world soak data may suggest retuning.
//!
//! - **Tier ratios 40/50/60% with 2.5/2.5/5s caps**: physical
//!   proportions of an estimated budget.
//! - **Bandwidth-share cutoffs 85/50/25%**: same.
//! - **Entering threshold = 0.25 / N of fair share**: a link delivering
//!   less than a quarter of its expected share is suspect.
//! - **Leaving threshold = 0.75 / N of fair share**: to clear weak
//!   status, a link must approach fair share. **3x hysteresis ratio**
//!   between enter and leave keeps marginal links from flapping.

use rustc_hash::FxHashMap;

use crate::connection::SrtlaConnection;

/// Cap on `target_best_delay_ms` and `target_safe_delay_ms`.
const TARGET_BEST_SAFE_CAP_MS: u32 = 2500;
/// Cap on `target_max_delay_ms`.
const TARGET_MAX_CAP_MS: u32 = 5000;

/// Estimate-from-RTT multiplier when no peer-side budget is available.
const RTT_TO_DELAY_BUDGET_MULT: f64 = 3.0;
/// Floor for the derived budget — prevents pathological ramp on tiny RTTs.
const MIN_BUDGET_MS: u32 = 500;
/// Hard upper bound on the derived budget.
const MAX_BUDGET_MS: u32 = 5000;

/// Ceiling on a budget taken from the peer's declared receive buffer. Well
/// above any real SRT latency, and above the largest round trip the RTT
/// estimator will accept, so past here a bigger budget cannot change a verdict
/// — it exists only to bound a garbage or hostile value, not to tune anything.
/// [`MAX_BUDGET_MS`] deliberately does not apply: that one bounds an estimate
/// derived from our own RTT, and clamping a measured buffer down to it would
/// make every latency above ~2.5s look identical.
const MAX_NEGOTIATED_BUDGET_MS: u32 = 20_000;

/// Bandwidth-share cutoffs for tier selection.
const SHARE_85_PERMILLE: u64 = 850;
const SHARE_50_PERMILLE: u64 = 500;
const SHARE_25_PERMILLE: u64 = 250;

/// Entering / leaving thresholds expressed as a permille of fair share.
/// `enter_share = fair * 0.25`; `leave_share = fair * 0.75`, 3× hysteresis
/// ratio. A link's fair share is its operator weight's part of the weights of
/// all connected links (`1000 / n_links` when no link is weighted), so a link
/// the operator asked to carry less is measured against the smaller share it
/// is meant to carry, not flagged weak for following the weights.
const ENTER_FAIR_SHARE_NUMERATOR: u64 = 250;
const LEAVE_FAIR_SHARE_NUMERATOR: u64 = 750;

/// Below this total throughput, classification is bypassed and every
/// connected link is treated as not-weak (we don't have enough signal).
const MIN_TOTAL_BPS_FOR_CLASSIFICATION: f64 = 100_000.0;

/// Consecutive housekeeping ticks a delay signal (`HighRtt` /
/// `QueueBuilding`) must persist before the link is marked weak. The
/// housekeeping loop runs once per second, so 2 ticks ≈ 2s: long enough
/// to filter a single one-second RTT/queue blip, short enough to demote a
/// genuinely congesting link well before it hurts. A real collapse holds
/// the signal for many seconds, so reaction speed is unaffected. Do not
/// raise above 3.
const WEAK_SUSTAIN_TICKS: u32 = 2;

/// Ticks a link with a full path must carry too small a share before it is
/// flagged for it.
const SHARE_SUSTAIN_TICKS: u32 = 3;

/// After a link has been continuously share-weak (LowShare/NoTraffic) for
/// this many housekeeping ticks (~1Hz, so ~15s), force a probation re-test.
/// Delay- and loss-driven weakness are exempt: those self-clear from live
/// RTT/loss without needing traffic, so they can't latch.
const PROBATION_INTERVAL_TICKS: u32 = 15;

/// Length of the probation re-test window in ticks (~3s). The link is
/// treated as not-weak for this long so selection routes it real traffic and
/// it can re-prove its throughput share. A link that is genuinely bad still
/// stays gated by the independent `loss_degraded` / delay gates even inside
/// this window, so probation only ever re-tests marginal-but-usable links.
///
/// NOTE: both probation constants are starting points. Validate the window
/// length in the network-sim harness before treating them as final: too
/// short and a recovered link can't accrue enough share to clear the
/// entering threshold; too long and a genuinely starved link draws traffic
/// it can't use.
const PROBATION_WINDOW_TICKS: u32 = 3;

/// Ceiling on the probation-interval multiplier (see
/// [`probation_backoff_next`]). At [`PROBATION_INTERVAL_TICKS`] this caps the
/// gap between re-tests at ~4 minutes.
const PROBATION_BACKOFF_MAX: u32 = 16;

/// Multiplier on [`PROBATION_INTERVAL_TICKS`] to use for the *next* re-test,
/// given the multiplier that produced the window being armed now.
///
/// A held-out link carries almost nothing, so it drains: its queue empties and
/// its RTT collapses to whatever an idle path measures, regardless of what it
/// can actually sustain under load. Nothing about being gated tells us the link
/// recovered, yet the fixed interval re-tested it on a timer forever — a link
/// that genuinely cannot carry its share took a full [`PROBATION_WINDOW_TICKS`]
/// of unique payload every [`PROBATION_INTERVAL_TICKS`], indefinitely, each
/// window costing a routing transition and the receiver a reorder gap.
///
/// Doubling the wait every time a re-test fails to hold turns that permanent
/// oscillation into an occasional probe: the link is still retried, just far
/// enough apart that the stream stops paying for it. Callers reset to 1 the
/// moment a re-test *does* hold, so a link recovering from a transient dip is
/// never penalised. 0 and 1 both mean "no backoff yet".
#[inline]
fn probation_backoff_next(backoff: u32) -> u32 {
    let doubled = if backoff <= 1 {
        2
    } else {
        backoff.saturating_mul(2)
    };
    doubled.min(PROBATION_BACKOFF_MAX)
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum WeakReason {
    /// Link passed all checks. Not weak.
    Healthy,
    /// Link's RTT exceeds the chosen delay tier.
    HighRtt,
    /// Link's RTT is still within tier but a standing queue is forming
    /// (jitter-immune delay gradient). Early warning before HighRtt.
    QueueBuilding,
    /// Link is connected but delivered no traffic in the window.
    NoTraffic,
    /// Link's throughput share is below the entering threshold (or, if
    /// previously weak, below the leaving threshold).
    LowShare,
    /// Link was given data and the receiver reported none of it arrived.
    NoDelivery,
    /// Total throughput below the classification floor — every link
    /// reported as not-weak.
    Bypassed,
}

impl WeakReason {
    /// Whether this verdict is about *delay* — the link is late, or delivers
    /// nothing at all, not merely under-used. Selection treats the two
    /// differently: a late link must not carry unique payload at all (its
    /// packets are what stalls the receiver's reorder buffer), while an
    /// under-used one is kept on a small share of real traffic, which is how
    /// it earns back the throughput share that clears the verdict.
    #[inline(always)]
    pub fn is_delay(self) -> bool {
        matches!(
            self,
            WeakReason::HighRtt | WeakReason::QueueBuilding | WeakReason::NoDelivery
        )
    }
}

#[derive(Clone, Debug)]
pub struct LinkClassification {
    pub conn_id: u64,
    pub weak: bool,
    pub reason: WeakReason,
    /// Throughput share in permille of total (0..=1000).
    pub share_permille: u32,
    /// Threshold the share was checked against (permille).
    pub threshold_permille: u32,
}

#[derive(Clone, Debug)]
pub struct ClassificationResult {
    /// Delay tier the cascade chose this run (ms). Zero when classification was bypassed.
    pub selected_delay_ms: u32,
    /// Estimated max delay budget the tiers were derived from.
    pub estimated_max_delay_ms: u32,
    pub per_link: Vec<LinkClassification>,
}

#[derive(Copy, Clone, Default)]
struct LinkFilterState {
    prev_weak: bool,
    delay_weak_streak: u32,
    /// Consecutive ticks a link with a full path carried too small a share.
    low_share_streak: u32,
    /// The link was flagged for its share on the previous tick, not for delay.
    prev_share_weak: bool,
    /// Consecutive ticks a link has been share-weak (LowShare/NoTraffic),
    /// used to trigger a probation re-test once it exceeds
    /// `PROBATION_INTERVAL_TICKS`.
    weak_streak: u32,
    /// Remaining forced not-weak ticks for a link currently inside a
    /// probation re-test window.
    probation_ticks: u32,
    /// Multiplier applied to `PROBATION_INTERVAL_TICKS` before the next
    /// re-test, doubled per failed window and reset once one holds. 0 and 1
    /// both mean 1x — see [`probation_backoff_next`].
    probation_backoff: u32,
}

/// Stateful filter: tracks per-connection hysteresis, consecutive-tick delay
/// streaks, and probation state in a single `FxHashMap` updated in-place.
#[derive(Default)]
pub struct WeakLinkFilter {
    state: FxHashMap<u64, LinkFilterState>,
}

impl WeakLinkFilter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Classify every link for this tick.
    ///
    /// `negotiated_latency_ms` is the receive buffer the SRT peer declared in
    /// its handshake, or 0 if it has not crossed yet — see
    /// [`delay_budget_ms`] for how the tiers are cut from it.
    pub fn classify(
        &mut self,
        conns: &[SrtlaConnection],
        negotiated_latency_ms: u32,
        now_ms: u64,
    ) -> ClassificationResult {
        let mut per_link: Vec<LinkClassification> = Vec::with_capacity(conns.len());

        // First pass: gather signals from connected links.
        let mut total_bps: f64 = 0.0;
        let mut longest_rtt_ms: u32 = 0;
        let mut connected_count: usize = 0;
        let mut weight_sum: u64 = 0;

        for conn in conns {
            if !conn.connected {
                continue;
            }
            let t = conn.telemetry(0);
            connected_count += 1;
            weight_sum += u64::from(conn.link_weight.max(1));

            total_bps += t.bitrate_bps.max(0.0);
            let rtt_ms = t.rtt_ms as u32;
            if rtt_ms > longest_rtt_ms {
                longest_rtt_ms = rtt_ms;
            }
        }

        // Below the floor — bypass classification, mark everything healthy.
        if total_bps < MIN_TOTAL_BPS_FOR_CLASSIFICATION || connected_count == 0 {
            for conn in conns {
                per_link.push(LinkClassification {
                    conn_id: conn.conn_id,
                    weak: false,
                    reason: WeakReason::Bypassed,
                    share_permille: 0,
                    threshold_permille: 0,
                });
            }
            // Reset hysteresis history so we don't carry stale weak flags
            // across an idle period.
            self.state.clear();
            return ClassificationResult {
                selected_delay_ms: 0,
                estimated_max_delay_ms: 0,
                per_link,
            };
        }

        let estimated_max_delay_ms = delay_budget_ms(negotiated_latency_ms, longest_rtt_ms);
        let target_best = target_best_delay_ms(estimated_max_delay_ms);
        let target_safe = target_safe_delay_ms(estimated_max_delay_ms);
        let target_max = target_max_delay_ms(estimated_max_delay_ms);

        // Second pass: bucket throughput by tier.
        let mut bytes_per_sec_best: f64 = 0.0;
        let mut bytes_per_sec_safe: f64 = 0.0;
        let mut bytes_per_sec_max: f64 = 0.0;
        for conn in conns {
            if !conn.connected {
                continue;
            }
            let t = conn.telemetry(0);
            let bps = t.bitrate_bps.max(0.0);
            let rtt_ms = t.rtt_ms as u32;
            if rtt_ms <= target_best {
                bytes_per_sec_best += bps;
            }
            if rtt_ms <= target_safe {
                bytes_per_sec_safe += bps;
            }
            if rtt_ms <= target_max {
                bytes_per_sec_max += bps;
            }
        }

        let selected_delay = pick_tier(
            total_bps,
            bytes_per_sec_best,
            bytes_per_sec_safe,
            bytes_per_sec_max,
            target_best,
            target_safe,
            target_max,
        );

        // Third pass: classify each link.
        let weight_sum = weight_sum.max(1);

        for conn in conns {
            if !conn.connected {
                per_link.push(LinkClassification {
                    conn_id: conn.conn_id,
                    weak: false,
                    reason: WeakReason::Healthy,
                    share_permille: 0,
                    threshold_permille: 0,
                });
                continue;
            }

            let t = conn.telemetry(0);
            let rtt_ms = t.rtt_ms as u32;
            let bps = t.bitrate_bps.max(0.0);
            let share_permille = if total_bps > 0.0 {
                ((bps * 1000.0) / total_bps).clamp(0.0, 1000.0) as u32
            } else {
                0
            };

            let weight = u64::from(conn.link_weight.max(1));
            // The share is of what the scheduler sent. A link with room on its
            // path (less than half its in-flight cap in use) carries little
            // because nothing was put on it, not because it cannot carry
            // more, so its share says nothing about the link. Flagging it
            // would crush its score and keep it idle: the second link to
            // register would never be used. A link that is given work and
            // still carries little fills its path, and is judged then. Once
            // flagged it has room because it is held back, so room does not
            // clear the flag: its share or a probation re-test does.
            let has_room = conn.packets_on_path().saturating_mul(2) < conn.in_flight_cap();
            let enter_threshold_permille =
                (ENTER_FAIR_SHARE_NUMERATOR * weight / weight_sum) as u32;
            let leave_threshold_permille =
                (LEAVE_FAIR_SHARE_NUMERATOR * weight / weight_sum) as u32;
            let entry = self.state.entry(conn.conn_id).or_default();
            let was_weak = entry.prev_weak;
            let threshold = if was_weak {
                leave_threshold_permille
            } else {
                enter_threshold_permille
            };

            // Delay signals (RTT over tier, or a forming queue) flip on a
            // single evaluation, so gate them behind a consecutive-tick
            // streak. Count up while a delay signal is active, reset to 0
            // the moment it clears; only mark weak once the streak reaches
            // WEAK_SUSTAIN_TICKS, filtering one-tick blips.
            let delay_signal = if rtt_ms > selected_delay {
                Some(WeakReason::HighRtt)
            } else if t.queue_building_suspected {
                Some(WeakReason::QueueBuilding)
            } else {
                None
            };
            let delay_streak = if delay_signal.is_some() {
                entry.delay_weak_streak.saturating_add(1)
            } else {
                0
            };
            entry.delay_weak_streak = delay_streak;
            let delay_weak = delay_streak >= WEAK_SUSTAIN_TICKS;

            // The same for a small share, counted only while the path is full: a
            // link that starts, or that just got work, fills its small cap for
            // a moment before its share shows.
            let low_share_streak = if !has_room && share_permille < threshold {
                entry.low_share_streak.saturating_add(1)
            } else {
                0
            };
            entry.low_share_streak = low_share_streak;

            let no_delivery = conn.delivers_nothing(now_ms);
            let (weak, reason) = if no_delivery {
                // No streak: the condition already spans seconds of sends.
                (true, WeakReason::NoDelivery)
            } else if delay_weak {
                // Sustained: keep it rankable (the gate crushes score but
                // never removes), so this only de-prioritises.
                (true, delay_signal.unwrap())
            } else if !entry.prev_share_weak && low_share_streak < SHARE_SUSTAIN_TICKS {
                (false, WeakReason::Healthy)
            } else if bps == 0.0 {
                (true, WeakReason::NoTraffic)
            } else if was_weak && share_permille < leave_threshold_permille {
                // Stays weak until share clears the leaving threshold.
                (true, WeakReason::LowShare)
            } else if !was_weak && share_permille < enter_threshold_permille {
                (true, WeakReason::LowShare)
            } else {
                (false, WeakReason::Healthy)
            };

            // Probation re-test — breaks the share-starvation latch (R1).
            let share_weak = weak && matches!(reason, WeakReason::LowShare | WeakReason::NoTraffic);
            let mut probation = entry.probation_ticks;
            let mut streak = entry.weak_streak;
            let mut backoff = entry.probation_backoff;
            let (weak, reason) = if probation > 0 && (delay_weak || no_delivery) {
                probation = 0;
                streak = 0;
                (weak, reason)
            } else if probation > 0 {
                probation -= 1;
                streak = 0;
                (false, WeakReason::Healthy)
            } else if share_weak {
                streak = streak.saturating_add(1);
                let interval = PROBATION_INTERVAL_TICKS.saturating_mul(backoff.max(1));
                if streak >= interval {
                    // Arm the window; this trigger tick stays gated, the next
                    // PROBATION_WINDOW_TICKS ticks are forced not-weak.
                    streak = 0;
                    probation = PROBATION_WINDOW_TICKS;
                    backoff = probation_backoff_next(backoff);
                }
                (weak, reason)
            } else {
                streak = 0;
                if !weak {
                    backoff = 1;
                }
                (weak, reason)
            };
            entry.weak_streak = streak;
            entry.probation_ticks = probation;
            entry.probation_backoff = backoff;
            entry.prev_weak = weak;
            entry.prev_share_weak =
                weak && matches!(reason, WeakReason::LowShare | WeakReason::NoTraffic);

            per_link.push(LinkClassification {
                conn_id: conn.conn_id,
                weak,
                reason,
                share_permille,
                threshold_permille: threshold,
            });
            // Suppress unused-variable warning when consumers ignore rtt_ms.
            let _ = rtt_ms;
        }

        self.state
            .retain(|&id, _| conns.iter().any(|c| c.connected && c.conn_id == id));
        ClassificationResult {
            selected_delay_ms: selected_delay,
            estimated_max_delay_ms,
            per_link,
        }
    }
}

fn derive_max_delay_budget(longest_rtt_ms: u32) -> u32 {
    let raw = (longest_rtt_ms as f64 * RTT_TO_DELAY_BUDGET_MULT) as u32;
    raw.clamp(MIN_BUDGET_MS, MAX_BUDGET_MS)
}

/// The delay budget the tiers are cut from, preferring the peer's declared
/// receive buffer over an estimate derived from our own RTT.
///
/// The tiers are compared against *round trips*, so a one-way deadline has to
/// be doubled to sit on the same scale. `target_max` is 60% of what comes back,
/// which then means a link is late once its one-way delay eats 60% of the
/// receiver's buffer — leaving the rest for jitter and retransmission, which is
/// what the tier ratios were chosen to express in the first place.
///
/// `negotiated_latency_ms == 0` means the peer never told us (no handshake yet,
/// or a peer running without TSBPD), and the RTT estimate stands. Note that at
/// a large declared buffer [`TARGET_BEST_SAFE_CAP_MS`] collapses the best and
/// safe tiers onto each other; the cascade degrades to two tiers rather than
/// three, which costs granularity but no correctness.
fn delay_budget_ms(negotiated_latency_ms: u32, longest_rtt_ms: u32) -> u32 {
    if negotiated_latency_ms == 0 {
        return derive_max_delay_budget(longest_rtt_ms);
    }
    negotiated_latency_ms
        .saturating_mul(2)
        .clamp(MIN_BUDGET_MS, MAX_NEGOTIATED_BUDGET_MS)
}

fn target_best_delay_ms(est_ms: u32) -> u32 {
    ((est_ms as u64 * 40) / 100).min(TARGET_BEST_SAFE_CAP_MS as u64) as u32
}

fn target_safe_delay_ms(est_ms: u32) -> u32 {
    ((est_ms as u64 * 50) / 100).min(TARGET_BEST_SAFE_CAP_MS as u64) as u32
}

fn target_max_delay_ms(est_ms: u32) -> u32 {
    ((est_ms as u64 * 60) / 100).min(TARGET_MAX_CAP_MS as u64) as u32
}

fn pick_tier(
    total_bps: f64,
    best_bps: f64,
    safe_bps: f64,
    max_bps: f64,
    best_delay: u32,
    safe_delay: u32,
    max_delay: u32,
) -> u32 {
    // Permille shares of total in each bucket.
    let best_pm = ((best_bps * 1000.0) / total_bps) as u64;
    let safe_pm = ((safe_bps * 1000.0) / total_bps) as u64;
    let max_pm = ((max_bps * 1000.0) / total_bps) as u64;

    if best_pm > SHARE_85_PERMILLE {
        return best_delay;
    }
    if safe_pm > SHARE_85_PERMILLE {
        return safe_delay;
    }
    if max_pm > SHARE_85_PERMILLE {
        // Degraded — fall through to 50%/25% cascade.
        if best_pm > SHARE_50_PERMILLE {
            return best_delay;
        }
        if safe_pm > SHARE_50_PERMILLE {
            return safe_delay;
        }
        if max_pm > SHARE_50_PERMILLE {
            return max_delay;
        }
        if best_pm > SHARE_25_PERMILLE {
            return best_delay;
        }
        if safe_pm > SHARE_25_PERMILLE {
            return safe_delay;
        }
        return max_delay;
    }
    max_delay
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_tier_math() {
        assert_eq!(target_best_delay_ms(1000), 400);
        assert_eq!(target_safe_delay_ms(1000), 500);
        assert_eq!(target_max_delay_ms(1000), 600);

        // Caps
        assert_eq!(target_best_delay_ms(10_000), TARGET_BEST_SAFE_CAP_MS);
        assert_eq!(target_safe_delay_ms(10_000), TARGET_BEST_SAFE_CAP_MS);
        assert_eq!(target_max_delay_ms(10_000), TARGET_MAX_CAP_MS);
    }

    #[test]
    fn budget_floor_and_ceiling() {
        assert_eq!(derive_max_delay_budget(50), MIN_BUDGET_MS);
        assert_eq!(derive_max_delay_budget(2000), MAX_BUDGET_MS);
        assert_eq!(derive_max_delay_budget(500), 1500);
    }

    #[test]
    fn the_peers_declared_buffer_wins_over_the_rtt_estimate() {
        // A 4s receive buffer is an 8s round-trip budget, whatever our own RTT
        // happens to be. Left to the estimate, a 200ms link would have produced
        // a 600ms budget and judged everything against that.
        assert_eq!(delay_budget_ms(4000, 200), 8000);
        assert_eq!(derive_max_delay_budget(200), 600);

        // Nothing declared: the estimate still stands.
        assert_eq!(delay_budget_ms(0, 500), derive_max_delay_budget(500));

        // The estimate's own ceiling must not apply here — clamping a declared
        // buffer to it would make every latency above 2.5s indistinguishable.
        assert!(delay_budget_ms(4000, 200) > MAX_BUDGET_MS);
    }

    #[test]
    fn a_declared_buffer_is_bounded_at_both_ends() {
        // These 16 bits come off the network. A nonsense-small value would mark
        // every link late; a nonsense-large one is just noise past the point
        // the RTT estimator can produce a sample that fails any tier.
        assert_eq!(delay_budget_ms(10, 200), MIN_BUDGET_MS);
        assert_eq!(
            delay_budget_ms(u16::MAX as u32, 200),
            MAX_NEGOTIATED_BUDGET_MS
        );
    }

    #[test]
    fn a_link_that_delivers_nothing_is_held_off_payload_until_an_ack() {
        // Both links carry the same rate, so the share check sees nothing wrong
        // with link 1. Its receiver reports are what show it delivers nothing.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conns = rt.block_on(crate::test_helpers::create_test_connections(2));
        for c in conns.iter_mut() {
            c.bitrate.current_bitrate_bps = 1_000_000.0;
            set_rtt(c, 50.0);
        }
        let dead = conns[1].conn_id;
        let now = 100_000;
        conns[1].undelivered_sends = 2 * crate::config_snapshot::RECEIVER_ACK_INTERVAL_PACKETS;
        conns[1].first_undelivered_send_ms = now - 1_000;

        let mut filter = WeakLinkFilter::new();
        let (weak, _) = verdict(&filter.classify(&conns, 0, now), dead);
        assert!(!weak, "a second is too soon to tell");

        let (weak, reason) = verdict(&filter.classify(&conns, 0, now + 1_000), dead);
        assert!(weak);
        assert_eq!(reason, WeakReason::NoDelivery);
        assert!(reason.is_delay(), "it must take no unique payload");

        // No probation re-test and no streak run out lifts it.
        for tick in 2..=40 {
            let (weak, reason) = verdict(&filter.classify(&conns, 0, now + tick * 1_000), dead);
            assert!(weak && reason == WeakReason::NoDelivery, "tick {tick}");
        }

        // An SRTLA ACK on the link does.
        conns[1].note_srtla_ack_arrival(&[1], now + 41_000);
        let (weak, _) = verdict(&filter.classify(&conns, 0, now + 41_000), dead);
        assert!(!weak);
    }

    #[test]
    fn a_link_is_late_against_the_real_buffer_not_the_guess() {
        // Two links at 900ms and 50ms. The estimate derives its budget from the
        // *longest* RTT — 3 x 900 = 2700, max tier 1620 — so the slow link
        // clears a bar it set itself. What decides whether 900ms is too slow is
        // how long the receiver will actually wait.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conns = rt.block_on(crate::test_helpers::create_test_connections(2));
        conns[0].bitrate.current_bitrate_bps = 1_000_000.0;
        set_rtt(&mut conns[0], 50.0);
        conns[1].bitrate.current_bitrate_bps = 1_000_000.0;
        set_rtt(&mut conns[1], 900.0);
        let slow = conns[1].conn_id;

        // Guessing: the slow link sets its own bar and passes.
        let mut filter = WeakLinkFilter::new();
        for _ in 0..=WEAK_SUSTAIN_TICKS {
            filter.classify(&conns, 0, 0);
        }
        let (weak, _) = verdict(&filter.classify(&conns, 0, 0), slow);
        assert!(!weak, "the RTT estimate cannot see that 900ms is too slow");

        // A 500ms receive buffer: budget 1000, max tier 600. 900ms of round
        // trip is 450ms one way, most of the buffer gone before a
        // retransmission is even possible.
        let mut filter = WeakLinkFilter::new();
        for _ in 0..=WEAK_SUSTAIN_TICKS {
            filter.classify(&conns, 500, 0);
        }
        let (weak, reason) = verdict(&filter.classify(&conns, 500, 0), slow);
        assert!(weak, "a link that busts the real buffer must be weak");
        assert_eq!(reason, WeakReason::HighRtt);

        // A 4s buffer over the same links: 900ms is comfortably inside it.
        let mut filter = WeakLinkFilter::new();
        for _ in 0..=WEAK_SUSTAIN_TICKS {
            filter.classify(&conns, 4000, 0);
        }
        let (weak, _) = verdict(&filter.classify(&conns, 4000, 0), slow);
        assert!(!weak, "a generous buffer must not condemn the same link");
    }

    #[test]
    fn pick_tier_picks_best_when_85pct_fits() {
        let tier = pick_tier(1000.0, 900.0, 950.0, 1000.0, 100, 200, 300);
        assert_eq!(tier, 100);
    }

    #[test]
    fn pick_tier_falls_back_to_safe() {
        let tier = pick_tier(1000.0, 100.0, 900.0, 1000.0, 100, 200, 300);
        assert_eq!(tier, 200);
    }

    #[test]
    fn pick_tier_falls_back_to_max() {
        let tier = pick_tier(1000.0, 0.0, 0.0, 100.0, 100, 200, 300);
        assert_eq!(tier, 300);
    }

    #[test]
    fn empty_classification_returns_bypassed() {
        let mut filter = WeakLinkFilter::new();
        let result = filter.classify(&[], 0, 0);
        assert_eq!(result.selected_delay_ms, 0);
        assert!(result.per_link.is_empty());
    }

    // --- Probation re-test ---

    fn set_rtt(conn: &mut SrtlaConnection, rtt_ms: f64) {
        for _ in 0..16 {
            conn.rtt.kalman_rtt.update(rtt_ms);
        }
    }

    /// One healthy link carrying the stream plus one starved link. The starved
    /// link is given work (its path is full) and still carries a share far
    /// below the entering threshold, so it is share-weak every tick and
    /// eventually earns a probation re-test.
    fn starved_pair() -> smallvec::SmallVec<SrtlaConnection, 4> {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conns = rt.block_on(crate::test_helpers::create_test_connections(2));
        conns[0].bitrate.current_bitrate_bps = 1_000_000.0;
        set_rtt(&mut conns[0], 50.0);
        conns[1].bitrate.current_bitrate_bps = 10_000.0;
        set_rtt(&mut conns[1], 50.0);
        let full = conns[1].in_flight_cap();
        crate::test_helpers::fill_path(&mut conns[1], full);
        conns
    }

    /// A filter that has seen `conns` as they are for one tick less than a
    /// small share takes to count.
    fn filter_about_to_judge_share(conns: &[SrtlaConnection]) -> WeakLinkFilter {
        let mut filter = WeakLinkFilter::new();
        for _ in 1..SHARE_SUSTAIN_TICKS {
            filter.classify(conns, 0, 0);
        }
        filter
    }

    /// A link that starts fills its small cap for a moment before its share
    /// shows. That alone must not hold it back until a re-test.
    #[test]
    fn a_moment_of_low_share_is_not_weak() {
        let conns = starved_pair();
        let id = conns[1].conn_id;
        let mut filter = WeakLinkFilter::new();
        for tick in 1..SHARE_SUSTAIN_TICKS {
            assert!(
                !verdict(&filter.classify(&conns, 0, 0), id).0,
                "tick {tick}"
            );
        }
        assert!(verdict(&filter.classify(&conns, 0, 0), id).0);
    }

    /// A link flagged for its share loses its traffic, so its path empties.
    /// That must not clear the flag, or a poor link would swing between weak
    /// and healthy instead of waiting for its re-test.
    #[test]
    fn an_emptied_path_does_not_clear_a_low_share() {
        let mut conns = starved_pair();
        let id = conns[1].conn_id;
        let mut filter = filter_about_to_judge_share(&conns);
        assert!(verdict(&filter.classify(&conns, 0, 0), id).0);
        crate::test_helpers::fill_path(&mut conns[1], 0);
        assert_eq!(
            verdict(&filter.classify(&conns, 1_000, 0), id),
            (true, WeakReason::LowShare)
        );
    }

    /// A link the scheduler has not put work on yet carries a low share
    /// because of that, not because it is poor. Flagging it would keep it
    /// unused.
    #[test]
    fn an_idle_link_with_room_is_not_weak() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conns = rt.block_on(crate::test_helpers::create_test_connections(2));
        conns[0].bitrate.current_bitrate_bps = 1_000_000.0;
        set_rtt(&mut conns[0], 50.0);
        set_rtt(&mut conns[1], 50.0);
        let id = conns[1].conn_id;
        let mut filter = WeakLinkFilter::new();
        assert_eq!(
            verdict(&filter.classify(&conns, 0, 0), id),
            (false, WeakReason::Healthy)
        );
        // Given work it cannot carry, the same link is weak.
        let full = conns[1].in_flight_cap();
        crate::test_helpers::fill_path(&mut conns[1], full);
        let mut filter = filter_about_to_judge_share(&conns);
        assert_eq!(
            verdict(&filter.classify(&conns, 0, 0), id),
            (true, WeakReason::NoTraffic)
        );
    }

    fn verdict(result: &ClassificationResult, conn_id: u64) -> (bool, WeakReason) {
        let e = result
            .per_link
            .iter()
            .find(|e| e.conn_id == conn_id)
            .expect("link classified");
        (e.weak, e.reason)
    }

    /// A link the operator weighted down carries the smaller share it was
    /// asked to; that must not read as starved. Weights 1 and 7 expect it to
    /// carry 1/8, and 10 % is most of that.
    #[test]
    fn a_link_weighted_down_is_measured_against_its_own_share() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conns = rt.block_on(crate::test_helpers::create_test_connections(2));
        conns[0].bitrate.current_bitrate_bps = 900_000.0;
        conns[0].set_link_weight(7);
        set_rtt(&mut conns[0], 50.0);
        conns[1].bitrate.current_bitrate_bps = 100_000.0;
        set_rtt(&mut conns[1], 50.0);
        let full = conns[1].in_flight_cap();
        crate::test_helpers::fill_path(&mut conns[1], full);
        let id = conns[1].conn_id;
        let mut filter = filter_about_to_judge_share(&conns);
        let (weak, reason) = verdict(&filter.classify(&conns, 0, 0), id);
        assert!(!weak, "a link following its weight is not weak: {reason:?}");

        // Unweighted, the same 10 % is below a quarter of an even share.
        conns[0].set_link_weight(1);
        let mut filter = filter_about_to_judge_share(&conns);
        let (weak, reason) = verdict(&filter.classify(&conns, 0, 0), id);
        assert!(weak);
        assert_eq!(reason, WeakReason::LowShare);
    }

    #[test]
    fn probation_re_tests_a_share_starved_link() {
        let conns = starved_pair();
        let id = conns[1].conn_id;
        let mut filter = filter_about_to_judge_share(&conns);

        // Share-weak every tick, and stays gated right up to the trigger tick.
        for tick in 0..PROBATION_INTERVAL_TICKS {
            let r = filter.classify(&conns, 0, 0);
            let (weak, reason) = verdict(&r, id);
            assert!(weak, "tick {tick}: starved link should be weak");
            assert_eq!(reason, WeakReason::LowShare);
        }

        // Window opens: real traffic is the only way to re-prove share.
        let (weak, reason) = verdict(&filter.classify(&conns, 0, 0), id);
        assert!(!weak, "probation must re-test the starved link");
        assert_eq!(reason, WeakReason::Healthy);
    }

    #[test]
    fn a_delay_verdict_cancels_the_probation_window() {
        // The hole this closes: probation used to override whatever the tick
        // computed, so a link that went late *during* its re-test kept a full
        // share of unique payload until the window ran out — the receiver
        // stall the delay gate exists to prevent, on a 15s timer.
        let mut conns = starved_pair();
        let id = conns[1].conn_id;
        let mut filter = filter_about_to_judge_share(&conns);

        for _ in 0..PROBATION_INTERVAL_TICKS {
            filter.classify(&conns, 0, 0);
        }
        // First window tick: still fast, so the re-test proceeds.
        let (weak, _) = verdict(&filter.classify(&conns, 0, 0), id);
        assert!(!weak, "precondition: the window opened");

        // Loaded at last, the link turns out to be badly late. A delay verdict
        // needs WEAK_SUSTAIN_TICKS consecutive samples to latch.
        set_rtt(&mut conns[1], 3000.0);
        let (weak, _) = verdict(&filter.classify(&conns, 0, 0), id);
        assert!(!weak, "one late sample is still just a blip");

        let (weak, reason) = verdict(&filter.classify(&conns, 0, 0), id);
        assert!(weak, "a sustained delay verdict must end the re-test");
        assert_eq!(reason, WeakReason::HighRtt);

        // ...and it is cancelled, not merely suspended: the remaining window
        // ticks must not resume handing the link unique payload.
        for tick in 0..PROBATION_WINDOW_TICKS {
            let (weak, reason) = verdict(&filter.classify(&conns, 0, 0), id);
            assert!(weak, "tick {tick} after cancellation must stay gated");
            assert_eq!(reason, WeakReason::HighRtt);
        }
    }

    #[test]
    fn probation_backoff_doubles_and_saturates() {
        // First window is free; each failure thereafter doubles the wait.
        assert_eq!(probation_backoff_next(0), 2);
        assert_eq!(probation_backoff_next(1), 2);
        assert_eq!(probation_backoff_next(2), 4);
        assert_eq!(probation_backoff_next(8), 16);
        // ...up to the ceiling, and no further.
        assert_eq!(
            probation_backoff_next(PROBATION_BACKOFF_MAX),
            PROBATION_BACKOFF_MAX
        );
    }

    #[test]
    fn a_second_re_test_waits_twice_as_long_as_the_first() {
        // The hole this closes: the interval was fixed, so a link that could
        // never carry its share drew a full window of unique payload every
        // PROBATION_INTERVAL_TICKS forever. A failed re-test must cost the link
        // its place in the queue, not just reset the timer.
        let conns = starved_pair();
        let id = conns[1].conn_id;
        let mut filter = filter_about_to_judge_share(&conns);

        // First re-test, at the base interval.
        for _ in 0..PROBATION_INTERVAL_TICKS {
            filter.classify(&conns, 0, 0);
        }
        let (weak, _) = verdict(&filter.classify(&conns, 0, 0), id);
        assert!(!weak, "precondition: the first window opened");
        // Run the window out. The link is still starved, so it fails.
        for _ in 1..PROBATION_WINDOW_TICKS {
            filter.classify(&conns, 0, 0);
        }

        // Where the old code re-tested again, the link must stay gated.
        for tick in 0..PROBATION_INTERVAL_TICKS {
            let (weak, _) = verdict(&filter.classify(&conns, 0, 0), id);
            assert!(weak, "tick {tick}: a failed re-test must not retry on time");
        }
        // It gets its second chance only after the doubled interval — the last
        // of which is the arming tick, still gated.
        for tick in 0..PROBATION_INTERVAL_TICKS {
            let (weak, _) = verdict(&filter.classify(&conns, 0, 0), id);
            assert!(weak, "tick {tick}: still inside the doubled interval");
        }
        let (weak, _) = verdict(&filter.classify(&conns, 0, 0), id);
        assert!(!weak, "the doubled interval must still re-test eventually");
    }

    #[test]
    fn a_re_test_that_holds_resets_the_backoff() {
        // A link recovering from a transient dip must not inherit the
        // escalation earned by whatever starved it earlier.
        let mut conns = starved_pair();
        let id = conns[1].conn_id;
        let mut filter = filter_about_to_judge_share(&conns);

        // Earn and fail one window, escalating to 2x.
        for _ in 0..=PROBATION_INTERVAL_TICKS {
            filter.classify(&conns, 0, 0);
        }
        for _ in 1..PROBATION_WINDOW_TICKS {
            filter.classify(&conns, 0, 0);
        }
        assert_eq!(
            filter.state.get(&id).map(|s| s.probation_backoff),
            Some(2),
            "precondition: the failed window escalated"
        );

        // The link recovers and carries a real share outside any window.
        conns[1].bitrate.current_bitrate_bps = 900_000.0;
        let (weak, _) = verdict(&filter.classify(&conns, 0, 0), id);
        assert!(!weak, "a link at full share is not weak");
        assert_eq!(
            filter.state.get(&id).map(|s| s.probation_backoff),
            Some(1),
            "a re-test that held must clear the escalation"
        );
    }

    #[test]
    fn a_cancelled_re_test_keeps_its_escalation() {
        // Cancellation is the *worst* outcome — the link proved it goes late
        // under load — so it must not be cheaper than simply staying starved.
        let mut conns = starved_pair();
        let id = conns[1].conn_id;
        let mut filter = filter_about_to_judge_share(&conns);

        for _ in 0..=PROBATION_INTERVAL_TICKS {
            filter.classify(&conns, 0, 0);
        }
        // Loaded at last, the link turns out to be late; the window cancels.
        set_rtt(&mut conns[1], 3000.0);
        for _ in 0..=WEAK_SUSTAIN_TICKS {
            filter.classify(&conns, 0, 0);
        }
        let (weak, reason) = verdict(&filter.classify(&conns, 0, 0), id);
        assert!(weak, "precondition: the re-test was cancelled");
        assert_eq!(reason, WeakReason::HighRtt);
        assert_eq!(
            filter.state.get(&id).map(|s| s.probation_backoff),
            Some(2),
            "a link gated for lateness must keep the escalation it earned"
        );
    }

    #[test]
    fn a_link_that_is_late_never_earns_a_probation_window() {
        // Delay weakness must not arm probation in the first place: it clears
        // from live RTT, which keepalive echoes and probe ACKs keep supplying
        // even while the link is held out of the rotation.
        let mut conns = starved_pair();
        let id = conns[1].conn_id;
        set_rtt(&mut conns[1], 3000.0);
        let mut filter = filter_about_to_judge_share(&conns);

        for tick in 0..(PROBATION_INTERVAL_TICKS * 2) {
            let (weak, reason) = verdict(&filter.classify(&conns, 0, 0), id);
            assert!(weak, "tick {tick}: a late link stays weak");
            if tick >= WEAK_SUSTAIN_TICKS {
                assert_eq!(
                    reason,
                    WeakReason::HighRtt,
                    "tick {tick}: and stays late, never re-tested"
                );
            }
        }
    }
}
