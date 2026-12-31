#[cfg(test)]
mod tests {
    use std::time::Duration;

    use srtla_core::connection::{PENDING_NAK_TIMEOUT_MS, SrtlaConnection};
    use srtla_core::utils::now_ms;
    use srtla_protocol::*;

    use crate::sender::{SEQUENCE_TRACKING_MAX_AGE_MS, SequenceTracker, attribute_nak};
    use crate::test_helpers::{
        advance_test_clock, create_test_connection, create_test_connections,
    };

    /// An enhanced mode NAK for a first send that no SRTLA ACK settles, charged
    /// the way the event loop charges it once the pending NAK times out.
    fn nak_lost(conn: &mut SrtlaConnection, seq: i32, now: u64) {
        conn.handle_nak(seq, false, now);
        conn.expire_pending_naks(now + PENDING_NAK_TIMEOUT_MS);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_connection_score() {
        let mut conn = create_test_connection().await;

        // Test basic score calculation
        let initial_score = conn.get_score();
        let expected_score = WINDOW_DEF * WINDOW_MULT;
        assert_eq!(initial_score, expected_score);

        // Test with in-flight packets
        conn.in_flight_packets = 5;
        let score_with_inflight = conn.get_score();
        let expected_with_inflight = (WINDOW_DEF * WINDOW_MULT) / (5 + 1);
        assert_eq!(score_with_inflight, expected_with_inflight);

        // Test disconnected connection
        conn.connected = false;
        assert_eq!(conn.get_score(), -1);
    }

    #[test]
    fn test_packet_tracking() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let current_time = now_ms();

        // Test packet registration using the public register_packet method
        let initial_in_flight = conn.in_flight_packets;

        // Register a packet directly
        conn.register_packet(100, current_time);

        assert_eq!(conn.in_flight_packets, initial_in_flight + 1);
        assert!(conn.packet_log.get(&100).unwrap().unwrap() > 0);

        // Test multiple packets
        for i in 1..=5 {
            conn.register_packet(100 + i, current_time);
        }
        assert_eq!(conn.in_flight_packets, initial_in_flight + 6);
    }

    #[test]
    fn test_srt_ack_handling() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let current_time = now_ms();

        // Register some packets
        for i in 1..=5 {
            conn.register_packet(i * 10, current_time);
        }
        let initial_in_flight = conn.in_flight_packets;
        assert_eq!(initial_in_flight, 5);

        // ACK the first three packets (acknowledge packets 10, 20, 30)
        conn.handle_srt_ack(30, now_ms(), true);

        // Should have reduced in-flight count
        assert!(conn.in_flight_packets < 5);

        // Test window increase behavior
        let initial_window = conn.window;
        conn.congestion.consecutive_acks_without_nak = 4; // Trigger window increase
        conn.congestion.last_window_increase_ms = now_ms() - 300; // Make sure enough time passed
        conn.handle_srt_ack(40, now_ms(), true);

