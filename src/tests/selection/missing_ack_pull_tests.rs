//! Tests for the missing-ACK pull of the stall guard.
//!
//! When the uplink alone dies, the link still hears the receiver's SRT ACKs
//! and NAKs (which `srtla_rec` sends on every link), so the silence pull in
//! `stall_deselect_tests` never fires. Its own SRTLA ACKs are what stop: a
//! link that owes several of them past its RTT-adaptive wait is pulled while a
//! healthier link can carry the traffic, and only delivery proof readmits it.

#[cfg(test)]
mod tests {
    use srtla_core::config_snapshot::{
        UNACKED_PULL_FLOOR_MS, UNACKED_PULL_MIN_UNPROVEN_SENDS, UNACKED_PULL_PROBE_ONE_IN_N,
    };
    use srtla_core::mode::SchedulingMode;
    use srtla_core::selection::select_connection_idx;
    use srtla_core::utils::now_ms;

    use crate::config::{ConfigSnapshot, STALL_ACK_STALE_MS, STALL_MIN_IN_FLIGHT_PACKETS};
    use crate::test_helpers::create_test_connections;

    fn enhanced() -> ConfigSnapshot {
        ConfigSnapshot {
            mode: SchedulingMode::Enhanced,
            quality_enabled: true,
            ..ConfigSnapshot::default()
        }
    }

    /// A busy-but-healthy sibling: a backlog past the stall threshold with a
    /// fresh delivery proof, so it is never pulled and can carry the stream.
    fn make_healthy_busy(conn: &mut srtla_core::connection::SrtlaConnection, now: u64) {
        conn.in_flight_packets = STALL_MIN_IN_FLIGHT_PACKETS * 2;
        conn.last_ack_or_rtt_sample_ms = now;
    }

    /// A link with an RTT baseline of `rtt` ms that still hears the receiver
    /// (`last_received` fresh) but owes several SRTLA ACKs since `owed_since`.
    fn make_unacked(
        conn: &mut srtla_core::connection::SrtlaConnection,
        now: u64,
        rtt: u64,
        owed_since: u64,
    ) {
        conn.rtt.update_estimate(rtt, now.saturating_sub(5_000));
        conn.last_received = Some(now);
        conn.last_ack_or_rtt_sample_ms = owed_since.saturating_sub(100);
        conn.unproven_sends = UNACKED_PULL_MIN_UNPROVEN_SENDS;
        conn.acks_owed_since_ms = owed_since;
    }

    #[test]
    fn link_missing_its_acks_is_pulled_though_it_still_hears_the_receiver() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conns = rt.block_on(create_test_connections(2));
        let now = now_ms();
        make_unacked(&mut conns[0], now, 40, now - UNACKED_PULL_FLOOR_MS);
        make_healthy_busy(&mut conns[1], now);
        assert!(
            !conns[0].is_briefly_silent(now, STALL_MIN_IN_FLIGHT_PACKETS, STALL_ACK_STALE_MS),
            "precondition: the link is not silent, so the old pull can't see it"
        );

        let selected = select_connection_idx(&mut conns, None, now, &enhanced());
        assert_eq!(selected, Some(1));
        assert!(conns[0].stall_gated);
        assert!(conns[0].is_unacked_pulled());
        assert!(!conns[0].stall_latched(), "a pull, not the latch");
        assert_eq!(conns[0].unacked_pulls(), 1);
        assert_eq!(conns[0].silence_pulls(), 1);

        // SRT ACKs keep arriving on it: that must not readmit it.
        let later = now + 50;
        conns[0].last_received = Some(later);
        conns[1].last_ack_or_rtt_sample_ms = later;
        let _ = select_connection_idx(&mut conns, None, later, &enhanced());
        assert!(conns[0].stall_gated, "inbound bytes are not delivery proof");

