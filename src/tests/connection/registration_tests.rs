#[cfg(test)]
mod tests {
    use srtla_core::connection::STARTUP_GRACE_MS;
    use srtla_core::registration::{RegistrationEvent, SrtlaRegistrationManager};
    use srtla_core::utils::now_ms;
    use srtla_protocol::*;

    use crate::test_helpers::create_test_connection;

    const NGP: [u8; 2] = SRTLA_TYPE_REG_NGP.to_be_bytes();
    const REG2_WAIT_MS: u64 = REG2_TIMEOUT * 1000;
    const REG3_WAIT_MS: u64 = REG3_TIMEOUT * 1000;

    /// The receiver's REG2: our half of the id, and a half of its own.
    fn reg2_answer(reg: &SrtlaRegistrationManager, receiver_half: u8) -> Vec<u8> {
        let mut id = reg.srtla_id;
        id[SRTLA_ID_LEN / 2..].fill(receiver_half);
        RegPacket::reg2(&id).to_vec()
    }

    fn is_reg1(pkt: Option<[u8; SRTLA_TYPE_REG2_LEN]>) -> bool {
        pkt.is_some_and(|p| ControlPacket::packet_type(&p) == Some(SRTLA_TYPE_REG1))
    }

    fn is_reg2(pkt: Option<[u8; SRTLA_TYPE_REG2_LEN]>) -> bool {
        pkt.is_some_and(|p| ControlPacket::packet_type(&p) == Some(SRTLA_TYPE_REG2))
    }

    /// A manager whose REG1 on uplink `conn_id` is unanswered since `now`.
    fn awaiting_reg2(conn_id: u64, now: u64) -> SrtlaRegistrationManager {
        let mut reg = SrtlaRegistrationManager::new();
        let event = reg.process_registration_packet(conn_id, &NGP, now);
        assert_eq!(event, Some(RegistrationEvent::Advanced));
        reg
    }

    #[test]
    fn the_handshake_goes_reg2_ngp_reg1_reg2_reg3() {
        let mut reg = SrtlaRegistrationManager::new();
        let first_half = reg.srtla_id[..SRTLA_ID_LEN / 2].to_vec();
        assert!(is_reg2(reg.packet_for(1)) && is_reg2(reg.packet_for(2)));

        // The first uplink to hear that there is no group asks for one. All REG2s
        // left together, so it is the one with the lowest round trip.
        let event = reg.process_registration_packet(2, &NGP, 1_000);
        assert_eq!(event, Some(RegistrationEvent::Advanced));
        assert!(is_reg1(reg.packet_for(2)));
        assert_eq!(reg.packet_for(1), None, "its id is about to be replaced");
        let event = reg.process_registration_packet(1, &NGP, 1_001);
        assert_eq!(event, Some(RegistrationEvent::Ignored));

        // The new id goes out on every uplink at once.
        let answer = reg2_answer(&reg, 0x5a);
        let event = reg.process_registration_packet(2, &answer, 1_050);
        assert_eq!(event, Some(RegistrationEvent::NewGroup));
        for id in [1, 2] {
            assert_eq!(reg.packet_for(id).unwrap()[..], answer[..]);
            assert_eq!(
                reg.process_registration_packet(id, &reg3_packet(), 1_100),
                Some(RegistrationEvent::Reg3)
            );
        }
        assert!(reg.has_connected());
        assert_eq!(reg.srtla_id[..SRTLA_ID_LEN / 2], first_half[..]);
    }

    /// Some receiver may stay silent instead of answering REG_NGP. The first
    /// uplink then asks for a group without having heard one.
    #[test]
    fn a_silent_receiver_gets_a_reg1_on_the_first_uplink() {
        let mut reg = SrtlaRegistrationManager::new();
        reg.check_timeouts(&[1, 2], 1_000);
        reg.check_timeouts(&[1, 2], 2_999);
        assert!(is_reg2(reg.packet_for(1)));

        reg.check_timeouts(&[1, 2], 3_000);
        assert!(is_reg1(reg.packet_for(1)));
        let answer = reg2_answer(&reg, 0x5a);
        let event = reg.process_registration_packet(1, &answer, 3_050);
        assert_eq!(event, Some(RegistrationEvent::NewGroup));
        assert_eq!(reg.packet_for(2).unwrap()[..], answer[..]);
    }

