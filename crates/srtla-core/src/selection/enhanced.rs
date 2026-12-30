//! Enhanced connection selection algorithm
//!
//! This module implements the enhanced SRTLA connection selection with:
//! - Quality-aware scoring based on NAK history
//! - RTT-aware bonuses for low-latency connections
//! - Score hysteresis to prevent flip-flopping (10%)
//!
//! The enhanced mode provides better connection quality awareness while
//! maintaining natural load distribution across all connections.

use tracing::debug;

use crate::connection::SrtlaConnection;

/// Switching hysteresis: require new connection to be meaningfully better.
/// At 10%, this prevents noise-driven flip-flopping between connections with
/// similar scores while still allowing switches when one connection genuinely
/// degrades (e.g., higher in_flight due to congestion or packet loss).
const SWITCH_THRESHOLD: f64 = 1.10; // New connection must be 10% better

/// Lowest score multiplier for a link that is filling up. Full links still have to
/// be ranked against each other when no link has room.
const FULL_LINK_MULTIPLIER: f64 = 0.10;

/// Score multiplier applied to a quality-gated link (`weak` or
/// `loss_degraded`) when at least one un-gated link is schedulable.
/// The link stays in the ranking at a crushed score instead of being
/// dropped outright. In steady state a healthy link's full score still
/// wins decisively, so routing is unchanged; the point is that the
/// demoted link keeps a trickle of data flowing, which is what lets it
/// earn the ACK and loss samples that clear the gate. Without this, an
/// excluded link earns zero throughput share, which the classifier
/// reads as `NoTraffic`/`LowShare` and keeps flagging weak — a
/// self-sustaining starvation lock that never re-tests the link.
///
/// Measured: with a healthy peer available, a 70%-loss link is gated to
/// 0.00 Mbps, silently heals, and re-adopts itself ~7s later purely on
/// this trickle. That is why an explicit starved-link probe was tried
/// and dropped — it moved delivery 0.76 pts (t=0.75, n=15), i.e. not at
/// all, because this penalty already does the job.
const GATED_LINK_PENALTY: f64 = 0.02;

/// How much better a challenger must measure before it takes the sole-carrier
/// role, as a ratio of the incumbent's smoothed RTT. Two links inside this
/// margin are, for the purpose of this decision, the same link.
const SOLE_CARRIER_MARGIN: f64 = 2.0;

/// Minimum time a link holds the sole-carrier role before any challenger can
/// take it. Matched to the sustain the weak classifier needs (2 ticks at ~1 Hz)
/// to flip a verdict, so the role can never change faster than the evidence
/// that would justify changing it.
const SOLE_CARRIER_MIN_HOLD_MS: u64 = 2000;

/// Ramp length for a link released from a non-stall exclusion (a lost
/// sole-carrier election, or a lifted quality gate). The stall gate ramps over
/// its own rejoin dwell, which is derived from the staleness window; these
/// gates have no such dwell, so they get a fixed window of the same order.
const HELD_OUT_REJOIN_RAMP_MS: u64 = 2000;

/// Should the sole-carrier role move from the incumbent to the challenger?
///
/// Deliberately keyed on smoothed RTT rather than the selection score. The
/// score is `window / (in_flight + 1)`, and the incumbent is by definition the
/// one carrying the stream, so its in-flight count is high and the idle
/// challenger always looks better — scoring the handover would guarantee the
/// oscillation this function exists to prevent. RTT is the one signal that
/// stays honest about a link that is not being loaded.
///
/// An unmeasured RTT on either side (`<= 0`) blocks the handover: with no
/// evidence, the incumbent keeps the role.
#[inline]
pub fn sole_carrier_handover(
    incumbent_rtt_ms: f64,
    challenger_rtt_ms: f64,
    held_for_ms: u64,
    hold_min_ms: u64,
    margin: f64,
) -> bool {
    if held_for_ms < hold_min_ms {
        return false;
    }
    if !incumbent_rtt_ms.is_finite() || !challenger_rtt_ms.is_finite() {
        return false;
    }
    if incumbent_rtt_ms <= 0.0 || challenger_rtt_ms <= 0.0 {
        return false;
    }
    challenger_rtt_ms * margin <= incumbent_rtt_ms
}