        // Its own SRTLA ACK readmits it at once.
        conns[0].note_srtla_ack_proof(later);
        let _ = select_connection_idx(&mut conns, None, later, &enhanced());
        assert!(!conns[0].stall_gated);
        assert!(!conns[0].is_unacked_pulled());
        assert_eq!(conns[0].unacked_pulls(), 1);
    }

    #[test]
    fn missing_acks_wait_for_the_floor_on_a_fast_link() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conns = rt.block_on(create_test_connections(2));
        let now = now_ms();
        make_unacked(&mut conns[0], now, 40, now - (UNACKED_PULL_FLOOR_MS - 1));
        make_healthy_busy(&mut conns[1], now);

        let _ = select_connection_idx(&mut conns, None, now, &enhanced());
        assert!(!conns[0].stall_gated, "an ACK may still be on its way");
        assert_eq!(conns[0].unacked_pulls(), 0);
    }

    #[test]
    fn a_slow_link_is_judged_on_its_own_rtt() {
        // 150 ms slower than its sibling, steady: not a reason to pull it.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conns = rt.block_on(create_test_connections(2));
        let now = now_ms();
        make_unacked(&mut conns[0], now, 190, now - 180);
        conns[0].rtt.rtt_masd_ms = 10.0;
        make_healthy_busy(&mut conns[1], now);
        assert_eq!(
            conns[0].unacked_pull_wait_ms(STALL_ACK_STALE_MS),
            Some(230),
            "wait = srtt + 4 x jitter"
        );

        let _ = select_connection_idx(&mut conns, None, now, &enhanced());
        assert!(!conns[0].stall_gated);

        let later = now + 60;
        conns[0].last_received = Some(later);
        conns[1].last_ack_or_rtt_sample_ms = later;
        let _ = select_connection_idx(&mut conns, None, later, &enhanced());
        assert!(
            conns[0].stall_gated,
            "past its own RTT + jitter it is pulled"
        );
    }

    #[test]
    fn missing_acks_never_pull_the_last_link() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conns = rt.block_on(create_test_connections(2));
        let now = now_ms();
        make_unacked(&mut conns[0], now, 40, now - 500);
        make_unacked(&mut conns[1], now, 40, now - 500);

        let selected = select_connection_idx(&mut conns, None, now, &enhanced());
        assert!(selected.is_some());
        assert!(!conns[0].stall_gated && !conns[1].stall_gated);
    }

    #[test]
    fn missing_acks_need_a_baseline_and_a_full_count() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conns = rt.block_on(create_test_connections(3));
        let now = now_ms();
        // No RTT sample yet.
        conns[0].last_received = Some(now);
        conns[0].last_ack_or_rtt_sample_ms = now - 1_000;
        conns[0].unproven_sends = UNACKED_PULL_MIN_UNPROVEN_SENDS;
        conns[0].acks_owed_since_ms = now - 900;
        assert!(!conns[0].is_missing_acks(now, STALL_ACK_STALE_MS));
        // Never proven anything: dead-from-birth links are for the timeout.
        make_unacked(&mut conns[2], now, 40, now - 500);
        conns[2].last_ack_or_rtt_sample_ms = 0;
        assert!(!conns[2].is_missing_acks(now, STALL_ACK_STALE_MS));
        // Fewer than three ACK intervals owed.
        make_unacked(&mut conns[1], now, 40, now - 500);
        conns[1].acks_owed_since_ms = 0;
        assert!(!conns[1].is_missing_acks(now, STALL_ACK_STALE_MS));
    }

    #[test]
    fn the_send_that_completes_the_count_starts_the_clock() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conns = rt.block_on(create_test_connections(1));
        let c = &mut conns[0];
        let pkt = [0u8; 64];
        for i in 0..UNACKED_PULL_MIN_UNPROVEN_SENDS - 1 {
            let _ = c.queue_data_packet(&pkt, Some(i), 1_000 + u64::from(i));
        }
        assert_eq!(c.acks_owed_since_ms, 0);
        let _ = c.queue_data_packet(&pkt, Some(999), 5_000);
        assert_eq!(c.acks_owed_since_ms, 5_000);
        let _ = c.queue_data_packet(&pkt, Some(1000), 6_000);
        assert_eq!(c.acks_owed_since_ms, 5_000, "stamped once");
        c.note_srtla_ack_proof(7_000);
        assert_eq!(c.acks_owed_since_ms, 0, "proof clears it");
    }

    #[test]
    fn a_link_pulled_for_missing_acks_is_probed_faster() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conns = rt.block_on(create_test_connections(2));
        let now = now_ms();
        make_unacked(&mut conns[0], now, 40, now - 500);
        make_healthy_busy(&mut conns[1], now);
        let _ = select_connection_idx(&mut conns, None, now, &enhanced());
        assert!(conns[0].is_unacked_pulled());
        let due = (0..UNACKED_PULL_PROBE_ONE_IN_N * 3)
            .filter(|_| conns[0].stall_probe_due())
            .count();
        assert_eq!(due, 3);
    }

    #[test]
    fn a_higher_rtt_without_proof_does_not_end_a_missing_ack_pull() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conns = rt.block_on(create_test_connections(2));
        let now = now_ms();
        make_unacked(&mut conns[0], now, 40, now - UNACKED_PULL_FLOOR_MS);
        make_healthy_busy(&mut conns[1], now);
        let _ = select_connection_idx(&mut conns, None, now, &enhanced());
        assert!(conns[0].is_unacked_pulled());

        // A late cumulative SRT ACK: an RTT sample, no delivery proof. The wait
        // grows past the time owed, but the ACKs are still missing.
        let later = now + 1;
        conns[0].rtt.update_estimate(400, later);
        conns[1].last_ack_or_rtt_sample_ms = later;
        assert!(!conns[0].is_missing_acks(later, STALL_ACK_STALE_MS));
        let _ = select_connection_idx(&mut conns, None, later, &enhanced());
        assert!(conns[0].stall_gated, "only proof ends the pull");
        assert!(conns[0].is_unacked_pulled());

        conns[0].note_srtla_ack_proof(later);
        let _ = select_connection_idx(&mut conns, None, later, &enhanced());
        assert!(!conns[0].stall_gated);
    }

    #[test]
    fn a_pull_that_went_mute_returns_to_the_missing_ack_rule_when_the_link_speaks() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conns = rt.block_on(create_test_connections(2));
        let now = now_ms();
        make_unacked(&mut conns[0], now, 40, now - UNACKED_PULL_FLOOR_MS);
        conns[0].in_flight_packets = STALL_MIN_IN_FLIGHT_PACKETS;
        make_healthy_busy(&mut conns[1], now);
        let _ = select_connection_idx(&mut conns, None, now, &enhanced());
        assert!(conns[0].is_unacked_pulled());

        // Silent altogether for a while: the mute rule takes over.
        let mute_at = now + 300;
        conns[1].last_ack_or_rtt_sample_ms = mute_at;
        conns[1].last_received = Some(mute_at);
        let _ = select_connection_idx(&mut conns, None, mute_at, &enhanced());
        assert!(conns[0].stall_gated);
        assert!(!conns[0].is_unacked_pulled(), "pulled for silence now");

        // It hears the receiver again but has proven nothing: missing ACKs
        // again, with the faster probes.
        let spoke_at = mute_at + 10;
        conns[0].last_received = Some(spoke_at);
        conns[1].last_ack_or_rtt_sample_ms = spoke_at;
        conns[1].last_received = Some(spoke_at);
        let _ = select_connection_idx(&mut conns, None, spoke_at, &enhanced());
        assert!(conns[0].stall_gated);
        assert!(conns[0].is_unacked_pulled());
        let due = (0..UNACKED_PULL_PROBE_ONE_IN_N * 2)
            .filter(|_| conns[0].stall_probe_due())
            .count();
        assert_eq!(due, 2);
    }
}