    /// The first uplink may be a modem without coverage. Its REG1 must not keep the
    /// others from registering.
    #[test]
    fn a_reg1_sent_without_an_answer_does_not_hold_up_the_other_uplinks() {
        let mut reg = SrtlaRegistrationManager::new();
        reg.check_timeouts(&[1, 2], 1_000);
        reg.check_timeouts(&[1, 2], 3_000);
        assert!(is_reg1(reg.packet_for(1)));
        assert!(is_reg2(reg.packet_for(2)));

        let event = reg.process_registration_packet(2, &NGP, 3_100);
        assert_eq!(event, Some(RegistrationEvent::Advanced));
        assert!(is_reg1(reg.packet_for(2)));
        assert_eq!(reg.packet_for(1), None);
    }

    /// Its first REG2 is answered after the REG1 left. A second REG1 would make the
    /// receiver answer REG_ERR.
    #[test]
    fn a_late_first_answer_does_not_repeat_the_reg1() {
        let mut reg = SrtlaRegistrationManager::new();
        reg.check_timeouts(&[1, 2], 1_000);
        reg.check_timeouts(&[1, 2], 3_000);
        assert!(is_reg1(reg.packet_for(1)));
        let event = reg.process_registration_packet(1, &NGP, 3_100);
        assert_eq!(event, Some(RegistrationEvent::Ignored));
        assert_eq!(reg.packet_for(1), None);
    }

    #[test]
    fn no_reg1_goes_out_unasked_once_the_receiver_has_answered() {
        let mut reg = awaiting_reg2(1, 1_000);
        for now in (1_000..30_000).step_by(1_000) {
            reg.check_timeouts(&[1, 2], now);
        }
        assert_eq!(reg.pending_reg2_conn(), None);

        reg.reset_for_rehome();
        reg.check_timeouts(&[1, 2], 30_000);
        reg.check_timeouts(&[1, 2], 32_000);
        assert_eq!(reg.pending_reg2_conn(), Some(1), "a new receiver");
    }

    /// Every uplink asks with the old id when the receiver has lost the group. The
    /// slower ones hear "no such group" after the new one exists.
    #[test]
    fn a_late_ngp_does_not_create_a_second_group() {
        let mut reg = awaiting_reg2(1, 1_000);
        let answer = reg2_answer(&reg, 0x5a);
        reg.process_registration_packet(1, &answer, 1_050);
        let _ = reg.packet_for(2);

        let event = reg.process_registration_packet(2, &NGP, 1_300);
        assert_eq!(event, Some(RegistrationEvent::Ignored));
        assert!(
            reg.is_awaiting_reg3(2),
            "it answers an older REG2 than the one whose REG3 is due"
        );
        assert_eq!(
            reg.process_registration_packet(2, &reg3_packet(), 1_400),
            Some(RegistrationEvent::Reg3)
        );

        // The receiver may lose the new group too.
        let deadline = 1_050 + REG3_WAIT_MS;
        let event = reg.process_registration_packet(2, &NGP, deadline - 1);
        assert_eq!(event, Some(RegistrationEvent::Ignored));
        let event = reg.process_registration_packet(2, &NGP, deadline);
        assert_eq!(event, Some(RegistrationEvent::Advanced));
    }

    #[test]
    fn an_ngp_is_ignored_while_an_uplink_works() {
        let mut reg = SrtlaRegistrationManager::new();
        reg.set_active_connections(1);
        let event = reg.process_registration_packet(2, &NGP, 1_000);
        assert_eq!(event, Some(RegistrationEvent::Ignored));

        reg.set_active_connections(0);
        let event = reg.process_registration_packet(2, &NGP, 2_000);
        assert_eq!(event, Some(RegistrationEvent::Advanced));
    }