/// Elect the one link that keeps carrying the payload while *every*
/// schedulable link is quality-gated, and hold that choice steady.
///
/// When no link is healthy the admission gates all lift, and selection falls
/// back to ranking the whole pool on raw score, per packet. That splits the
/// stream's unique sequence numbers across links whose delays differ by an
/// order of magnitude, and lets the winner change from one packet to the next
/// — the receiver's reorder buffer then stalls on whichever copy went down the
/// slow path. librist measured the same failure on bonded cellular: with two
/// legs swinging between ~100 ms and ~1200 ms the payload path swapped roughly
/// once a second, and committing to *either* leg would have been better than
/// alternating between them.
///
/// So one link is elected and the rest are held out. The role is sticky: the
/// incumbent keeps it until it stops being a candidate (timed out, no longer
/// schedulable, stall-gated) or a sibling measures [`SOLE_CARRIER_MARGIN`]
/// times better on smoothed RTT after the incumbent has served
/// [`SOLE_CARRIER_MIN_HOLD_MS`].
///
/// Returns the elected index while the election is active, `None` when it is
/// not — either because a healthy link exists (the normal case, gates handled
/// by the usual penalty path) or because no link is a candidate at all, in
/// which case the caller's existing full-pool fallback stands and the packet is
/// never dropped for want of a carrier.
fn elect_sole_carrier(
    conns: &mut [SrtlaConnection],
    current_time_ms: u64,
    any_quality_ok: bool,
) -> Option<usize> {
    if any_quality_ok {
        for c in conns.iter_mut() {
            c.release_sole_carrier(current_time_ms, HELD_OUT_REJOIN_RAMP_MS);
        }
        return None;
    }

    let candidate = |c: &SrtlaConnection| {
        !c.is_timed_out(current_time_ms)
            && c.is_schedulable()
            && !c.stall_gated
            && !c.delivers_nothing(current_time_ms)
    };

    let mut incumbent: Option<usize> = None;
    // Lowest smoothed RTT wins, and a link with no RTT yet cannot win on
    // absence of evidence. When *nothing* has been measured (every link still
    // in its first seconds) fall back to raw capacity, which is the same
    // choice selection would have made anyway — the election's job there is
    // only to stop the pool alternating for want of a number.
    let mut best_measured: Option<(usize, f64)> = None;
    let mut best_unmeasured: Option<(usize, i32)> = None;
    for (i, c) in conns.iter().enumerate() {
        if !candidate(c) {
            continue;
        }
        let t = c.telemetry(current_time_ms);
        if t.rtt_ms > 0.0 {
            if best_measured.is_none_or(|(_, best)| t.rtt_ms < best) {
                best_measured = Some((i, t.rtt_ms));
            }
        } else if best_unmeasured.is_none_or(|(_, best)| t.base_score > best) {
            best_unmeasured = Some((i, t.base_score));
        }
        if t.sole_carrier {
            incumbent = Some(i);
        }
    }
    let best_rtt = best_measured.map(|(_, rtt)| rtt).unwrap_or(f64::MAX);
    // Operator weights pick among the links that are about as fast as the
    // fastest (within the handover margin). An idle link always measures a
    // lower RTT than the one carrying the stream, so RTT alone would hand the
    // role to whichever link the operator wanted used least. With equal
    // weights every link ties here and the fastest wins.
    let best_measured = best_measured.map(|(fastest, rtt)| {
        let preferred = conns
            .iter()
            .enumerate()
            .filter(|(_, c)| candidate(c))
            .filter_map(|(i, c)| {
                let r = c.telemetry(current_time_ms).rtt_ms;
                (r > 0.0 && r <= rtt * SOLE_CARRIER_MARGIN).then_some((i, c.link_weight, r))
            })
            // Heaviest first, then fastest. `min_by` keeps the first of equals,
            // as the RTT scan above does.
            .min_by(|a, b| b.1.cmp(&a.1).then(a.2.total_cmp(&b.2)))
            .map_or(fastest, |(i, _, _)| i);
        (preferred, rtt)
    });
    let best = best_measured
        .map(|(i, _)| i)
        .or(best_unmeasured.map(|(i, _)| i));

    let keep = match (incumbent, best) {
        (Some(inc), Some(b)) if b != inc => {
            let inc_rtt = conns[inc].telemetry(current_time_ms).rtt_ms;
            let held_for = current_time_ms.saturating_sub(conns[inc].sole_carrier_since_ms);
            let challenger_rtt = conns[b].telemetry(current_time_ms).rtt_ms;
            // A link the operator weights higher takes the role once the
            // incumbent has held it, if it is not much slower.
            let preferred_challenger = conns[b].link_weight > conns[inc].link_weight
                && held_for >= SOLE_CARRIER_MIN_HOLD_MS
                && challenger_rtt > 0.0
                && challenger_rtt <= inc_rtt * SOLE_CARRIER_MARGIN;
            if preferred_challenger
                || sole_carrier_handover(
                    inc_rtt,
                    best_rtt,
                    held_for,
                    SOLE_CARRIER_MIN_HOLD_MS,
                    SOLE_CARRIER_MARGIN,
                )
            {
                Some(b)
            } else {
                Some(inc)
            }
        }
        (Some(inc), _) => Some(inc),
        (None, b) => b,
    };

    // A handover is the role moving between two links. Re-forming the election
    // around the same incumbent is not one, and must not be counted or allowed
    // to restart the minimum hold — a sibling's `weak` flag flapping at
    // classifier cadence tears the election down and rebuilds it repeatedly,
    // and resetting the clock each time would mean the hold never elapses and
    // a genuinely better link could never take over.
    let handover = matches!((incumbent, keep), (Some(inc), Some(k)) if inc != k);

    for (i, c) in conns.iter_mut().enumerate() {
        let eligible_loser = keep.is_some() && candidate(c);
        c.set_sole_carrier(
            Some(i) == keep,
            handover,
            eligible_loser,
            current_time_ms,
            HELD_OUT_REJOIN_RAMP_MS,
        );
    }

    keep
}

