use srtla_protocol::IDLE_TIME;
use tracing::{debug, info};

use super::STARTUP_GRACE_MS;

/// Attempts an established link makes at the housekeeping cadence before it
/// slows down. The common IRL fault is a sub-second blip (a bumped USB cable, a
/// modem re-attaching), and SRT drops the session after 5 s of silence. Retrying
/// every second, as C srtla_send does, lets the link re-register inside that
/// window; a first retry 5 s after the timeout arrives too late.
const FAST_RETRY_ATTEMPTS: u32 = 4;
const FAST_RETRY_DELAY_MS: u64 = 1000;
/// Cadence once the fast attempts are spent. Every retry rebuilds the socket,
/// which drops any REG2 answer still in flight, so a link that is still down
/// after the fast attempts gets 5 s per try. A recovering modem with a
/// multi-second RTT can then answer in time.
const SLOW_RETRY_DELAY_MS: u64 = 5000;
/// Between those slow rebuilds the registration is re-sent on the existing
/// socket at the fast cadence ("probe"): a link that comes back answers within
/// about a second instead of waiting up to 5 s for the next rebuild, and a late
/// answer to an earlier probe still arrives on the same socket.
const PROBE_DELAY_MS: u64 = FAST_RETRY_DELAY_MS;

/// Shortest silence after which a registered link re-sends its registration on
/// the socket it has ("refresh"). A healthy link hears at least a keepalive echo
/// every second, so this is one keepalive period plus half a period of jitter.
///
/// It has to fire well before the connection timeout. When a carrier NAT gives
/// every uplink a new outside address at once, the receiver drops everything
/// from addresses it does not know and the bond goes silent, although every
/// path still works. The connection timeout alone brings the links back after
/// 5 to 6 s, and SRT has ended the session after 5 s.
const REFRESH_SILENCE_MS: u64 = IDLE_TIME * 1000 + 500;
/// Round trips on top of the keepalive period that an echo may take on a slow
/// link before its absence counts as silence.
const REFRESH_SILENCE_RTT_MULT: u64 = 2;

/// Housekeeping checks for a retry once per 1 s tick (`HOUSEKEEPING_INTERVAL_MS`
/// in the sender), but each attempt is stamped with the time its tick was
/// serviced. When one tick is serviced a few ms later than the next, a strict
/// `elapsed >= 1000` check fails by a hair and the retry slips a whole tick.
/// Half a tick of slack keeps retries on the tick they are due. The keepalive
/// cadence has the same shape and shares it.
pub(super) const TICK_SLACK_MS: u64 = 500;

/// Reconnection state and retry pacing
#[derive(Debug, Clone, Default)]
pub struct ReconnectionState {
    pub last_reconnect_attempt_ms: u64,
    /// Attempts since the link last completed registration (REG3). A successful
    /// socket rebuild does not reset it: the link is only back once the
    /// receiver answers.
    pub reconnect_failure_count: u32,
    pub connection_established_ms: u64,
    pub startup_grace_deadline_ms: u64,
    /// Last registration re-sent without a socket rebuild (see `PROBE_DELAY_MS`
    /// and `REFRESH_SILENCE_MS`).
    pub(crate) last_probe_ms: u64,
}

fn elapsed_reaches(now: u64, since: u64, delay_ms: u64) -> bool {
    now.saturating_sub(since) + TICK_SLACK_MS >= delay_ms
}

impl ReconnectionState {
    pub fn new_with_grace(now: u64) -> Self {
        Self {
            startup_grace_deadline_ms: now + STARTUP_GRACE_MS,
            ..Default::default()
        }
    }

    pub fn established_ms(&self) -> u64 {
        self.connection_established_ms
    }

    pub fn is_established(&self) -> bool {
        self.connection_established_ms != 0
    }

    pub fn in_startup_grace(&self, now: u64) -> bool {
        self.connection_established_ms == 0 && now < self.startup_grace_deadline_ms
    }

    pub fn mark_established(&mut self, label: &str, now: u64) {
        if self.connection_established_ms == 0 {
            self.connection_established_ms = now;
        }
        self.mark_success(label);
    }

    pub fn expire_startup_grace(&mut self) {
        self.startup_grace_deadline_ms = 0;
    }

    pub fn on_socket_rebuilt(&mut self, now: u64) {
        // The attempt count survives: only REG3 proves the link is back.
        self.last_reconnect_attempt_ms = now;
        self.reset_startup_grace(now);
    }