    /// A repeat could reach the receiver within the round trip of a slow link, and
    /// it answers a REG1 it has served with REG_ERR.
    #[test]
    fn a_reg1_is_sent_once_and_another_uplink_takes_over_after_the_wait() {
        let mut reg = awaiting_reg2(1, 1_000);
        assert!(is_reg1(reg.packet_for(1)));
        let deadline = 1_000 + REG2_WAIT_MS;
        for now in (1_000..deadline).step_by(500) {
            reg.check_timeouts(&[1, 2], now);
            assert_eq!(reg.packet_for(1), None);
        }
        assert_eq!(reg.pending_reg2_conn(), Some(1));

        reg.check_timeouts(&[1, 2], deadline);
        assert_eq!(reg.pending_reg2_conn(), None);
        assert!(is_reg2(reg.packet_for(2)), "another uplink can take over");
    }

    /// The first uplink may never get coverage.
    #[test]
    fn a_silent_receiver_is_asked_on_the_next_uplink_each_time() {
        let mut reg = SrtlaRegistrationManager::new();
        let mut asked = Vec::new();
        for now in (1_000..21_000).step_by(1_000) {
            reg.check_timeouts(&[1, 2], now);
            asked.extend([1, 2].into_iter().filter(|&id| is_reg1(reg.packet_for(id))));
        }
        assert_eq!(asked, [1, 2, 1]);
    }

    /// The first answer to an uplink may be a refusal. The other uplinks must still
    /// be able to ask for a group.
    #[test]
    fn a_refused_first_reg2_does_not_hold_up_the_other_uplinks() {
        let mut reg = SrtlaRegistrationManager::new();
        reg.check_timeouts(&[1, 2], 1_000);
        let _ = (reg.packet_for(1), reg.packet_for(2));
        let event = reg.process_registration_packet(1, &reg_err_packet(), 1_050);
        assert_eq!(event, Some(RegistrationEvent::RegErr));
        let event = reg.process_registration_packet(2, &NGP, 1_100);
        assert_eq!(event, Some(RegistrationEvent::Advanced));
    }

    /// A socket must not be replaced while an answer is on its way to it.
    #[test]
    fn an_answer_is_due_from_the_reg1_until_the_reg3() {
        let mut reg = awaiting_reg2(1, 1_000);
        assert!(reg.is_answer_due(1, 1_010) && !reg.is_answer_due(2, 1_010));

        let answer = reg2_answer(&reg, 0x5a);
        reg.process_registration_packet(1, &answer, 4_900);
        let _ = (reg.packet_for(1), reg.packet_for(2));
        reg.process_registration_packet(1, &reg3_packet(), 4_950);
        assert!(!reg.is_answer_due(1, 5_000) && reg.is_answer_due(2, 5_000));
        assert!(!reg.is_answer_due(2, 4_900 + REG3_WAIT_MS));

        // Without a receiver that has ever answered, a REG2 holds nothing back.
        let mut reg = SrtlaRegistrationManager::new();
        reg.check_timeouts(&[1], 1_000);
        let _ = reg.packet_for(1);
        assert!(!reg.is_answer_due(1, 1_500));
    }

    #[test]
    fn removing_the_uplink_that_sent_the_reg1_frees_the_others() {
        let mut reg = SrtlaRegistrationManager::new();
        let _ = (reg.packet_for(1), reg.packet_for(2));
        reg.forget_connections(&[1]);
        assert!(!reg.is_awaiting_reg3(1) && reg.is_awaiting_reg3(2));

        let mut reg = awaiting_reg2(1, 1_000);
        reg.forget_connections(&[2]);
        assert_eq!(reg.pending_reg2_conn(), Some(1));
        reg.forget_connections(&[1]);
        let event = reg.process_registration_packet(2, &NGP, 1_100);
        assert_eq!(event, Some(RegistrationEvent::Advanced));
    }

    #[test]
    fn test_unrecognized_packet() {
        let mut reg = SrtlaRegistrationManager::new();
        let mut buf = vec![0u8; 4];
        buf[0..2].copy_from_slice(&SRT_TYPE_ACK.to_be_bytes());
        assert!(reg.process_registration_packet(0, &buf, now_ms()).is_none());
    }