/// The score multiplier for the room a link has left: 1 when it is empty, falling
/// to [`FULL_LINK_MULTIPLIER`] at its in-flight cap, so traffic moves on before a
/// queue builds.
fn room_multiplier(conn: &SrtlaConnection) -> f64 {
    let fill = f64::from(conn.packets_on_path()) / f64::from(conn.in_flight_cap());
    (1.0 - fill).max(FULL_LINK_MULTIPLIER)
}

/// Select best connection using enhanced algorithm with quality awareness
///
/// Returns the index of the connection with the best quality-adjusted score.
///
/// IMPORTANT: This function is called for EACH incoming SRT packet, and it is
/// meant to be: `get_score()` counts a link's queued-but-unflushed packets as
/// in-flight, so routing a packet immediately lowers that link's own score.
/// Selection is therefore a closed feedback loop that bounds queue depth per
/// link — re-deciding on every packet is the mechanism, not thrashing.
///
/// Score hysteresis ([`SWITCH_THRESHOLD`]) still resists flip-flopping between
/// links whose scores are within noise of each other.
///
/// # Arguments
/// * `conns` - Mutable slice of available connections (for quality cache updates)
/// * `last_idx` - Previously selected connection index (for hysteresis)
/// * `current_time_ms` - Current timestamp in milliseconds
/// * `enable_quality` - Whether to apply quality scoring
#[inline(always)]
pub fn select_connection(
    conns: &mut [SrtlaConnection],
    last_idx: Option<usize>,
    current_time_ms: u64,
    enable_quality: bool,
) -> Option<usize> {
    // First pass: discover in a single sweep whether at least one un-gated
    // connection can carry the packet (`any_unconstrained`) and whether at
    // least one link passes the sustained quality gates (`any_quality_ok`).
    //
    // The classifier marks links weak when their RTT busts the chosen delay
    // tier (sustained, not a single blip), when a queue is building, or when
    // they fall below the entering throughput-share threshold. The loss gate
    // uses `loss_degraded` — the 4s-sustained, hysteretic loss latch — rather
    // than the raw per-window `cc_backing_off`, so a single noisy loss window
    // doesn't demote routing weight. The in-flight cap gates a link that has
    // more on its path than it delivers in a round trip (plus headroom), so the
    // scheduler doesn't pile more on while the link drains.
    // Sole-carrier election keys on the quality gates alone, excluding the
    // transient in-flight cap.
    let mut any_unconstrained = false;
    let mut any_quality_ok = false;
    for c in conns.iter() {
        if !c.is_timed_out(current_time_ms)
            && c.is_schedulable()
            && !c.weak
            && !c.loss_degraded
            && !c.stall_gated
            && !c.delivers_nothing(current_time_ms)
        {
            any_quality_ok = true;
            if !any_unconstrained && !c.is_over_in_flight_cap() {
                any_unconstrained = true;
                break;
            }
        }
    }
    let sole_carrier = elect_sole_carrier(conns, current_time_ms, any_quality_ok);

    // Decide who is held out of the payload rotation entirely, as opposed to
    // merely demoted, and score the remaining candidates in the same pass.
    //
    // A link is second choice when it is *late* (delay-weak, or loss-degraded) next
    // to a healthy link, or when it lost the sole-carrier election. It gets no
    // payload while a first choice has room, because every unique sequence number
    // on it is a hole the receiver waits for. When the first choices are full it
    // takes the overflow, but only up to its own cap: what it can deliver may still
    // arrive in time, and more than that cannot.
    //
    // A link that is weak only for *share* reasons keeps its crushed-score
    // trickle so it can earn back the throughput share that clears the verdict.
    let first_choice_has_room =
        sole_carrier.map_or(any_unconstrained, |i| !conns[i].is_over_in_flight_cap());
    // A link that was given data and delivered none takes no payload, not even
    // the overflow, while another link can carry: nothing sent on it arrives.
    // It still gets duplicate probes, and the ACK for one brings it back.
    let any_delivering = conns.iter().any(|c| {
        !c.is_timed_out(current_time_ms)
            && c.is_schedulable()
            && !c.stall_gated
            && !c.delivers_nothing(current_time_ms)
    });
    let mut best_idx: Option<usize> = None;
    let mut best_score: f64 = -1.0;
    let mut current_score: Option<f64> = None;

    for (i, c) in conns.iter_mut().enumerate() {
        let schedulable = !c.is_timed_out(current_time_ms) && c.is_schedulable() && !c.stall_gated;
        let second_choice = match sole_carrier {
            Some(carrier) => i != carrier,
            None => any_quality_ok && c.is_late_for_exclusion(),
        };
        let excluded = schedulable
            && ((second_choice && (first_choice_has_room || c.is_over_in_flight_cap()))
                || (any_delivering && c.delivers_nothing(current_time_ms)));
        c.set_quality_excluded(excluded, current_time_ms, HELD_OUT_REJOIN_RAMP_MS);

        if !schedulable || excluded {
            continue;
        }
        // Hard-skip only the in-flight cap: it bounds queueing delay and
        // is transient (self-clears as the link drains), so piling more
        // on is counterproductive.
        if any_unconstrained && c.is_over_in_flight_cap() {
            continue;
        }
        // Whatever weak links are left here are weak for share reasons only
        // — the late ones were held out above. Crush the score but keep them
        // rankable.
        let quality_gated = any_unconstrained && c.weak;
        let gate_mult = if quality_gated {
            GATED_LINK_PENALTY
        } else {
            1.0
        };
        let base = c.effective_base_score(current_time_ms);
        let room_mult = room_multiplier(c);
        let score = if !enable_quality {
            base * room_mult * gate_mult
        } else {
            // Use cached quality multiplier (recalculates every 50ms)
            let quality_mult = c.cached_quality_multiplier(
                current_time_ms,
                crate::selection::calculate_quality_multiplier,
            );
            let final_score = base * quality_mult * room_mult * gate_mult;

            // Only enter the #[cold] #[inline(never)] logger when quality is
            // actually below 1.0 and debug logging is enabled.
            if quality_mult < 1.0 && tracing::enabled!(tracing::Level::DEBUG) {
                log_quality_state(c, quality_mult, base, final_score, current_time_ms);
            }

            final_score
        };

        // Track current connection's score for hysteresis
        if Some(i) == last_idx {
            current_score = Some(score);
        }

        if score > best_score {
            best_score = score;
            best_idx = Some(i);
        }
    }

    // No time-based switch cooldown.
    //
    // There used to be one (`MIN_SWITCH_INTERVAL_MS`, 15ms), which pinned the
    // selector to the previously chosen link regardless of score. Its purpose was
    // not scheduling: `forward_via_connection` flushed the previous link's batch
    // on every switch, so per-packet switching emitted a one-packet batch each
    // time, and the cooldown suppressed that. Batches are per-connection and now
    // leave in a single `sendmmsg` on their own threshold/timer, so the flush is
    // gone and switching is free.
    //
    // Keeping the cooldown would be actively harmful: `get_score()` counts queued
    // packets as in-flight so that routing a packet immediately de-prioritises its
    // link. Holding the decision fixed for 15ms (~24 packets at the rate this
    // sender actually pushes) opens that feedback loop, and in-flight runs away on
    // whichever link the timer happened to park on.
    //
    // Score hysteresis below still damps flip-flopping between links whose scores
    // differ only by noise — that is a score-space guard, and costs no syscalls.
    if let Some(last) = last_idx {
        // If proposing a different connection
        if best_idx != Some(last) {
            // Apply score-based hysteresis: only move off the current link when
            // the new best is meaningfully better.
            if let Some(current) = current_score
                && best_score < current * SWITCH_THRESHOLD
            {
                // Only log occasionally to reduce spam
                if current_time_ms % 1000 < 10 {
                    debug!(
                        "Score hysteresis: staying with current connection (current: {:.1}, best: \
                         {:.1}, threshold: {:.1})",
                        current,
                        best_score,
                        current * SWITCH_THRESHOLD
                    );
                }
                return Some(last);
            }
        }
    }

    best_idx
}