        assert!(conn.window >= initial_window);
    }

    #[test]
    fn test_nak_handling() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let initial_window = conn.window;
        let current_time = now_ms();

        // Register packets first (simulate sending them)
        conn.register_packet(100, current_time);
        conn.register_packet(101, current_time);
        conn.register_packet(102, current_time);
        conn.register_packet(103, current_time);

        // Test single NAK
        nak_lost(&mut conn, 100, now_ms());
        assert_eq!(conn.congestion.nak_count, 1);
        assert!(conn.window < initial_window);
        assert_eq!(conn.congestion.nak_burst_count, 0);

        // Test NAK burst detection
        let current_time = now_ms();
        conn.congestion.last_nak_time_ms = current_time;

        // Simulate NAK burst (multiple NAKs within 1 second)
        conn.congestion.last_nak_time_ms = current_time;
        nak_lost(&mut conn, 101, now_ms());
        assert_eq!(conn.congestion.nak_burst_count, 2);

        nak_lost(&mut conn, 102, now_ms());
        assert_eq!(conn.congestion.nak_burst_count, 3);

        // Test fast recovery mode activation
        conn.window = 1500; // Low enough to trigger fast recovery
        nak_lost(&mut conn, 103, now_ms());
        assert!(conn.congestion.fast_recovery_mode);
    }

    #[test]
    fn test_nak_handling_with_logged_packet() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let initial_window = conn.window;
        let initial_nak_count = conn.congestion.nak_count;
        let current_time = now_ms();

        // Register a packet (simulate sending it)
        conn.register_packet(100, current_time);

        // Now handle a NAK for that same packet
        nak_lost(&mut conn, 100, now_ms());

        assert!(conn.window < initial_window, "Window should shrink on NAK");
        assert_eq!(
            conn.congestion.nak_count,
            initial_nak_count + 1,
            "NAK count should increment when packet is found"
        );
    }

    #[test]
    fn test_nak_burst_timing() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let current_time = now_ms();

        for i in 100..110 {
            conn.register_packet(i, current_time);
        }

        nak_lost(&mut conn, 100, current_time);
        assert_eq!(conn.congestion.nak_burst_count, 0);
        assert_eq!(conn.congestion.nak_count, 1);

        nak_lost(&mut conn, 101, current_time + 500);
        assert_eq!(conn.congestion.nak_burst_count, 2);
        assert_eq!(conn.congestion.nak_count, 2);

        nak_lost(&mut conn, 102, current_time + 500);
        assert_eq!(conn.congestion.nak_burst_count, 3);
        assert_eq!(conn.congestion.nak_count, 3);

        nak_lost(&mut conn, 103, current_time + 1_600);
        assert_eq!(conn.congestion.nak_burst_count, 0);
        assert_eq!(conn.congestion.nak_count, 4);
    }

    #[test]
    fn test_nak_burst_reset_on_timeout() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let current_time = now_ms();

        for i in 100..110 {
            conn.register_packet(i, current_time);
        }

        nak_lost(&mut conn, 100, current_time);
        nak_lost(&mut conn, 101, current_time);
        nak_lost(&mut conn, 102, current_time);
        assert_eq!(conn.congestion.nak_burst_count, 3);

        conn.perform_window_recovery(current_time);
        assert_eq!(conn.congestion.nak_burst_count, 3);

        conn.perform_window_recovery(current_time + 1_100);
        assert_eq!(conn.congestion.nak_burst_count, 0);
        assert_eq!(conn.congestion.nak_burst_start_time_ms, 0);
    }

    #[test]
    fn test_nak_not_found_doesnt_affect_stats() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let current_time = now_ms();

        conn.register_packet(100, current_time);

        let initial_nak_count = conn.congestion.nak_count;
        let initial_burst_count = conn.congestion.nak_burst_count;
        let initial_window = conn.window;

        let found = conn.handle_nak(999, false, now_ms());
        assert!(!found);
        assert_eq!(conn.congestion.nak_count, initial_nak_count);
        assert_eq!(conn.congestion.nak_burst_count, initial_burst_count);
        assert_eq!(conn.window, initial_window);
    }

    #[test]
    fn test_nak_burst_warning_threshold() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let current_time = now_ms();

        for i in 100..110 {
            conn.register_packet(i, current_time);
        }

        nak_lost(&mut conn, 100, current_time);
        nak_lost(&mut conn, 101, current_time);
        assert_eq!(conn.congestion.nak_burst_count, 2);

        nak_lost(&mut conn, 102, current_time);
        assert_eq!(conn.congestion.nak_burst_count, 3);

        nak_lost(&mut conn, 103, current_time + 1_100);
        assert_eq!(conn.congestion.nak_burst_count, 0);
    }

    #[test]
    fn test_nak_burst_reconnect_reset() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let current_time = now_ms();

        for i in 100..105 {
            conn.register_packet(i, current_time);
        }

        nak_lost(&mut conn, 100, now_ms());
        nak_lost(&mut conn, 101, now_ms());
        nak_lost(&mut conn, 102, now_ms());
        assert_eq!(conn.congestion.nak_burst_count, 3);
        assert!(conn.congestion.nak_burst_start_time_ms > 0);

        // Reconnect's socket work now lives in the shell; the pure state reset
        // is `reset_for_reconnect`, which is what this test asserts on.
        conn.reset_for_reconnect(now_ms());

        assert_eq!(conn.congestion.nak_burst_count, 0);
        assert_eq!(conn.congestion.nak_burst_start_time_ms, 0);
        assert_eq!(conn.congestion.nak_count, 0);
        assert_eq!(conn.congestion.last_nak_time_ms, 0);
    }

    #[test]
    fn socket_rebuild_keeps_the_bytes_sent() {
        // A short radio stall rebuilds the socket. The link's usage must survive
        // it, or every consumer of `bytes_sent_total` sees the counter run
        // backwards and loses what the link carried.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        conn.bitrate.update_on_send(1_316 * 100);

        conn.reset_for_reconnect(now_ms());

        assert_eq!(conn.bitrate.bytes_sent_total, 1_316 * 100);
        assert_eq!(conn.bitrate.current_bitrate_bps, 0.0);
    }

    #[test]
    fn socket_rebuild_keeps_the_retry_count() {
        // A rebuilt socket only proves the local bind worked. If it restarted
        // the fast attempts, a link whose path stays dead would retry every
        // second forever.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        conn.reconnection.connection_established_ms = 1;
        let now = now_ms();
        for i in 0..3 {
            conn.record_reconnect_attempt(now + i);
        }

        conn.reset_for_reconnect(now + 3);

        assert_eq!(conn.reconnection.reconnect_failure_count, 3);
    }

    #[test]
    fn test_srtla_ack_handling() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let current_time = now_ms();

        // Register some packets
        for i in 1..=3 {
            conn.register_packet(i * 100, current_time);
        }
        assert_eq!(conn.in_flight_packets, 3);

        // Test specific SRTLA ACK (using classic mode for original behavior)
        let found = conn.handle_srtla_ack_specific(200, true, now_ms());
        assert!(found);
        assert_eq!(conn.in_flight_packets, 2);

        // Test not found
        let not_found = conn.handle_srtla_ack_specific(999, true, now_ms());
        assert!(!not_found);
        assert_eq!(conn.in_flight_packets, 2);

        // Test global SRTLA ACK
        let initial_window = conn.window;
        conn.handle_srtla_ack_global();
        assert_eq!(conn.window, initial_window + 1);
    }

    #[test]
    fn cumulative_ack_only_measures_rtt_on_the_link_that_carried_the_seq() {
        // A link held out of the payload rotation carries duplicate probes, so
        // the same sequence sits in two links' packet logs. The cumulative ACK
        // is broadcast to both — it prunes both, because the receiver has the
        // data — but it must only measure the link that actually delivered it.
        // Measuring the probing link would fold the *healthy* link's round trip
        // into the estimator of the link whose lateness is the thing being
        // judged, inventing fast samples for a path that delivered nothing.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conns = rt.block_on(create_test_connections(2));
        let t0 = now_ms();

        // Link 0 carries the unique copy; link 1 holds a duplicate probe.
        conns[0].register_packet(30, t0);
        conns[1].register_packet(30, t0);

        // The ACK lands 40ms later. Link 0 owns seq 30; link 1 does not.
        conns[0].handle_srt_ack(30, t0 + 40, true);
        conns[1].handle_srt_ack(30, t0 + 40, false);

        assert!(
            conns[0].rtt.kalman_rtt.is_initialized(),
            "the carrying link must measure the round trip"
        );
        assert!(
            !conns[1].rtt.kalman_rtt.is_initialized(),
            "the probing link must not adopt the carrier's round trip"
        );
        assert_eq!(
            conns[1].in_flight_packets, 0,
            "...but it must still prune: the receiver does have the data"
        );
    }

    #[test]
    fn a_probe_survives_the_cumulative_ack_sweep_and_is_still_measurable() {
        // The race this exists to close. A slow link's probe is answered by its
        // own SRTLA ACK one long round trip later, but the *healthy* link
        // delivers the unique twin almost immediately, so the receiver's
        // cumulative ACK sweeps past that sequence first. While probes lived in
        // the shared packet log, the sweep deleted the entry and the probe's
        // own ACK then matched nothing: no delivery proof, no RTT sample, on
        // exactly the links whose recovery the probes exist to measure.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let t0 = now_ms();

        conn.queue_probe_packet(&[0u8; 100], 30, t0);
        assert_eq!(
            conn.in_flight_packets, 0,
            "a probe is not payload this link owes; it must not count in-flight"
        );

        // The healthy link delivers the twin; the cumulative ACK sweeps past 30.
        conn.handle_srt_ack(30, t0 + 40, false);

        // A full second later, this link's own ACK for the probe finally lands.
        assert!(
            conn.handle_srtla_ack_specific(30, false, t0 + 1000),
            "the probe must still be matchable after the sweep"
        );
        assert_eq!(
            conn.last_ack_or_rtt_sample_ms,
            t0 + 1000,
            "a delivered probe is delivery proof — what the rejoin dwell counts"
        );
        assert!(
            (conn.get_smooth_rtt_ms() - 1000.0).abs() < 1.0,
            "and it must measure the link's real round trip, got {}",
            conn.get_smooth_rtt_ms()
        );
    }

    #[test]
    fn a_probe_ack_does_not_grow_the_congestion_window() {
        // A probe proves the path delivers; it is not payload. Letting its ACK
        // grow the window would inflate the very score that makes a held-out
        // link seize the stream the moment it is readmitted.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let t0 = now_ms();

        conn.window = 5000;
        conn.queue_probe_packet(&[0u8; 100], 77, t0);
        assert!(conn.handle_srtla_ack_specific(77, false, t0 + 50));

        assert_eq!(
            conn.window, 5000,
            "a probe ACK must leave the congestion window alone"
        );
    }

    #[test]
    fn an_unanswered_probe_log_stays_bounded() {
        // Probes are only removed by their own ACK, which may never come.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let t0 = now_ms();

        for seq in 0..5000u32 {
            conn.queue_probe_packet(&[0u8; 100], seq, t0 + u64::from(seq));
        }
        assert!(
            conn.probe_log.len() <= srtla_core::config_snapshot::PROBE_LOG_SOFT_CAP,
            "probe log grew to {}",
            conn.probe_log.len()
        );
    }

    #[test]
    fn test_srtla_ack_feeds_the_smoothed_rtt() {
        // An SRTLA ACK is a per-link round trip: this link sent the sequence on
        // its own socket and the receiver acknowledged it back on that socket.
        // It used to be consumed for delivery proof only, with the send
        // timestamp discarded — which left a gated link, whose duplicate probes
        // earn nothing but these ACKs, driving its rejoin decision off a frozen
        // RTT estimate.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let t0 = now_ms();

        assert!(
            !conn.rtt.kalman_rtt.is_initialized(),
            "precondition: no RTT measured yet"
        );

        conn.register_packet(100, t0);
        assert!(conn.handle_srtla_ack_specific(100, false, t0 + 50));

        assert!(
            conn.rtt.kalman_rtt.is_initialized(),
            "the ACK's round trip must reach the estimator"
        );
        assert!(
            (conn.get_smooth_rtt_ms() - 50.0).abs() < 1.0,
            "smoothed RTT should be ~50ms, got {}",
            conn.get_smooth_rtt_ms()
        );
    }

    #[test]
    fn test_srtla_ack_rejects_implausible_round_trip() {
        // Same guard as every other RTT source: a zero-length round trip would
        // seed rtt_min_ms at zero and make the link look infinitely fast.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let t0 = now_ms();

        conn.register_packet(100, t0);
        conn.register_packet(200, t0);

        assert!(conn.handle_srtla_ack_specific(100, false, t0));
        assert!(
            !conn.rtt.kalman_rtt.is_initialized(),
            "a same-millisecond ACK is not a measurement"
        );

        assert!(conn.handle_srtla_ack_specific(200, false, t0 + 20_000));
        assert!(
            !conn.rtt.kalman_rtt.is_initialized(),
            "a 20s round trip is a clock jump, not a path measurement"
        );
    }

    #[test]
    fn test_classic_vs_enhanced_mode_ack_handling() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let current_time = now_ms();

        // Set up connection with some packets in flight
        conn.register_packet(100, current_time);
        conn.register_packet(200, current_time);
        conn.register_packet(300, current_time);
        assert_eq!(conn.in_flight_packets, 3);

        // Set window to a moderate value
        conn.window = 1500; // Below the threshold for classic mode increase
        let initial_window = conn.window;

        // Test CLASSIC MODE: Should use simple C logic
        // With in_flight_packets=3 and window=1500, condition should be true
        // 3 * 1000 = 3000 > 1500, so SHOULD increase in classic mode
        let found = conn.handle_srtla_ack_specific(100, true, now_ms()); // classic_mode = true
        assert!(found);
        assert_eq!(conn.window, initial_window + WINDOW_INCR - 1); // Should increase by WINDOW_INCR - 1
        assert_eq!(conn.in_flight_packets, 2); // Should decrease

        // Reset for enhanced mode test
        conn.window = initial_window;
        conn.register_packet(400, current_time); // Add another packet
        assert_eq!(conn.in_flight_packets, 3);

        // Test ENHANCED MODE: Should behave identically to classic for window growth
        // The only difference is quality scoring in connection selection
        // Reset connection state for enhanced mode test
        conn.window = 5000;
        conn.in_flight_packets = 0;

        // Add packets for testing
        conn.register_packet(200, current_time);
        conn.register_packet(300, current_time);
        conn.register_packet(400, current_time);
        conn.register_packet(500, current_time);
        conn.register_packet(600, current_time);
        conn.register_packet(700, current_time);
        assert_eq!(conn.in_flight_packets, 6);

        // First ACK - should NOT increase window immediately (boundary case: 5*1000 > 5000 is false)
        // ACK decrements in_flight 6→5, then check: 5*1000 > 5000? NO (boundary)
        let found2 = conn.handle_srtla_ack_specific(200, false, now_ms());
        assert!(found2);
        assert_eq!(conn.window, 5000); // Boundary case - no increase
        assert_eq!(conn.in_flight_packets, 5);

        // Add more to get above threshold
        conn.register_packet(800, current_time);
        conn.register_packet(900, current_time);
        assert_eq!(conn.in_flight_packets, 7);

        // Second ACK - decrements 7→6, check: 6*1000 > 5000 → TRUE, increase!
        let found3 = conn.handle_srtla_ack_specific(300, false, now_ms());
        assert!(found3);
        assert_eq!(conn.window, 5000 + WINDOW_INCR - 1); // Should increase by WINDOW_INCR - 1
        assert_eq!(conn.in_flight_packets, 6);
    }

    #[test]
    fn test_keepalive_needs() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());

        let now = now_ms();

        // Should need keepalive initially (last_keepalive_sent is None)
        assert!(conn.needs_keepalive(now));

        // After sending keepalive, should not need immediately
        conn.last_keepalive_sent = Some(now);
        assert!(!conn.needs_keepalive(now));

        // After timeout, should need again (stamp IDLE_TIME + 1 seconds in the past)
        conn.last_keepalive_sent = Some(now - (IDLE_TIME + 1) * 1000);
        assert!(conn.needs_keepalive(now));
    }

    #[test]
    fn test_keepalive_does_not_slip_a_tick_on_service_jitter() {
        // Housekeeping stamps the keepalive with the time its 1 s tick was
        // serviced. The next tick serviced a few ms earlier relative to its
        // deadline still owes a keepalive, or the echo gap doubles to 2 s.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let now = now_ms();

        conn.last_keepalive_sent = Some(now - IDLE_TIME * 1000 + 3);
        assert!(conn.needs_keepalive(now));
        // Half a tick is still too soon.
        conn.last_keepalive_sent = Some(now - 400);
        assert!(!conn.needs_keepalive(now));
    }

    #[test]
    fn test_unarmed_keepalive_echo_is_still_delivery_proof() {
        // The RTT probe is armed only after 3 s without a sample; the echo
        // proves the path either way, and the stall latch rejoins on it.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let now = now_ms();

        conn.rtt.last_rtt_measurement_ms = now;
        let echo = conn.keepalive_packet(now);
        assert!(!conn.rtt.waiting_for_keepalive_response);

        conn.handle_keepalive_echo(&echo, now + 20);
        assert_eq!(conn.last_ack_or_rtt_sample_ms, now + 20);

        // A bare echo without our timestamp proves nothing.
        conn.last_ack_or_rtt_sample_ms = 0;
        conn.handle_keepalive_echo(&SRTLA_TYPE_KEEPALIVE.to_be_bytes(), now + 40);
        assert_eq!(conn.last_ack_or_rtt_sample_ms, 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_link_is_judged_to_deliver_nothing_by_its_data_not_its_keepalives() {
        let mut conn = create_test_connection().await;
        let start = now_ms();
        let send = |conn: &mut SrtlaConnection, seq: u32, at: u64| {
            let mut pkt = vec![0u8; 1316];
            pkt[..4].copy_from_slice(&seq.to_be_bytes());
            conn.queue_data_packet(&pkt, Some(seq), at);
            conn.take_batch(at);
        };
        let echo = |conn: &mut SrtlaConnection, at: u64| {
            let ka = conn.keepalive_packet(at);
            conn.handle_keepalive_echo(&ka, at + 30);
        };

        // A link never given work is healthy however long it stays idle.
        for s in 1..=10 {
            echo(&mut conn, start + s * 1_000);
        }
        assert!(!conn.delivers_nothing(start + 11_000));

        // Fewer packets than two receiver ACK intervals may all be live.
        let t = start + 11_000;
        for seq in 0..19 {
            send(&mut conn, seq, t);
        }
        echo(&mut conn, t + 1_000);
        assert!(!conn.delivers_nothing(t + 10_000));

        // One more, and all of them get 2 s from then: the nineteen before the
        // pause may have arrived without filling an ACK interval. Keepalive
        // echoes in between do not count as delivery.
        send(&mut conn, 19, t + 10_000);
        let t = t + 10_000;
        assert!(!conn.delivers_nothing(t + 1_999));
        assert!(conn.delivers_nothing(t + 2_000));
        echo(&mut conn, t + 2_000);
        assert!(conn.delivers_nothing(t + 2_100));

        // The first SRTLA ACK on the link clears it.
        conn.note_srtla_ack_arrival(&[7], t + 2_200);
        assert!(!conn.delivers_nothing(t + 2_200));
        assert!(!conn.delivers_nothing(t + 60_000));

        // Packets sent before registration say nothing about the link.
        for seq in 100..130 {
            send(&mut conn, seq, t + 60_000);
        }
        assert!(conn.delivers_nothing(t + 63_000));
        conn.clear_pre_registration_state(t + 63_000);
        assert!(!conn.delivers_nothing(t + 63_000));
    }

    #[test]
    fn a_full_queue_does_not_use_up_a_re_test() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let t = now_ms();
        conn.stall_gated = true;
        let mut pkt = [0u8; 188];
        pkt[..4].copy_from_slice(&7u32.to_be_bytes());
        for seq in 0..20 {
            conn.queue_data_packet(&pkt, Some(seq), t);
            conn.flush_batch(t, |b| Ok::<_, ()>(b.len())).unwrap();
        }
        let t = t + 3_000;
        assert!(conn.delivers_nothing(t));
        // The kernel takes nothing, so the queue fills up.
        for seq in 100..2_000 {
            conn.queue_data_packet(&pkt, Some(seq), t);
        }
        for _ in 0..20 {
            assert_eq!(conn.maybe_queue_probe_packet(&pkt, 7, t), None);
        }
        conn.flush_batch(t, |b| Ok::<_, ()>(b.len())).unwrap();
        assert!(conn.maybe_queue_probe_packet(&pkt, 7, t).is_some());
    }

    #[test]
    fn test_same_millisecond_keepalive_echo_is_delivery_proof() {
        // On a sub-millisecond path (LAN, veth) the echo returns inside the
        // tick it was sent in: a 0 ms round trip. Not an RTT sample, but still
        // proof, or a latched link there can never hold proof between its
        // sparse probe ACKs and never finishes its rejoin dwell.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let now = now_ms();

        let echo = conn.keepalive_packet(now);
        conn.handle_keepalive_echo(&echo, now);
        assert_eq!(conn.last_ack_or_rtt_sample_ms, now);

        // An echo stamped in the future is garbage, not proof.
        conn.last_ack_or_rtt_sample_ms = 0;
        let future = conn.keepalive_packet(now + 5_000);
        conn.handle_keepalive_echo(&future, now);
        assert_eq!(conn.last_ack_or_rtt_sample_ms, 0);
    }

    #[test]
    fn test_rtt_measurement_needs() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());

        // Should need RTT measurement initially
        assert!(conn.needs_rtt_measurement(now_ms()));

        // After waiting for response, should not need
        conn.rtt.waiting_for_keepalive_response = true;
        assert!(!conn.needs_rtt_measurement(now_ms()));

        // After timeout, should need again
        conn.rtt.waiting_for_keepalive_response = false;
        conn.rtt.last_rtt_measurement_ms = now_ms() - 4000;
        assert!(conn.needs_rtt_measurement(now_ms()));
    }

    #[test]
    fn test_window_recovery() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());

        // Simulate some NAKs to reduce window
        for _ in 0..5 {
            conn.handle_nak(100, false, now_ms());
        }
        let reduced_window = conn.window;

        // Simulate time passing without NAKs
        conn.congestion.last_nak_time_ms = now_ms() - 3000;
        conn.congestion.last_window_increase_ms = now_ms() - 2500;

        conn.perform_window_recovery(now_ms());
        assert!(conn.window > reduced_window);
    }

    #[test]
    fn test_reconnect_logic() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());

        // Injected clock: the whole reconnect-backoff decision is exercised at
        // chosen instants, so the test no longer races two real-clock reads.
        let now = now_ms();

        // Should allow first reconnect attempt
        assert!(conn.should_attempt_reconnect(now));

        // Record attempt
        conn.record_reconnect_attempt(now);
        assert_eq!(conn.reconnection.reconnect_failure_count, 1);

        // Should not allow immediate retry
        assert!(!conn.should_attempt_reconnect(now));

        // Test backoff behavior
        let initial_time = conn.reconnection.last_reconnect_attempt_ms;
        assert!(initial_time > 0);

        // Test reconnect success
        conn.mark_reconnect_success();
        assert_eq!(conn.reconnection.reconnect_failure_count, 0);
    }

    #[test]
    fn test_timeout_detection() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());

        // Fresh connection should not be timed out
        assert!(!conn.is_timed_out(now_ms()));

        // Stamp last_received CONN_TIMEOUT + 1 seconds in the past.
        conn.last_received = Some(now_ms() - (CONN_TIMEOUT + 1) * 1000);
        assert!(conn.is_timed_out(now_ms()));

        // Disconnected connection should be timed out
        conn.connected = false;
        assert!(conn.is_timed_out(now_ms()));
    }

    /// Deterministic timeout on the single monotonic clock: `is_timed_out` reads
    /// `now_ms()` and compares against the `last_received` stamp, so the test picks
    /// the stamp instead of advancing a virtual clock. A stamp within `CONN_TIMEOUT`
    /// is live; one past the window trips it. Completes in microseconds, no sleep.
    #[test]
    fn monotonic_clock_timeout() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let now = now_ms();

        conn.last_received = Some(now);
        assert!(!conn.is_timed_out(now_ms()), "a just-received link is live");

        conn.last_received = Some(now - (CONN_TIMEOUT + 1) * 1000);
        assert!(
            conn.is_timed_out(now_ms()),
            "a stamp past CONN_TIMEOUT must mark the link timed out"
        );
    }

    /// A freshly created connected link is not timed out: its `last_received` stamp
    /// is essentially `now_ms()`, so the monotonic difference is far below
    /// `CONN_TIMEOUT`. Guards against the timeout tripping on a live link.
    #[test]
    fn fresh_link_not_timed_out_yet() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let conn = rt.block_on(create_test_connection());
        assert!(
            !conn.is_timed_out(now_ms()),
            "a freshly created link must not be timed out"
        );
    }

    #[test]
    fn test_connection_state_management() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());

        assert!(conn.connected);

        // Test manual disconnection by setting connected = false
        conn.connected = false;
        assert!(!conn.connected);
        assert_eq!(conn.get_score(), -1);
    }

    #[test]
    fn test_connection_recovery_mode() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());

        // Initial state
        assert!(conn.connected);
        assert!(conn.get_score() > 0);
        let initial_window = conn.window;

        // Mark for recovery (C-style)
        conn.mark_for_recovery();

        // Connection should now be marked disconnected until registration succeeds
        assert!(!conn.connected);

        // Should be in recovery mode with reset state
        assert!(conn.is_timed_out(now_ms()));
        assert_eq!(conn.window, WINDOW_DEF * WINDOW_MULT);
        assert_eq!(conn.in_flight_packets, 0);

        // Score should now be -1 because the link is considered disconnected until REG3
        assert_eq!(conn.get_score(), -1);

        // Verify window was reset (note: WINDOW_DEF == initial_window by default)
        assert_eq!(conn.window, initial_window);
    }

    #[test]
    fn test_nak_statistics() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let current_time = now_ms();

        assert_eq!(conn.congestion.nak_count, 0);
        assert_eq!(conn.congestion.nak_burst_count, 0);
        assert_eq!(conn.time_since_last_nak_ms(current_time), None);

        conn.register_packet(100, current_time);
        nak_lost(&mut conn, 100, now_ms());
        assert_eq!(conn.congestion.nak_count, 1);
        assert_eq!(conn.congestion.nak_burst_count, 0);
        assert!(conn.time_since_last_nak_ms(now_ms()).is_some());

        let time_since = conn.time_since_last_nak_ms(now_ms()).unwrap();
        assert!(time_since < 1000); // Should be very recent
    }

    #[test]
    fn test_fast_recovery_mode() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let current_time = now_ms();

        assert!(!conn.congestion.fast_recovery_mode);

        // Register packet first, then reduce window to trigger fast recovery
        conn.register_packet(100, current_time);
        conn.window = 1500;
        nak_lost(&mut conn, 100, now_ms());

        assert!(conn.congestion.fast_recovery_mode);

        // Test recovery exit condition
        conn.window = 15_000;
        conn.register_packet(200, current_time);
        conn.handle_srtla_ack_specific(200, false, now_ms());

        assert!(!conn.congestion.fast_recovery_mode);
    }

    #[test]
    fn test_packet_log_capacity() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let current_time = now_ms();

        // Add more packets than default capacity - HashMap grows dynamically
        for i in 0..(PKT_LOG_SIZE + 10) {
            conn.register_packet(i as i32, current_time);
        }

        // HashMap stores all packets (no wraparound like fixed array)
        assert_eq!(conn.packet_log.len(), PKT_LOG_SIZE + 10);
        assert_eq!(conn.in_flight_packets, PKT_LOG_SIZE as i32 + 10);

        // Verify that packets can be found and acknowledged
        let recent_seq = (PKT_LOG_SIZE + 5) as i32;
        conn.handle_srt_ack(recent_seq, now_ms(), true);

        // Should have reduced in-flight count and removed acked packets from log
        assert!(conn.in_flight_packets < PKT_LOG_SIZE as i32 + 10);
    }

    #[test]
    fn test_progressive_window_recovery_rates() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let current_time = now_ms();

        // Reduce window through NAKs
        conn.register_packet(100, current_time);
        nak_lost(&mut conn, 100, now_ms());
        let reduced_window = conn.window;

        // Test 1: Recent NAKs (<5 seconds) - should recover at 25% rate (minimal)
        conn.congestion.last_nak_time_ms = now_ms() - 3000; // 3 seconds ago
        conn.congestion.last_window_increase_ms = now_ms() - 2500; // Allow recovery
        let before_recovery = conn.window;
        conn.perform_window_recovery(now_ms());
        let recovery_amount_25 = conn.window - before_recovery;
        // Should be WINDOW_INCR * 1 / 4 = 30 / 4 = 7 (rounded down)
        assert_eq!(
            recovery_amount_25,
            WINDOW_INCR / 4,
            "Recent NAKs should recover at 25% rate"
        );

        // Test 2: 5-7 seconds since last NAK - should recover at 50% rate (slow)
        conn.window = reduced_window;
        conn.congestion.last_nak_time_ms = now_ms() - 6000; // 6 seconds ago
        conn.congestion.last_window_increase_ms = now_ms() - 2500; // Allow recovery
        let before_recovery = conn.window;
        conn.perform_window_recovery(now_ms());
        let recovery_amount_50 = conn.window - before_recovery;
        // Should be WINDOW_INCR * 1 / 2 = 30 / 2 = 15
        assert_eq!(
            recovery_amount_50,
            WINDOW_INCR / 2,
            "5-7 seconds should recover at 50% rate"
        );

        // Test 3: 7-10 seconds since last NAK - should recover at 100% rate (moderate)
        conn.window = reduced_window;
        conn.congestion.last_nak_time_ms = now_ms() - 8000; // 8 seconds ago
        conn.congestion.last_window_increase_ms = now_ms() - 2500; // Allow recovery
        let before_recovery = conn.window;
        conn.perform_window_recovery(now_ms());
        let recovery_amount_100 = conn.window - before_recovery;
        // Should be WINDOW_INCR * 1 = 30
        assert_eq!(
            recovery_amount_100, WINDOW_INCR,
            "7-10 seconds should recover at 100% rate"
        );

        // Test 4: 10+ seconds since last NAK - should recover at 200% rate (aggressive)
        conn.window = reduced_window;
        conn.congestion.last_nak_time_ms = now_ms() - 11000; // 11 seconds ago
        conn.congestion.last_window_increase_ms = now_ms() - 2500; // Allow recovery
        let before_recovery = conn.window;
        conn.perform_window_recovery(now_ms());
        let recovery_amount_200 = conn.window - before_recovery;
        // Should be WINDOW_INCR * 2 = 30 * 2 = 60
        assert_eq!(
            recovery_amount_200,
            WINDOW_INCR * 2,
            "10+ seconds should recover at 200% rate"
        );

        // Verify progressive rates: 25% < 50% < 100% < 200%
        assert!(recovery_amount_25 < recovery_amount_50);
        assert!(recovery_amount_50 < recovery_amount_100);
        assert!(recovery_amount_100 < recovery_amount_200);
    }

    #[test]
    fn test_progressive_recovery_with_fast_mode() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let current_time = now_ms();

        // Reduce window and trigger fast recovery mode
        conn.register_packet(100, current_time);
        conn.window = 1500;
        nak_lost(&mut conn, 100, now_ms());
        assert!(conn.congestion.fast_recovery_mode);

        let reduced_window = conn.window;

        // Test fast mode with recent NAKs - should be 25% * 2 = 50% of normal rate
        conn.congestion.last_nak_time_ms = now_ms() - 3000; // 3 seconds ago
        conn.congestion.last_window_increase_ms = now_ms() - 600; // Allow fast recovery timing
        let before_recovery = conn.window;
        conn.perform_window_recovery(now_ms());
        let fast_recovery_25 = conn.window - before_recovery;
        // Should be WINDOW_INCR * 2 / 4 = 30 * 2 / 4 = 15
        assert_eq!(
            fast_recovery_25,
            (WINDOW_INCR * 2) / 4,
            "Fast mode recent NAKs should be 50% of normal rate"
        );

        // Test fast mode with 10+ seconds - should be 200% * 2 = 400% of normal rate
        conn.window = reduced_window;
        conn.congestion.last_nak_time_ms = now_ms() - 11000; // 11 seconds ago
        conn.congestion.last_window_increase_ms = now_ms() - 600; // Allow fast recovery timing
        let before_recovery = conn.window;
        conn.perform_window_recovery(now_ms());
        let fast_recovery_200 = conn.window - before_recovery;
        // Should be WINDOW_INCR * 2 * 2 = 30 * 2 * 2 = 120
        assert_eq!(
            fast_recovery_200,
            WINDOW_INCR * 2 * 2,
            "Fast mode 10+ seconds should be 400% of normal rate"
        );

        // Fast recovery should be significantly faster than normal
        assert!(fast_recovery_200 > WINDOW_INCR * 2);
    }

    #[test]
    fn test_progressive_recovery_timing_constraints() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut conn = rt.block_on(create_test_connection());
        let current_time = now_ms();

        // Reduce window
        conn.register_packet(100, current_time);
        nak_lost(&mut conn, 100, now_ms());
        let reduced_window = conn.window;

        // Test normal mode timing constraint (2000ms min wait + 1000ms increment wait)
        conn.congestion.last_nak_time_ms = now_ms() - 8000; // 8 seconds ago (should trigger)
        conn.congestion.last_window_increase_ms = now_ms() - 500; // Too recent
        let before = conn.window;
        conn.perform_window_recovery(now_ms());
        // Should NOT recover because increment wait time not met
        assert_eq!(
            conn.window, before,
            "Should not recover when timing constraint not met"
        );

        // Now allow enough time
        conn.congestion.last_window_increase_ms = now_ms() - 1500; // Enough time
        conn.perform_window_recovery(now_ms());
        // Should recover now
        assert!(
            conn.window > before,
            "Should recover when timing constraint is met"
        );

        // Test fast mode timing constraint (500ms min wait + 300ms increment wait)
        conn.window = reduced_window;
        conn.congestion.fast_recovery_mode = true;
        conn.congestion.last_nak_time_ms = now_ms() - 8000; // 8 seconds ago
        conn.congestion.last_window_increase_ms = now_ms() - 200; // Too recent even for fast mode
        let before_fast = conn.window;
        conn.perform_window_recovery(now_ms());
        // Should NOT recover
        assert_eq!(
            conn.window, before_fast,
            "Fast mode should not recover when timing constraint not met"
        );

        // Now allow enough time for fast mode
        conn.congestion.last_window_increase_ms = now_ms() - 400; // Enough for fast mode
        conn.perform_window_recovery(now_ms());
        // Should recover now
        assert!(
            conn.window > before_fast,
            "Fast mode should recover when timing constraint is met"
        );
    }

    /// Build a minimal 16-byte SRT control packet carrying `srt_type` in the
    /// first two bytes (big-endian).
    fn make_srt_control(srt_type: u16) -> [u8; 16] {
        let mut pkt = [0u8; 16];
        pkt[0..2].copy_from_slice(&srt_type.to_be_bytes());
        pkt
    }

    /// Covers the ACK fan-out in `process_connection_events`: an SRT ACK is
    /// broadcast to *every* uplink and is cumulative, so each link clears its own
    /// in-flight packets with seq ≤ ack; a NAK is never broadcast. We first lock
    /// the broadcast *predicate* (an ACK classifies as ACK; a NAK / data packet
    /// does not), then drive the real cumulative `handle_srt_ack`
    /// (`connection/ack_nak.rs`) across a 3-uplink pool and assert in-flight drops
    /// only where seq ≤ ack.
    #[test]
    fn ack_reduces_in_flight() {
        // -- broadcast eligibility predicate --
        let ack_pkt = make_srt_control(SRT_TYPE_ACK);
        let nak_pkt = make_srt_control(SRT_TYPE_NAK);
        let data_pkt = make_srt_control(SRT_TYPE_DATA);
        assert!(
            ControlPacket::is_srt_ack(&ack_pkt),
            "an ACK packet must be ACK-classified (broadcast-eligible)"
        );
        assert!(
            !ControlPacket::is_srt_ack(&nak_pkt),
            "a NAK packet is not an ACK"
        );
        assert_eq!(
            ControlPacket::packet_type(&nak_pkt),
            Some(SRT_TYPE_NAK),
            "the NAK packet must classify as NAK"
        );
        assert!(
            !ControlPacket::is_srt_ack(&data_pkt),
            "an SRT data packet is never ACK-broadcast-eligible"
        );

        // -- cumulative ACK reduces in-flight on the correct uplink(s) --
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut connections = rt.block_on(create_test_connections(3));
        let now = now_ms();

        // uplink 0 sent 10/20/30 ; uplink 1 sent 15/25 ; uplink 2 sent 100 (beyond ack)
        connections[0].register_packet(10, now);
        connections[0].register_packet(20, now);
        connections[0].register_packet(30, now);
        connections[1].register_packet(15, now);
        connections[1].register_packet(25, now);
        connections[2].register_packet(100, now);
        assert_eq!(connections[0].in_flight_packets, 3);
        assert_eq!(connections[1].in_flight_packets, 2);
        assert_eq!(connections[2].in_flight_packets, 1);

        // Broadcast a cumulative ACK of 30 to every uplink, exactly as
        // process_connection_events does. Uplink 0 carried seq 30, so only it
        // is told it owns the ACK; the others prune without measuring.
        for (i, c) in connections.iter_mut().enumerate() {
            c.handle_srt_ack(30, now_ms(), i == 0);
        }

        assert_eq!(
            connections[0].in_flight_packets, 0,
            "uplink 0: 10/20/30 all ≤ 30, cleared"
        );
        assert_eq!(
            connections[1].in_flight_packets, 0,
            "uplink 1: 15/25 ≤ 30, cleared"
        );
        assert_eq!(
            connections[2].in_flight_packets, 1,
            "uplink 2: seq 100 > 30 stays in-flight (ACK is cumulative, not blanket)"
        );
    }

    /// NAKs are attributed to the uplink that originally sent the sequence,
    /// tracked via the `SequenceTracker`. Forward seq S on uplink 1, record it in
    /// the tracker, inject a NAK for S through the production `attribute_nak`, and
    /// assert only uplink 1 is penalized (nak_count++ and in-flight−−); the other
    /// uplinks are untouched.
    #[test]
    fn nak_attributed_to_sending_uplink() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut connections = rt.block_on(create_test_connections(3));
        let now = now_ms();

        let seq: u32 = 500;
        // Uplink 1 is the sender: register in its packet_log + record attribution.
        connections[1].register_packet(seq as i32, now);
        let mut seq_tracker = SequenceTracker::new();
        seq_tracker.insert(seq, connections[1].conn_id, now);

        let before: Vec<i32> = connections.iter().map(|c| c.congestion.nak_count).collect();
        let before_inflight = connections[1].in_flight_packets;

        let counted = attribute_nak(&mut connections, &seq_tracker, seq, false, now);
        for c in connections.iter_mut() {
            c.expire_pending_naks(now + PENDING_NAK_TIMEOUT_MS);
        }

        assert_eq!(
            counted,
            Some(1),
            "the NAK must be attributed to the uplink that sent the sequence"
        );
        assert_eq!(
            connections[1].congestion.nak_count,
            before[1] + 1,
            "sending uplink's nak_count increments"
        );
        assert_eq!(
            connections[1].in_flight_packets,
            before_inflight - 1,
            "sending uplink's in-flight decreases"
        );
        assert_eq!(
            connections[0].congestion.nak_count, before[0],
            "uplink 0 (did not send S) is untouched"
        );
        assert_eq!(
            connections[2].congestion.nak_count, before[2],
            "uplink 2 (did not send S) is untouched"
        );
    }

    /// The NAK fallback: when the sequence is *not* tracked the sender scans
    /// uplinks and lets the one still holding it in its packet_log account the
    /// NAK. Because a sequence only ever lives in its real sender's packet_log,
    /// the fallback still lands on the originating uplink. A sequence held by NO
    /// uplink is silently ignored, never double-counted, never a panic.
    #[test]
    fn nak_unknown_uplink_fallback() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut connections = rt.block_on(create_test_connections(3));
        let now = now_ms();
        let seq_tracker = SequenceTracker::new(); // deliberately empty: nothing tracked

        // (a) untracked but present in uplink 2's packet_log → fallback finds it.
        let known: u32 = 700;
        connections[2].register_packet(known as i32, now);
        let before2 = connections[2].congestion.nak_count;

        let counted = attribute_nak(&mut connections, &seq_tracker, known, false, now);
        for c in connections.iter_mut() {
            c.expire_pending_naks(now + PENDING_NAK_TIMEOUT_MS);
        }
        assert_eq!(
            counted,
            Some(2),
            "fallback attributes the NAK to the uplink still holding the sequence"
        );
        assert_eq!(connections[2].congestion.nak_count, before2 + 1);
        assert_eq!(connections[0].congestion.nak_count, 0);
        assert_eq!(connections[1].congestion.nak_count, 0);

        // (b) truly unknown: not tracked and in no packet_log → no-op.
        let counts_before: Vec<i32> = connections.iter().map(|c| c.congestion.nak_count).collect();
        let counted_unknown = attribute_nak(&mut connections, &seq_tracker, 999_999, false, now);
        for c in connections.iter_mut() {
            c.expire_pending_naks(now + PENDING_NAK_TIMEOUT_MS);
        }
        assert_eq!(
            counted_unknown, None,
            "a sequence no uplink holds is attributable to none"
        );
        let counts_after: Vec<i32> = connections.iter().map(|c| c.congestion.nak_count).collect();
        assert_eq!(
            counts_before, counts_after,
            "an unattributable NAK must not perturb any uplink"
        );
    }

    /// Dedup within the suppression window. Dedup is structural: `handle_nak`
    /// removes the sequence from the packet_log, so a *second* NAK for the same
    /// sequence finds nothing and `handle_nak` returns false (not counted). Inside
    /// the `SequenceTracker` window both NAKs route to the same uplink, and the
    /// attribution short-circuit keeps the duplicate from falling through to
    /// another link. We assert single accounting under a *paused* virtual clock
    /// (no real sleep); the tracker's own window is driven with explicit timestamps.
    #[tokio::test(start_paused = true)]
    async fn nak_dedup_within_window() {
        let mut connections = create_test_connections(2).await;
        let base = now_ms();

        let seq: u32 = 800;
        connections[0].register_packet(seq as i32, base);
        let mut seq_tracker = SequenceTracker::new();
        seq_tracker.insert(seq, connections[0].conn_id, base);
        assert_eq!(connections[0].in_flight_packets, 1);

        // First sighting inside the window: counted once on the sending uplink.
        let first = attribute_nak(&mut connections, &seq_tracker, seq, false, base);
        assert_eq!(first, Some(0));
        connections[0].expire_pending_naks(base + PENDING_NAK_TIMEOUT_MS);
        assert_eq!(
            connections[0].congestion.nak_count, 1,
            "first NAK is counted"
        );
        assert_eq!(
            connections[0].in_flight_packets, 0,
            "first NAK clears the in-flight packet"
        );

        // Advance the paused clock well within the tracking window (no real sleep).
        advance_test_clock(Duration::from_millis(50)).await;
        let within = base + 50;
        // 50ms must be inside the dedup window (checked at compile time).
        const { assert!(50 < SEQUENCE_TRACKING_MAX_AGE_MS) };
        assert_eq!(
            seq_tracker.get(seq, within),
            Some(connections[0].conn_id),
            "the tracker still resolves the sequence to uplink 0 inside the window"
        );

        // Duplicate NAK inside the window: routed to the same uplink, whose
        // packet_log no longer holds the sequence → not re-counted, and the
        // short-circuit keeps the other uplink clean.
        let dup = attribute_nak(&mut connections, &seq_tracker, seq, false, within);
        for c in connections.iter_mut() {
            c.expire_pending_naks(within + PENDING_NAK_TIMEOUT_MS);
        }
        assert_eq!(
            dup, None,
            "the duplicate NAK is a no-op (single accounting)"
        );
        assert_eq!(
            connections[0].congestion.nak_count, 1,
            "duplicate NAK within the window is NOT double-counted"
        );
        assert_eq!(
            connections[0].in_flight_packets, 0,
            "in-flight stays cleared after the duplicate"
        );
        assert_eq!(
            connections[1].congestion.nak_count, 0,
            "the duplicate never leaks onto another uplink"
        );
    }

    /// Link 0 loses the original, the retransmit rides link 1 (the best-path
    /// override sends R-flagged packets to the best link), and libsrt repeats
    /// the loss report while the retransmit is still in flight. The repeated
    /// NAK resolves to link 1 through the tracker and clears its resend entry,
    /// but link 1 lost nothing, so its window and NAK count stay as they were.
    #[tokio::test]
    async fn repeated_nak_after_retransmit_link_switch_is_not_charged_to_the_retransmit_link() {
        let mut connections = create_test_connections(2).await;
        let base = now_ms();
        let seq: u32 = 900;
        let mut seq_tracker = SequenceTracker::new();

        // The original goes out on link 0, which drops it.
        connections[0].register_packet(seq as i32, base);
        seq_tracker.insert(seq, connections[0].conn_id, base);

        let first = attribute_nak(&mut connections, &seq_tracker, seq, false, base + 30);
        assert_eq!(
            first,
            Some(0),
            "the first loss report charges the link that lost the original"
        );
        let link0_naks = connections[0].congestion.nak_count;
        let link1_naks = connections[1].congestion.nak_count;
        let link1_window = connections[1].window;
        let link1_in_flight = connections[1].in_flight_packets;

        // The retransmit goes out on link 1. `forward_via_connection` moves the
        // tracker entry when it queues the packet, and the batch flush then
        // logs the R-flagged copy in link 1's packet log as a resend.
        let mut r_flagged = [0u8; 20];
        r_flagged[..4].copy_from_slice(&seq.to_be_bytes());
        r_flagged[4] = 0x04;
        connections[1].queue_data_packet(&r_flagged, Some(seq), base + 40);
        assert_eq!(connections[1].take_batch(base + 40).len(), 1);
        seq_tracker.insert(seq, connections[1].conn_id, base + 40);
        assert_eq!(connections[1].in_flight_packets, link1_in_flight + 1);

        let repeated = attribute_nak(&mut connections, &seq_tracker, seq, false, base + 60);
        assert_eq!(
            repeated,
            Some(1),
            "the repeated loss report resolves to the link that carries the retransmit"
        );
        assert_eq!(
            connections[1].congestion.nak_count, link1_naks,
            "link 1 is not charged a NAK for a loss on link 0"
        );
        assert_eq!(
            connections[1].window, link1_window,
            "link 1's window is untouched by the repeated report"
        );
        assert_eq!(
            connections[1].in_flight_packets, link1_in_flight,
            "the repeated report still clears the resend entry"
        );
        assert_eq!(
            connections[0].congestion.nak_count, link0_naks,
            "link 0 is not charged for the repeated report"
        );
    }

    #[tokio::test]
    async fn srt_ack_field_is_the_first_sequence_still_owed() {
        // Issue #25: an SRT ACK carries last-received + 1. That packet is
        // usually still in flight, so reading the field as delivered took its
        // few-millisecond age as a round trip (6-8 ms on 70 ms links) and
        // pruned it from the in-flight count.
        use srtla_core::connection::SrtlaIncoming;

        use crate::sender::process_connection_events;

        let mut conns = create_test_connections(1).await;
        let now = now_ms();
        let conn_id = conns[0].conn_id;
        let mut seq_tracker = SequenceTracker::new();
        // The handler reads the real clock, so a sample only grows with the
        // time between that read and this one. Sending 100 long before 101
        // lets a lower bound alone tell the two samples apart.
        for (seq, sent) in [(100u32, now - 500), (101, now - 2)] {
            conns[0].register_packet(seq as i32, sent);
            seq_tracker.insert(seq, conn_id, sent);
        }

        let listener = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let incoming = SrtlaIncoming {
            ack_numbers: smallvec::smallvec![101],
            read_any: true,
            ..Default::default()
        };
        process_connection_events(
            0,
            &mut conns,
            None,
            &listener,
            &seq_tracker,
            false,
            incoming,
        );

        assert_eq!(conns[0].in_flight_packets, 1, "101 is still owed");
        let rtt = conns[0].get_smooth_rtt_ms();
        assert!(
            rtt >= 500.0,
            "the sample must come from 100, the last acknowledged packet, got {rtt}"
        );
    }

    /// Process one SRT ACK copy for seq 100 (sent 200 ms ago on link 0)
    /// arriving on `arrival` across two links.
    async fn srt_ack_copy_for_link_0_arrives_on(
        arrival: usize,
    ) -> smallvec::SmallVec<srtla_core::connection::SrtlaConnection, 4> {
        use srtla_core::connection::SrtlaIncoming;

        use crate::sender::process_connection_events;

        // Bind before reading the clock so the only work between the test's
        // clock read and the handler's is the bookkeeping below.
        let listener = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut conns = create_test_connections(2).await;
        let now = now_ms();
        let mut seq_tracker = SequenceTracker::new();
        conns[0].register_packet(100, now - 200);
        seq_tracker.insert(100, conns[0].conn_id, now - 200);

        let incoming = SrtlaIncoming {
            ack_numbers: smallvec::smallvec![101],
            read_any: true,
            ..Default::default()
        };
        process_connection_events(
            arrival,
            &mut conns,
            None,
            &listener,
            &seq_tracker,
            false,
            incoming,
        );
        conns
    }

    #[tokio::test]
    async fn srt_ack_copy_on_another_link_takes_no_sample_for_the_owner() {
        // The receiver sends every SRT ACK down every uplink. A copy that
        // arrives on link 1 first times link 1's downlink, so link 0 must not
        // record it as its own round trip.
        let conns = srt_ack_copy_for_link_0_arrives_on(1).await;

        assert_eq!(conns[0].in_flight_packets, 0, "every link still prunes");
        assert_eq!(conns[0].get_smooth_rtt_ms(), 0.0);
        assert_eq!(conns[1].get_smooth_rtt_ms(), 0.0);
    }

    #[tokio::test]
    async fn srt_ack_copy_on_the_owning_link_takes_the_sample() {
        let conns = srt_ack_copy_for_link_0_arrives_on(0).await;

        assert_eq!(conns[0].in_flight_packets, 0);
        let rtt = conns[0].get_smooth_rtt_ms();
        // Sent 200 ms before the clock read: a hard floor. The cap only rejects a foreign sample.
        assert!((200.0..1_000.0).contains(&rtt), "got {rtt}");
    }
}