    #[test]
    fn test_id_generation_uniqueness() {
        let ids: Vec<_> = (0..8)
            .map(|_| SrtlaRegistrationManager::new().srtla_id)
            .collect();
        assert!(ids.iter().all(|id| id.iter().any(|&b| b != 0)));
        let all_same = ids.windows(2).all(|w| w[0] == w[1]);
        assert!(!all_same, "All generated IDs were identical unexpectedly");
    }

    #[test]
    fn test_registration_manager_creation() {
        let reg = SrtlaRegistrationManager::new();
        assert_eq!(reg.active_connections(), 0);
        assert!(!reg.has_connected());
        assert_eq!(reg.pending_reg2_conn(), None);
        assert!(!reg.srtla_id().iter().all(|&b| b == 0));
    }

    #[test]
    fn a_reg2_with_a_foreign_id_half_is_ignored_and_the_real_one_accepted() {
        let mut reg = awaiting_reg2(0, 1_000);
        let original = reg.srtla_id;
        let real = reg2_answer(&reg, 0x5a);
        let mut forged = real.clone();
        forged[2] ^= 0xff;

        let event = reg.process_registration_packet(0, &forged, 1_010);
        assert_eq!(event, Some(RegistrationEvent::Ignored));
        assert_eq!(reg.srtla_id, original);
        assert_eq!(reg.pending_reg2_conn(), Some(0));
        assert_eq!(reg.out_of_phase_reg2(), 1);

        let event = reg.process_registration_packet(0, &real, 1_020);
        assert_eq!(event, Some(RegistrationEvent::NewGroup));
        assert_eq!(reg.srtla_id[..], real[2..]);
    }

    #[test]
    fn a_reg2_is_ignored_when_short_or_on_another_uplink() {
        let mut reg = awaiting_reg2(0, 1_000);
        let answer = reg2_answer(&reg, 0x5a);
        for (id, pkt) in [(0, &answer[..200]), (1, &answer[..])] {
            let event = reg.process_registration_packet(id, pkt, 1_010);
            assert_eq!(event, Some(RegistrationEvent::Ignored));
        }
        assert_eq!(reg.pending_reg2_conn(), Some(0));
    }

    #[test]
    fn reg2_with_trailing_padding_is_accepted() {
        let mut reg = awaiting_reg2(0, 1_000);
        let mut answer = reg2_answer(&reg, 0x5a);
        answer.extend_from_slice(&[0u8; 16]);
        let event = reg.process_registration_packet(0, &answer, 1_010);
        assert_eq!(event, Some(RegistrationEvent::NewGroup));
    }

    #[test]
    fn reg2_after_rehome_still_matches() {
        let mut reg = SrtlaRegistrationManager::new();
        let answer = reg2_answer(&reg, 0x5a);
        reg.reset_for_rehome();
        reg.process_registration_packet(0, &NGP, 1_000);
        reg.process_registration_packet(0, &answer, 1_010);
        assert_eq!(reg.srtla_id[..], answer[2..]);
        assert_eq!(reg.out_of_phase_reg2(), 0);
    }

    // ------------------------------------------------------------------
    // Registration hardening: the uplink sockets are deliberately unconnected
    // (accept-any-source), and SRTLA control frames are unauthenticated, so any
    // host that can reach an uplink's source port can forge a 2-byte REG3 or
    // REG_ERR. The manager gates both on the handshake phase that uplink
    // actually has in flight.
    //
    // The shell (`src/sender/uplink_recv.rs`) keys its connection-state effects
    // on the returned `RegistrationEvent`: `Reg3` runs `on_registered`, `RegErr`
    // runs `on_registration_error`. `Ignored` has no effect at all, so these
    // tests assert on the returned event; `apply_shell_registration_effects`
    // mirrors that dispatch to prove the end-to-end consequence on a live link.
    // ------------------------------------------------------------------

    fn reg3_packet() -> Vec<u8> {
        vec![(SRTLA_TYPE_REG3 >> 8) as u8, (SRTLA_TYPE_REG3 & 0xff) as u8]
    }

    fn reg_err_packet() -> Vec<u8> {
        vec![
            (SRTLA_TYPE_REG_ERR >> 8) as u8,
            (SRTLA_TYPE_REG_ERR & 0xff) as u8,
        ]
    }