    fn retry_delay(&self) -> u64 {
        if self.reconnect_failure_count < FAST_RETRY_ATTEMPTS {
            FAST_RETRY_DELAY_MS
        } else {
            SLOW_RETRY_DELAY_MS
        }
    }

    pub fn should_attempt_reconnect(&self, now: u64) -> bool {
        if self.connection_established_ms == 0 {
            if now <= self.startup_grace_deadline_ms {
                return false;
            }
            // Match the C implementation during initial registration by retrying
            // once per housekeeping pass.
            if self.last_reconnect_attempt_ms == 0 {
                return true;
            }
            return elapsed_reaches(now, self.last_reconnect_attempt_ms, FAST_RETRY_DELAY_MS);
        }

        if self.last_reconnect_attempt_ms == 0 {
            return true;
        }

        elapsed_reaches(now, self.last_reconnect_attempt_ms, self.retry_delay())
    }

    /// Whether a timed-out, previously established link that is between slow
    /// socket rebuilds should re-send its registration on the existing socket
    /// now. `true` starts the wait for the next one.
    pub fn begin_probe(&mut self, now: u64) -> bool {
        self.connection_established_ms != 0
            && self.reconnect_failure_count >= FAST_RETRY_ATTEMPTS
            && self.begin_resend(now, self.last_reconnect_attempt_ms)
    }

    /// Whether a registered link that last heard from the receiver at
    /// `last_received_ms` should re-send its registration on the existing socket
    /// now. `true` starts the wait for the next one. The caller checks that the
    /// link is registered and not timed out.
    pub fn begin_refresh(&mut self, now: u64, last_received_ms: u64, srtt_ms: f64) -> bool {
        let echo_wait_ms = (srtt_ms.max(0.0) as u64).saturating_mul(REFRESH_SILENCE_RTT_MULT);
        let silence_ms = REFRESH_SILENCE_MS.max(IDLE_TIME * 1000 + echo_wait_ms);
        now.saturating_sub(last_received_ms) >= silence_ms && self.begin_resend(now, 0)
    }

    /// Claim this tick for a registration re-send without a rebuild, unless the
    /// last one, or `also_since`, is less than `PROBE_DELAY_MS` ago.
    fn begin_resend(&mut self, now: u64, also_since: u64) -> bool {
        let due = elapsed_reaches(now, self.last_probe_ms.max(also_since), PROBE_DELAY_MS);
        if due {
            self.last_probe_ms = now;
        }
        due
    }

    pub fn record_attempt(&mut self, label: &str, now: u64) {
        self.last_reconnect_attempt_ms = now;

        // For initial registration we keep retry cadence fast and skip backoff
        if self.connection_established_ms == 0 {
            debug!(
                "{}: Initial registration retry scheduled (next attempt in ~1s)",
                label
            );
            return;
        }

        self.reconnect_failure_count = self.reconnect_failure_count.saturating_add(1);

        info!(
            "{}: Reconnect attempt #{}, next attempt in {}s",
            label,
            self.reconnect_failure_count,
            self.retry_delay() / 1000
        );
    }

    pub fn mark_success(&mut self, label: &str) {
        if self.reconnect_failure_count > 0 {
            info!("{}: Reconnection successful, resetting retry pacing", label);
            self.reconnect_failure_count = 0;
        }
    }