/// Log quality state for debugging (cold path, marked for optimizer hints)
#[cold]
#[inline(never)]
fn log_quality_state(
    c: &SrtlaConnection,
    quality_mult: f64,
    base: f64,
    final_score: f64,
    now_ms: u64,
) {
    let t = c.telemetry(now_ms);
    if quality_mult < 0.8 {
        debug!(
            "{} quality degraded: {:.2} (NAKs: {}, last: {}ms ago, burst: {}) base: {} → final: {}",
            c.label,
            quality_mult,
            t.nak_count,
            t.time_since_last_nak_ms.unwrap_or(0),
            t.nak_burst_count,
            base as i32,
            final_score as i32
        );
    } else if quality_mult < 1.0 && t.nak_burst_count > 0 {
        debug!(
            "{} quality recovering: {:.2} (burst: {})",
            c.label, quality_mult, t.nak_burst_count
        );
    }
}

// Most enhanced-mode integration tests live in src/tests/sender_tests.rs;
// the pure cap-helper unit tests sit here so they don't drag in the
// async runtime needed to spin up test connections.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection::{IN_FLIGHT_CAP_MIN_PACKETS, SrtlaConnection};
    use crate::test_helpers::{create_test_connections, fill_path};

    fn one_conn() -> SrtlaConnection {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(create_test_connections(1)).pop().unwrap()
    }

    fn two_conns() -> smallvec::SmallVec<SrtlaConnection, 4> {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(create_test_connections(2))
    }

    /// Mark a link quality-gated with a given smoothed RTT.
    fn failing(c: &mut SrtlaConnection, rtt_ms: f64) {
        c.weak = true;
        c.rtt.kalman_rtt.update(rtt_ms);
        // Kalman needs a couple of samples to sit on the value.
        for _ in 0..12 {
            c.rtt.kalman_rtt.update(rtt_ms);
        }
    }

    #[test]
    fn handover_needs_both_a_clear_margin_and_a_served_minimum() {
        // librist's field numbers: 126 vs 85 is noise between two failing
        // legs; 1162 vs 406 is a genuinely better path.
        assert!(!sole_carrier_handover(126.0, 85.0, 10_000, 2000, 2.0));
        assert!(sole_carrier_handover(1162.0, 406.0, 10_000, 2000, 2.0));
        // ...but not before the incumbent has served its minimum.
        assert!(!sole_carrier_handover(1162.0, 406.0, 1999, 2000, 2.0));
        // Exactly at the margin and exactly at the minimum both count.
        assert!(sole_carrier_handover(800.0, 400.0, 2000, 2000, 2.0));
    }

    #[test]
    fn handover_refuses_to_act_on_an_unmeasured_link() {
        // No RTT on either side is not evidence of a better path.
        assert!(!sole_carrier_handover(0.0, 400.0, 10_000, 2000, 2.0));
        assert!(!sole_carrier_handover(1200.0, 0.0, 10_000, 2000, 2.0));
        assert!(!sole_carrier_handover(f64::NAN, 400.0, 10_000, 2000, 2.0));
    }

    #[test]
    fn no_election_while_a_healthy_link_exists() {
        let mut conns = two_conns();
        failing(&mut conns[0], 900.0);
        let now = 100_000;
        assert_eq!(elect_sole_carrier(&mut conns, now, true), None);
        assert!(!conns[0].is_sole_carrier() && !conns[1].is_sole_carrier());
        assert!(!conns[0].is_sole_carrier_excluded());
    }

    #[test]
    fn the_election_prefers_the_heavier_link_among_similar_rtts() {
        let now = 100_000;
        // Equal weights: the fastest link carries, as without weights.
        let mut conns = two_conns();
        failing(&mut conns[0], 900.0);
        failing(&mut conns[1], 1400.0);
        assert_eq!(elect_sole_carrier(&mut conns, now, false), Some(0));

        // The operator prefers link 1, which is within the margin.
        let mut conns = two_conns();
        failing(&mut conns[0], 900.0);
        failing(&mut conns[1], 1400.0);
        conns[1].set_link_weight(7);
        assert_eq!(elect_sole_carrier(&mut conns, now, false), Some(1));

        // Past the margin the faster link carries whatever the weights say.
        let mut conns = two_conns();
        failing(&mut conns[0], 900.0);
        failing(&mut conns[1], 2000.0);
        conns[1].set_link_weight(7);
        assert_eq!(elect_sole_carrier(&mut conns, now, false), Some(0));
    }

    #[test]
    fn a_heavier_link_takes_the_role_after_the_hold() {
        let mut conns = two_conns();
        failing(&mut conns[0], 900.0);
        failing(&mut conns[1], 1400.0);
        let now = 100_000;
        assert_eq!(elect_sole_carrier(&mut conns, now, false), Some(0));
        conns[1].set_link_weight(7);
        // Not before the incumbent has held the role for the minimum.
        assert_eq!(elect_sole_carrier(&mut conns, now + 1_000, false), Some(0));
        assert_eq!(
            elect_sole_carrier(&mut conns, now + SOLE_CARRIER_MIN_HOLD_MS, false),
            Some(1)
        );
    }

    #[test]
    fn every_link_failing_elects_one_and_holds_it() {
        let mut conns = two_conns();
        failing(&mut conns[0], 900.0);
        failing(&mut conns[1], 1000.0);
        let now = 100_000;

        // Lowest smoothed RTT wins the first election. Taking the role when
        // nobody held it is not a handover, so the churn counter stays at 0 —
        // the `sole_carrier` gauge is what says the election engaged.
        assert_eq!(elect_sole_carrier(&mut conns, now, false), Some(0));
        assert!(conns[0].is_sole_carrier());
        assert!(conns[1].is_sole_carrier_excluded());
        assert_eq!(conns[0].sole_carrier_elections(), 0);

        // Link 1 pulls marginally ahead. Re-running the election every packet
        // on the instantaneous measurement is exactly what made librist's
        // payload path swap legs once a second, so the role must not move.
        failing(&mut conns[0], 1100.0);
        failing(&mut conns[1], 900.0);
        for tick in 0..10 {
            assert_eq!(
                elect_sole_carrier(&mut conns, now + tick * 1000, false),
                Some(0),
                "a marginally better sibling must not take the role"
            );
        }
        assert_eq!(conns[0].sole_carrier_elections(), 0, "no churn");
    }

    #[test]
    fn a_clearly_better_link_takes_the_role_once_the_hold_expires() {
        let mut conns = two_conns();
        failing(&mut conns[0], 1200.0);
        failing(&mut conns[1], 1300.0);
        let now = 100_000;
        assert_eq!(elect_sole_carrier(&mut conns, now, false), Some(0));

        // Link 1 is now several times better — but the incumbent has only
        // just taken the role.
        failing(&mut conns[1], 300.0);
        assert_eq!(
            elect_sole_carrier(&mut conns, now + SOLE_CARRIER_MIN_HOLD_MS - 1, false),
            Some(0)
        );
        // Past the minimum hold, the handover goes through.
        let t = now + SOLE_CARRIER_MIN_HOLD_MS;
        assert_eq!(elect_sole_carrier(&mut conns, t, false), Some(1));
        assert!(conns[1].is_sole_carrier() && !conns[0].is_sole_carrier());
        assert_eq!(conns[1].sole_carrier_elections(), 1);

        // The link that just came back in ramps its share up rather than
        // resuming at the score its idle time inflated.
        assert!(conns[1].rejoin_ramp_multiplier(t) < 1.0);
    }

    #[test]
    fn the_role_moves_off_a_link_that_stops_being_a_candidate() {
        let mut conns = two_conns();
        failing(&mut conns[0], 900.0);
        failing(&mut conns[1], 5000.0);
        let now = 100_000;
        assert_eq!(elect_sole_carrier(&mut conns, now, false), Some(0));

        // The incumbent stalls out. Stickiness must not outrank a link
        // being unusable, even though the sibling measures far worse.
        conns[0].stall_gated = true;
        assert_eq!(elect_sole_carrier(&mut conns, now + 100, false), Some(1));
    }

    #[test]
    fn ending_the_election_ramps_the_excluded_link_back_in() {
        let mut conns = two_conns();
        failing(&mut conns[0], 900.0);
        failing(&mut conns[1], 1000.0);
        let now = 100_000;
        elect_sole_carrier(&mut conns, now, false);
        assert!(conns[1].is_sole_carrier_excluded());

        // A link recovers, so the election ends and everyone competes again.
        let t = now + 5000;
        assert_eq!(elect_sole_carrier(&mut conns, t, true), None);
        assert!(!conns[1].is_sole_carrier_excluded());
        assert!(
            conns[1].rejoin_ramp_multiplier(t) < 1.0,
            "a link released from exclusion drained while out, so it must ramp rather than seize \
             the stream on its inflated score"
        );
    }

    #[test]
    fn a_flapping_sibling_does_not_churn_the_role_or_restart_the_hold() {
        // A third link's `weak` flag flipping at classifier cadence tears the
        // election down and rebuilds it. The same link keeps the role each
        // time, so nothing has actually happened: the churn counter must stay
        // flat and — the part that bites — the minimum hold must not restart,
        // or it never elapses and a genuinely better link can never take over.
        let mut conns = two_conns();
        failing(&mut conns[0], 900.0);
        failing(&mut conns[1], 1000.0);
        let mut now = 100_000;

        assert_eq!(elect_sole_carrier(&mut conns, now, false), Some(0));

        for _ in 0..5 {
            now += 500;
            // A link recovers: election off.
            assert_eq!(elect_sole_carrier(&mut conns, now, true), None);
            now += 500;
            // ...and fails again: election back on, same winner.
            assert_eq!(elect_sole_carrier(&mut conns, now, false), Some(0));
        }
        assert_eq!(
            conns[0].sole_carrier_elections(),
            0,
            "re-forming around the same link is not a handover"
        );

        // 5s of flapping later, a clearly better challenger must be able to
        // take the role — which it can only do if the hold kept accumulating.
        failing(&mut conns[1], 100.0);
        assert_eq!(elect_sole_carrier(&mut conns, now, false), Some(1));
        assert_eq!(conns[1].sole_carrier_elections(), 1, "a real handover");
    }

    #[test]
    fn an_in_progress_ramp_is_never_restarted() {
        // Same flapping, seen from the excluded sibling: each teardown ends its
        // exclusion and would re-arm a ramp. Restarting it every cycle would
        // pin the link at the ramp floor for as long as the flapping lasts.
        let mut conns = two_conns();
        failing(&mut conns[0], 900.0);
        failing(&mut conns[1], 1000.0);
        let start = 100_000;

        assert_eq!(elect_sole_carrier(&mut conns, start, false), Some(0));
        assert!(conns[1].is_sole_carrier_excluded());
        elect_sole_carrier(&mut conns, start + 100, true); // released, ramp armed
        let after_first = conns[1].rejoin_ramp_multiplier(start + 100);
        assert!(after_first < 1.0, "release must arm a ramp");

        // Flap several more times well inside the ramp window.
        let mut now = start + 100;
        for _ in 0..4 {
            now += 200;
            elect_sole_carrier(&mut conns, now, false);
            now += 200;
            elect_sole_carrier(&mut conns, now, true);
        }

        // The ramp has been climbing the whole time, not resetting to the floor.
        assert!(
            conns[1].rejoin_ramp_multiplier(now) > after_first,
            "a re-arm inside an active ramp must not restart it"
        );
    }

    #[test]
    fn lifting_a_quality_exclusion_ramps_the_link_back_in() {
        // The exclusion drains the link exactly like the stall gate does, so
        // its falling edge needs the same ramp — otherwise the gate protecting
        // the stream hands the stream straight back to what it was protecting
        // against.
        let mut conns = two_conns();
        let now = crate::utils::now_ms();
        conns[0].weak = true;
        conns[0].weak_for_delay = true;
        conns[1].in_flight_packets = 40;

        select_connection(&mut conns, None, now, true);
        assert!(conns[0].is_quality_excluded());

        // The delay verdict clears.
        conns[0].weak = false;
        conns[0].weak_for_delay = false;
        let later = now + 10;
        select_connection(&mut conns, None, later, true);

        assert!(!conns[0].is_quality_excluded());
        assert!(
            conns[0].rejoin_ramp_multiplier(later) < 1.0,
            "a link released from a quality exclusion must ramp back in"
        );
    }

    #[test]
    fn a_late_link_is_held_out_of_the_rotation_entirely() {
        let mut conns = two_conns();
        let now = crate::utils::now_ms();
        conns[0].weak = true;
        conns[0].weak_for_delay = true;
        // Link 0 would win on raw score: the healthy link is the busy one.
        conns[1].in_flight_packets = 40;

        assert_eq!(select_connection(&mut conns, None, now, true), Some(1));
        assert!(
            conns[0].is_quality_excluded(),
            "a late link must be held out, not trickled: every unique sequence number on it is a \
             hole the receiver waits for"
        );
    }

    /// A late link takes the overflow of a full healthy link up to its own cap,
    /// and nothing beyond it.
    fn assert_overflow_stops_at_the_cap(make_late: impl Fn(&mut SrtlaConnection)) {
        let mut conns = two_conns();
        let now = crate::utils::now_ms();
        make_late(&mut conns[0]);
        fill_path(&mut conns[1], IN_FLIGHT_CAP_MIN_PACKETS + 1);
        assert!(conns[1].is_over_in_flight_cap());

        assert_eq!(select_connection(&mut conns, None, now, true), Some(0));
        assert!(!conns[0].is_quality_excluded());

        fill_path(&mut conns[0], IN_FLIGHT_CAP_MIN_PACKETS + 1);
        fill_path(&mut conns[1], 200);
        assert_eq!(select_connection(&mut conns, None, now, true), Some(1));
        assert!(conns[0].is_quality_excluded());
    }

    #[test]
    fn late_link_while_the_healthy_link_is_over_its_cap() {
        assert_overflow_stops_at_the_cap(|c| {
            c.weak = true;
            c.weak_for_delay = true;
        });
    }

    #[test]
    fn loss_degraded_link_while_the_healthy_link_is_over_its_cap() {
        assert_overflow_stops_at_the_cap(|c| c.loss_degraded = true);
    }

    #[test]
    fn a_full_sole_carrier_overflows_onto_the_held_out_link() {
        let mut conns = two_conns();
        failing(&mut conns[0], 100.0);
        failing(&mut conns[1], 900.0);
        let now = crate::utils::now_ms();
        assert_eq!(select_connection(&mut conns, None, now, true), Some(0));
        assert!(conns[1].is_quality_excluded());

        // Holding link 1 out completely would keep the queue on link 0 alive that
        // made link 0 fail in the first place.
        fill_path(&mut conns[0], IN_FLIGHT_CAP_MIN_PACKETS + 1);
        assert_eq!(select_connection(&mut conns, None, now, true), Some(1));
        fill_path(&mut conns[1], IN_FLIGHT_CAP_MIN_PACKETS + 1);
        assert_eq!(select_connection(&mut conns, None, now, true), Some(0));
    }

    #[test]
    fn an_under_used_link_keeps_its_trickle_of_real_traffic() {
        let mut conns = two_conns();
        let now = crate::utils::now_ms();
        conns[0].weak = true;
        conns[0].weak_for_delay = false;
        conns[1].in_flight_packets = 40;

        assert_eq!(select_connection(&mut conns, None, now, true), Some(1));
        assert!(
            !conns[0].is_quality_excluded(),
            "share weakness is not lateness — the link needs real traffic to earn back the share \
             that clears the verdict"
        );
    }

    #[test]
    fn a_loss_degraded_link_is_held_out_whatever_the_weak_reason() {
        let mut conns = two_conns();
        let now = crate::utils::now_ms();
        conns[0].loss_degraded = true;
        conns[1].in_flight_packets = 40;

        assert_eq!(select_connection(&mut conns, None, now, true), Some(1));
        assert!(conns[0].is_quality_excluded());
    }

    #[test]
    fn nothing_is_held_out_when_no_healthy_link_can_carry() {
        // Both links late: the exclusion must not fire on every link at once.
        // One is elected to carry and the other is held out, but a link is
        // always returned.
        let mut conns = two_conns();
        let now = crate::utils::now_ms();
        for c in conns.iter_mut() {
            c.weak = true;
            c.weak_for_delay = true;
        }
        let picked = select_connection(&mut conns, None, now, true);
        assert!(picked.is_some(), "selection must never drop the packet");
        let picked = picked.unwrap();
        assert!(!conns[picked].is_quality_excluded());
        assert!(conns[picked].is_sole_carrier());
    }

    /// Report `pps` as delivered on `c` over a round trip of `rtt_ms`.
    fn delivering(c: &mut SrtlaConnection, pps: usize, rtt_ms: u64) {
        c.rtt.update_estimate(rtt_ms, 1_000);
        for i in 0..=10 {
            c.note_srtla_ack_arrival(&vec![0; pps / 10], 1_000 + i * 100);
        }
    }

    #[test]
    fn the_in_flight_cap_follows_rate_and_round_trip() {
        let mut c = one_conn();
        assert_eq!(c.in_flight_cap(), IN_FLIGHT_CAP_MIN_PACKETS);
        delivering(&mut c, 1_000, 50);
        assert_eq!(c.in_flight_cap(), 75);
        let mut far = one_conn();
        delivering(&mut far, 1_000, 200);
        assert_eq!(far.in_flight_cap(), 300);
        // Batching and the ACK period keep packets in flight longer than 1 ms.
        let mut near = one_conn();
        delivering(&mut near, 1_000, 1);
        assert_eq!(near.in_flight_cap(), 37);
    }

    #[test]
    fn bytes_put_on_a_slow_link_do_not_raise_its_cap() {
        let mut c = one_conn();
        delivering(&mut c, 10, 600);
        c.bitrate.current_bitrate_bps = 20_000_000.0;
        assert_eq!(c.in_flight_cap(), IN_FLIGHT_CAP_MIN_PACKETS);
    }

    #[test]
    fn a_filling_link_loses_score_down_to_the_floor() {
        let mut c = one_conn();
        assert_eq!(room_multiplier(&c), 1.0);
        fill_path(&mut c, IN_FLIGHT_CAP_MIN_PACKETS / 2);
        assert!((room_multiplier(&c) - 0.5).abs() < 0.01);
        fill_path(&mut c, 1_000);
        assert_eq!(room_multiplier(&c), FULL_LINK_MULTIPLIER);
    }
}