    /// Mirror of the registration arms in `src/sender/uplink_recv.rs`. Kept in
    /// the test so a gate change is measured by its real consequence on a
    /// connection, not just by the event enum.
    fn apply_shell_registration_effects(
        event: Option<RegistrationEvent>,
        conn: &mut srtla_core::connection::SrtlaConnection,
        now: u64,
    ) {
        match event {
            Some(RegistrationEvent::Reg3) => conn.on_registered(now),
            Some(RegistrationEvent::RegErr) => conn.on_registration_error(),
            _ => {}
        }
    }

    // --- (a) REG3 replay ---------------------------------------------------

    /// A REG3 on an uplink we never sent a REG2 to must not promote it.
    #[tokio::test]
    async fn unsolicited_reg3_is_ignored_and_counted() {
        let mut reg = SrtlaRegistrationManager::new();
        let mut conn = create_test_connection().await;
        conn.connected = false;

        let event = reg.process_registration_packet(0, &reg3_packet(), now_ms());
        assert_eq!(
            event,
            Some(RegistrationEvent::Ignored),
            "an unsolicited REG3 has no effect"
        );
        apply_shell_registration_effects(event, &mut conn, now_ms());

        assert!(
            !reg.has_connected(),
            "a REG3 with no REG2 in flight must not register anything"
        );
        assert!(!conn.connected, "the uplink must stay unregistered");
        assert_eq!(reg.out_of_phase_reg3(), 1);

        // ...and the same frame is honored once a REG2 has actually gone out.
        let _ = reg.packet_for(0);
        let event = reg.process_registration_packet(0, &reg3_packet(), now_ms());
        assert!(matches!(event, Some(RegistrationEvent::Reg3)));
        assert!(reg.has_connected());
        assert_eq!(reg.out_of_phase_reg3(), 1, "no new rejection");
    }

    /// The grant is ONE-SHOT: a duplicate/replayed REG3 must not re-run the
    /// "just registered" effects on a live link, which would wipe its packet
    /// log, in-flight count, congestion state and batch queue.
    #[tokio::test]
    async fn replayed_reg3_does_not_wipe_a_live_connection() {
        let mut reg = SrtlaRegistrationManager::new();
        let mut conn = create_test_connection().await;
        let now = now_ms();

        let _ = reg.packet_for(0);
        assert!(reg.is_awaiting_reg3(0));
        let event = reg.process_registration_packet(0, &reg3_packet(), now);
        apply_shell_registration_effects(event, &mut conn, now);
        assert!(
            conn.connected,
            "the first in-phase REG3 registers the uplink"
        );
        assert!(
            !reg.is_awaiting_reg3(0),
            "the one-shot grant is consumed by the REG3 it authorized"
        );

        // Give the live link real in-flight state.
        conn.register_packet(7, now);
        conn.register_packet(8, now);
        assert_eq!(conn.in_flight_packets, 2);

        let event = reg.process_registration_packet(0, &reg3_packet(), now_ms());
        assert_eq!(
            event,
            Some(RegistrationEvent::Ignored),
            "a replayed REG3 must not reach the shell's registration effects"
        );
        apply_shell_registration_effects(event, &mut conn, now_ms());

        assert_eq!(reg.out_of_phase_reg3(), 1);
        assert_eq!(
            conn.in_flight_packets, 2,
            "a replayed REG3 must not clear a live uplink's in-flight state"
        );
        assert_eq!(
            conn.packet_log.len(),
            2,
            "packet log must survive the replay"
        );
        assert!(conn.connected, "the link stays established");
    }

    /// A spoofed REG3 flood is the same one-shot rejection, repeated.
    #[tokio::test]
    async fn reg3_flood_leaves_a_registered_link_untouched() {
        let mut reg = SrtlaRegistrationManager::new();
        let mut conn = create_test_connection().await;
        let now = now_ms();

        let _ = reg.packet_for(0);
        let event = reg.process_registration_packet(0, &reg3_packet(), now);
        apply_shell_registration_effects(event, &mut conn, now);
        conn.register_packet(1, now);

        for _ in 0..64 {
            let event = reg.process_registration_packet(0, &reg3_packet(), now_ms());
            assert_eq!(event, Some(RegistrationEvent::Ignored));
            apply_shell_registration_effects(event, &mut conn, now_ms());
        }

        assert_eq!(reg.out_of_phase_reg3(), 64);
        assert!(conn.connected);
        assert_eq!(conn.in_flight_packets, 1);
    }