    pub fn reset_startup_grace(&mut self, now: u64) {
        self.startup_grace_deadline_ms = now + STARTUP_GRACE_MS;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TICK_MS: u64 = 1000;

    /// A link that was established (REG3 seen) and has just timed out.
    fn established() -> ReconnectionState {
        ReconnectionState {
            connection_established_ms: 1_000,
            ..Default::default()
        }
    }

    /// Drive housekeeping ticks with the link down the whole time and return
    /// the gap, in ticks, between each pair of consecutive attempts.
    fn ticks_between_attempts(mut state: ReconnectionState, attempts: usize) -> Vec<u64> {
        let mut now = 50_000;
        let mut last_attempt_tick = None;
        let mut gaps = Vec::new();
        for tick in 0u64.. {
            if state.should_attempt_reconnect(now) {
                state.record_attempt("test", now);
                if let Some(last) = last_attempt_tick {
                    gaps.push(tick - last);
                }
                last_attempt_tick = Some(tick);
                if gaps.len() == attempts - 1 {
                    return gaps;
                }
            }
            now += TICK_MS;
        }
        unreachable!()
    }

    #[test]
    fn fast_attempts_then_flat_five_seconds() {
        assert_eq!(
            ticks_between_attempts(established(), 8),
            vec![1, 1, 1, 5, 5, 5, 5]
        );
    }

    #[test]
    fn retry_lands_on_the_next_tick_despite_service_jitter() {
        let mut state = established();
        state.record_attempt("test", 50_003);
        // The next tick was serviced on schedule, 997 ms after the late one.
        assert!(state.should_attempt_reconnect(51_000));
    }

    #[test]
    fn slow_retry_does_not_come_a_tick_early() {
        let mut state = ReconnectionState {
            reconnect_failure_count: FAST_RETRY_ATTEMPTS - 1,
            ..established()
        };
        state.record_attempt("test", 50_000);
        assert!(!state.should_attempt_reconnect(54_000));
        assert!(state.should_attempt_reconnect(55_000));
    }

    #[test]
    fn registration_restores_the_fast_attempts() {
        let mut state = established();
        for i in 0..10 {
            state.record_attempt("test", 50_000 + i * SLOW_RETRY_DELAY_MS);
        }
        state.mark_success("test");
        assert_eq!(ticks_between_attempts(state, 5), vec![1, 1, 1, 5]);
    }

    #[test]
    fn initial_registration_retries_every_tick_without_counting() {
        let mut state = ReconnectionState {
            startup_grace_deadline_ms: 10_000,
            ..Default::default()
        };
        assert!(!state.should_attempt_reconnect(10_000));
        assert!(state.should_attempt_reconnect(10_001));
        state.record_attempt("test", 10_001);
        assert_eq!(state.reconnect_failure_count, 0);
        assert!(state.should_attempt_reconnect(11_000));
    }
}

#[cfg(test)]
mod probe_tests {
    use super::*;

    /// An established link that stays down: fast rebuilds first, then a rebuild every 5 s with
    /// a registration probe on the existing socket every second in between.
    #[test]
    fn probes_every_second_between_slow_rebuilds() {
        let mut r = ReconnectionState::default();
        r.mark_established("l", 1);
        let mut t = 10_000;
        for _ in 0..FAST_RETRY_ATTEMPTS {
            assert!(r.should_attempt_reconnect(t));
            assert!(!r.begin_probe(t), "no probes during the fast rebuilds");
            r.record_attempt("l", t);
            t += FAST_RETRY_DELAY_MS;
        }
        // slow phase: the next rebuild is 5 s after the last one, probes fill the gap
        let rebuilt_at = t - FAST_RETRY_DELAY_MS;
        let mut probes = 0;
        for now in (rebuilt_at + 1000..rebuilt_at + SLOW_RETRY_DELAY_MS).step_by(1000) {
            assert!(!r.should_attempt_reconnect(now));
            assert!(r.begin_probe(now), "probe due at +{} ms", now - rebuilt_at);
            assert!(!r.begin_probe(now + 100), "at most one probe per second");
            probes += 1;
        }
        assert_eq!(probes, 4);
        assert!(r.should_attempt_reconnect(rebuilt_at + SLOW_RETRY_DELAY_MS));
    }

    #[test]
    fn refreshes_a_silent_link_every_second_and_before_srt_gives_up() {
        let mut r = ReconnectionState::default();
        let heard = 100_000;
        assert!(!r.begin_refresh(heard + 1_499, heard, 50.0));
        let mut refreshes = Vec::new();
        for now in (heard + 700..heard + 5_000).step_by(1000) {
            if r.begin_refresh(now, heard, 50.0) {
                refreshes.push(now - heard);
            }
        }
        assert_eq!(refreshes, vec![1_700, 2_700, 3_700, 4_700]);
    }

    #[test]
    fn a_slow_link_gets_time_for_its_keepalive_echo() {
        let mut r = ReconnectionState::default();
        assert!(!r.begin_refresh(102_500, 100_000, 800.0));
        assert!(r.begin_refresh(102_600, 100_000, 800.0));
    }

    #[test]
    fn no_probe_before_the_link_was_ever_established() {
        let mut r = ReconnectionState {
            reconnect_failure_count: FAST_RETRY_ATTEMPTS,
            ..Default::default()
        };
        assert!(!r.begin_probe(100_000));
    }
}