    // --- (b) REG2 re-arm ---------------------------------------------------

    /// Liveness: a reconnecting uplink's REG2 resend must re-arm the gate that
    /// its previous REG3 consumed, or the link could never re-register.
    #[tokio::test]
    async fn reconnect_reg2_rearms_the_reg3_gate() {
        let mut reg = SrtlaRegistrationManager::new();
        let mut conn = create_test_connection().await;
        let now = now_ms();

        let _ = reg.packet_for(0);
        let event = reg.process_registration_packet(0, &reg3_packet(), now);
        apply_shell_registration_effects(event, &mut conn, now);
        assert!(conn.connected);

        // The link times out; housekeeping resets it and resends REG2.
        conn.mark_for_recovery();
        assert!(!conn.connected);
        reg.set_active_connections(0);
        let _ = reg.packet_for(0);
        assert!(
            reg.is_awaiting_reg3(0),
            "the reconnect REG2 must re-arm the one-shot grant"
        );

        let event = reg.process_registration_packet(0, &reg3_packet(), now_ms());
        assert!(
            matches!(event, Some(RegistrationEvent::Reg3)),
            "the reconnect REG3 must be honored"
        );
        apply_shell_registration_effects(event, &mut conn, now_ms());
        assert!(conn.connected, "the link re-registers");
        assert_eq!(reg.out_of_phase_reg3(), 0);
    }

    /// A reload that removes uplink A shifts B and C down one position. The
    /// grants are keyed by connection id, so they stay on their own links.
    #[tokio::test]
    async fn reload_removal_keeps_the_reg3_grant_on_its_link() {
        let mut reg = SrtlaRegistrationManager::new();
        let mut connections = vec![
            create_test_connection().await,
            create_test_connection().await,
            create_test_connection().await,
        ];
        let (_a, b, c) = (
            connections[0].conn_id,
            connections[1].conn_id,
            connections[2].conn_id,
        );

        let _ = reg.packet_for(b);
        connections.remove(0);

        assert!(
            matches!(
                reg.process_registration_packet(b, &reg3_packet(), now_ms()),
                Some(RegistrationEvent::Reg3)
            ),
            "B's REG3 is honored after the shift"
        );
        assert_eq!(
            reg.process_registration_packet(c, &reg3_packet(), now_ms()),
            Some(RegistrationEvent::Ignored),
            "C holds no grant"
        );
    }

    // --- (c) REG_ERR DoS ---------------------------------------------------

    /// A forged 2-byte REG_ERR is the cheapest remote DoS: ungated it
    /// force-disconnects an established, forwarding uplink.
    #[tokio::test]
    async fn reg_err_flood_does_not_disconnect_a_registered_link() {
        let mut reg = SrtlaRegistrationManager::new();
        let mut conn = create_test_connection().await;
        let now = now_ms();

        let _ = reg.packet_for(0);
        let event = reg.process_registration_packet(0, &reg3_packet(), now);
        apply_shell_registration_effects(event, &mut conn, now);
        conn.register_packet(5, now);
        assert!(conn.connected);

        for _ in 0..64 {
            let event = reg.process_registration_packet(0, &reg_err_packet(), now_ms());
            assert_eq!(
                event,
                Some(RegistrationEvent::Ignored),
                "an out-of-phase REG_ERR must not reach the shell's teardown"
            );
            apply_shell_registration_effects(event, &mut conn, now_ms());
        }

        assert!(
            conn.connected,
            "a forged REG_ERR flood must not tear down a healthy registered link"
        );
        assert_eq!(conn.in_flight_packets, 1);
        assert_eq!(reg.out_of_phase_reg_err(), 64);
        assert_eq!(reg.pending_reg2_conn(), None);
    }

    /// The REG1/REG2 fields are a single global slot: a REG_ERR arriving on
    /// uplink A must not abort uplink B's in-flight handshake.
    #[test]
    fn out_of_phase_reg_err_does_not_damage_another_uplinks_handshake() {
        let mut reg = SrtlaRegistrationManager::new();

        reg.process_registration_packet(1, &NGP, now_ms());
        assert_eq!(reg.pending_reg2_conn(), Some(1));
        let deadline = reg.pending_timeout_at_ms();

        let event = reg.process_registration_packet(0, &reg_err_packet(), now_ms());
        assert_eq!(event, Some(RegistrationEvent::Ignored));

        assert_eq!(
            reg.pending_reg2_conn(),
            Some(1),
            "uplink B keeps its in-flight REG2 window"
        );
        assert_eq!(reg.pending_timeout_at_ms(), deadline);
        assert_eq!(reg.out_of_phase_reg_err(), 1);
    }

    /// A REG_ERR that answers a handshake actually in flight still tears that
    /// attempt down — in both the awaiting-REG2 and the awaiting-REG3 phase.
    #[tokio::test]
    async fn in_phase_reg_err_still_aborts_the_registration() {
        // Awaiting REG2.
        let mut reg = SrtlaRegistrationManager::new();
        let mut conn = create_test_connection().await;
        conn.connected = true;
        reg.process_registration_packet(0, &NGP, now_ms());

        let after = now_ms();
        let event = reg.process_registration_packet(0, &reg_err_packet(), after);
        assert!(matches!(event, Some(RegistrationEvent::RegErr)));
        apply_shell_registration_effects(event, &mut conn, after);

        assert!(!conn.connected, "an in-phase REG_ERR tears the link down");
        assert_eq!(reg.pending_reg2_conn(), None);
        assert_eq!(reg.pending_timeout_at_ms(), 0);
        assert_eq!(reg.out_of_phase_reg_err(), 0);
        reg.check_timeouts(&[0, 1], after + 60_000);
        assert_eq!(
            reg.pending_reg2_conn(),
            None,
            "the next REG1 waits for a REG_NGP"
        );
        let event = reg.process_registration_packet(1, &NGP, after + 60_000);
        assert_eq!(event, Some(RegistrationEvent::Advanced));

        // Awaiting REG3.
        let mut reg = SrtlaRegistrationManager::new();
        let mut conn = create_test_connection().await;
        conn.connected = true;
        let _ = reg.packet_for(0);
        assert!(reg.is_awaiting_reg3(0));

        let event = reg.process_registration_packet(0, &reg_err_packet(), now_ms());
        assert!(matches!(event, Some(RegistrationEvent::RegErr)));
        apply_shell_registration_effects(event, &mut conn, now_ms());

        assert!(!conn.connected, "a REG_ERR while awaiting REG3 also aborts");
        assert!(
            !reg.is_awaiting_reg3(0),
            "the in-phase REG_ERR revokes the grant"
        );
        assert_eq!(reg.out_of_phase_reg_err(), 0);
    }

    /// End-to-end liveness regression guard: the full REG_NGP → REG1 → REG2 →
    /// broadcast → REG3 flow still registers every uplink with the gates on,
    /// and a receiver restart still recovers, starting on another uplink.
    #[tokio::test]
    async fn hardened_flow_still_registers_and_recovers() {
        let mut reg = SrtlaRegistrationManager::new();
        let mut connections = vec![
            create_test_connection().await,
            create_test_connection().await,
        ];
        for conn in connections.iter_mut() {
            conn.connected = false;
        }
        let (id0, id1) = (connections[0].conn_id, connections[1].conn_id);

        for (asks, receiver_half, now) in [(id0, 0x5a, 1_000), (id1, 0x7e, 60_000)] {
            let event = reg.process_registration_packet(asks, &NGP, now);
            assert_eq!(event, Some(RegistrationEvent::Advanced));
            assert_eq!(reg.pending_reg2_conn(), Some(asks));

            let answer = reg2_answer(&reg, receiver_half);
            reg.process_registration_packet(asks, &answer, now + 50);
            for (idx, conn) in connections.iter_mut().enumerate() {
                assert!(is_reg2(reg.packet_for(conn.conn_id)));
                let event =
                    reg.process_registration_packet(conn.conn_id, &reg3_packet(), now + 100);
                assert!(
                    matches!(event, Some(RegistrationEvent::Reg3)),
                    "uplink {idx} must register"
                );
                conn.on_registered(now + 100);
            }
            let answered = |connections: &[srtla_core::connection::SrtlaConnection]| {
                connections
                    .iter()
                    .filter(|c| c.is_answered(now + 100))
                    .count()
            };
            assert_eq!(answered(&connections), 2);
            reg.set_active_connections(2);

            // The receiver restarts: every link drops.
            for conn in connections.iter_mut() {
                conn.mark_for_recovery();
            }
            assert_eq!(answered(&connections), 0);
            reg.set_active_connections(0);
        }
        assert_eq!(reg.out_of_phase_reg3(), 0);
        assert_eq!(reg.out_of_phase_reg_err(), 0);
    }

    // A fresh link (last_received == None, not yet connected) drives registration,
    // never reconnection, while it is inside its startup grace window. is_timed_out
    // compares now_ms() against the grace deadline, so the test picks the deadline
    // rather than advancing a virtual clock.
    #[tokio::test]
    async fn fresh_link_not_timed_out() {
        let mut conn = create_test_connection().await;

        conn.connected = false;
        conn.last_received = None;
        conn.reconnection.connection_established_ms = 0;

        // Within the grace window: never-received link is not timed out, so
        // housekeeping keeps driving registration instead of reconnection.
        conn.reconnection.startup_grace_deadline_ms = now_ms() + STARTUP_GRACE_MS;
        assert!(
            !conn.is_timed_out(now_ms()),
            "fresh never-received link within grace must NOT be timed out"
        );

        // Past the grace deadline: a never-established link that never received
        // data is now timed out, which is what drives re-registration.
        conn.reconnection.startup_grace_deadline_ms = now_ms().saturating_sub(1);
        assert!(
            conn.is_timed_out(now_ms()),
            "a fresh link past its startup grace deadline must be timed out"
        );
    }

    /// A whole-bond re-home must hand the new receiver the same client-side id
    /// half the old one saw — a receiver deriving its half deterministically
    /// (HKDF over those bytes) then reissues the identical full id, so a load
    /// balancer keeps tracking one continuous group across the move. Everything
    /// else must go back to the pre-REG1 state a fresh sender starts in.
    #[test]
    fn reset_for_rehome_keeps_our_id_half_and_returns_to_pre_reg1() {
        let mut reg = SrtlaRegistrationManager::new();
        let client_half: Vec<u8> = reg.srtla_id()[..SRTLA_ID_LEN / 2].to_vec();

        // Registered with the old receiver, then lost, with a new REG1 unanswered.
        reg.srtla_id[SRTLA_ID_LEN / 2..].fill(0xab);
        reg.process_registration_packet(1, &NGP, now_ms());
        reg.set_active_connections(1);
        reg.has_connected = true;

        reg.reset_for_rehome();

        assert_eq!(
            &reg.srtla_id()[..SRTLA_ID_LEN / 2],
            &client_half[..],
            "our half of the SRTLA id must survive the move"
        );
        assert_ne!(
            &reg.srtla_id()[SRTLA_ID_LEN / 2..],
            &[0xab; SRTLA_ID_LEN / 2][..],
            "the old receiver's half must be discarded"
        );
        assert!(
            !reg.srtla_id()[SRTLA_ID_LEN / 2..].iter().all(|&b| b == 0),
            "and re-randomized, not zeroed, so the REG1 looks like a fresh sender's on the wire"
        );

        assert_eq!(reg.pending_reg2_conn(), None);
        assert_eq!(reg.pending_timeout_at_ms(), 0);
        assert!(!reg.is_awaiting_reg3(0));
        assert_eq!(reg.active_connections(), 0);
        assert!(
            reg.has_connected(),
            "has_connected must survive a re-home because it selects the normal forwarding path"
        );
    }
}
