//! A datagram queued by an uplink's previous socket must not count after the
//! socket was rebuilt, possibly toward another receiver address. The reader
//! tags every datagram with its socket's generation; the receive path drops
//! the ones from a retired socket.

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use smallvec::SmallVec;
    use srtla_core::registration::SrtlaRegistrationManager;
    use srtla_core::test_helpers::{create_test_connection, create_test_connections};
    use srtla_core::utils::now_ms;
    use srtla_protocol::{RegPacket, SRTLA_TYPE_REG_NGP, SRTLA_TYPE_REG3, SrtlaAck};
    use tokio::net::UdpSocket;
    use tokio::sync::mpsc::unbounded_channel;

    use crate::config::DynamicConfig;
    use crate::sender::{ClientDedup, SequenceTracker, UplinkPacket, handle_uplink_packet};
    use crate::test_helpers::create_test_conn_io_map;

    #[tokio::test]
    async fn a_reg3_from_a_retired_socket_does_not_register_the_link() {
        let mut connections = vec![create_test_connection().await];
        connections[0].connected = false;
        let conn_id = connections[0].conn_id;
        let conn_io = create_test_conn_io_map(&connections);
        let live_generation = conn_io[&conn_id].socket.generation();
        let mut reg = SrtlaRegistrationManager::new();
        let (instant_tx, _instant_rx) = unbounded_channel::<(SocketAddr, SmallVec<u8, 64>)>();
        let mut dedup = ClientDedup::new();
        let listener = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let seq_tracker = SequenceTracker::new();
        let config = DynamicConfig::new();

        for (generation, registers) in [(live_generation + 1_000, false), (live_generation, true)] {
            // A REG2 went out on this link, so a REG3 for it is in phase.
            let _ = reg.packet_for(conn_id);
            let packet = UplinkPacket {
                conn_id,
                generation,
                bytes: SmallVec::from_slice_copy(&SRTLA_TYPE_REG3.to_be_bytes()),
            };
            handle_uplink_packet(
                packet,
                &mut connections,
                &conn_io,
                &mut reg,
                &instant_tx,
                &mut dedup,
                None,
                &listener,
                &seq_tracker,
                &config.snapshot(),
                &config,
            )
            .await;
            assert_eq!(
                connections[0].connected, registers,
                "generation {generation} (live socket {live_generation})"
            );
        }
    }

    /// The receiver restarted. It knows none of the links until each one registers
    /// again, so payload on them would be lost.
    #[tokio::test]
    async fn a_new_group_resets_every_registered_link() {
        let mut connections = create_test_connections(2).await;
        let conn_io = create_test_conn_io_map(&connections);
        let mut reg = SrtlaRegistrationManager::new();
        let (instant_tx, _instant_rx) = unbounded_channel::<(SocketAddr, SmallVec<u8, 64>)>();
        let mut dedup = ClientDedup::new();
        let listener = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let config = DynamicConfig::new();
        for conn in connections.iter_mut() {
            conn.connected = true;
            conn.last_received = Some(now_ms().saturating_sub(60_000));
            conn.register_packet(1, 1_000);
        }

        let conn_id = connections[0].conn_id;
        for (bytes, registered) in [
            (SRTLA_TYPE_REG_NGP.to_be_bytes().to_vec(), true),
            (RegPacket::reg2(&reg.srtla_id).to_vec(), false),
        ] {
            let packet = UplinkPacket {
                conn_id,
                generation: conn_io[&conn_id].socket.generation(),
                bytes: SmallVec::from_slice_copy(&bytes),
            };
            handle_uplink_packet(
                packet,
                &mut connections,
                &conn_io,
                &mut reg,
                &instant_tx,
                &mut dedup,
                None,
                &listener,
                &SequenceTracker::new(),
                &config.snapshot(),
                &config,
            )
            .await;
            for conn in &connections {
                assert_eq!(conn.connected, registered);
                assert_eq!(conn.in_flight_packets, i32::from(registered));
            }
        }
        assert!(connections.iter().all(|c| reg.is_awaiting_reg3(c.conn_id)));
    }

    #[tokio::test]
    async fn an_srtla_ack_from_a_retired_socket_proves_nothing() {
        // The link registered on its new socket and has sent payload since.
        // An SRTLA ACK the old socket's reader queued must not count as the
        // new socket's delivery proof; the same ACK on the live socket does.
        let mut connections = vec![create_test_connection().await];
        let conn_id = connections[0].conn_id;
        let conn_io = create_test_conn_io_map(&connections);
        let live_generation = conn_io[&conn_id].socket.generation();
        let mut reg = SrtlaRegistrationManager::new();
        let (instant_tx, _instant_rx) = unbounded_channel::<(SocketAddr, SmallVec<u8, 64>)>();
        let mut dedup = ClientDedup::new();
        let listener = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let seq_tracker = SequenceTracker::new();
        let config = DynamicConfig::new();
        let now = srtla_core::utils::now_ms();
        for seq in 0..20u32 {
            let mut pkt = [0u8; 16];
            pkt[..4].copy_from_slice(&seq.to_be_bytes());
            connections[0].queue_data_packet(&pkt, Some(seq), now);
        }
        let _ = connections[0].take_batch(now);
        connections[0].last_ack_or_rtt_sample_ms = 1;
        let owed = connections[0].unproven_sends;
        assert!(owed > 0);

        // Sequences nobody's packet log holds, so only the arrival rule could
        // credit them.
        let acks: Vec<u32> = (10_000..10_010).collect();
        for (generation, proves) in [(live_generation + 1_000, false), (live_generation, true)] {
            let packet = UplinkPacket {
                conn_id,
                generation,
                bytes: SrtlaAck::encode(&acks),
            };
            handle_uplink_packet(
                packet,
                &mut connections,
                &conn_io,
                &mut reg,
                &instant_tx,
                &mut dedup,
                None,
                &listener,
                &seq_tracker,
                &config.snapshot(),
                &config,
            )
            .await;
            assert_eq!(
                connections[0].unproven_sends == 0,
                proves,
                "generation {generation} (live socket {live_generation})"
            );
            assert_eq!(connections[0].last_ack_or_rtt_sample_ms != 1, proves);
        }
    }

    /// Whether a REG_NGP starts a new group depends on the links now, not on what
    /// the last tick counted.
    #[tokio::test]
    async fn a_reg_ngp_counts_the_answered_links_when_it_arrives() {
        for (counted_at_tick, last_heard_ms_ago, starts) in [(0, 0, false), (2, 60_000, true)] {
            let mut connections = create_test_connections(2).await;
            let conn_io = create_test_conn_io_map(&connections);
            let mut reg = SrtlaRegistrationManager::new();
            let listener = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let config = DynamicConfig::new();
            let (instant_tx, _instant_rx) = unbounded_channel::<(SocketAddr, SmallVec<u8, 64>)>();
            reg.set_active_connections(counted_at_tick);
            for conn in connections.iter_mut() {
                conn.connected = true;
                conn.last_received = Some(now_ms().saturating_sub(last_heard_ms_ago));
            }
            let conn_id = connections[1].conn_id;
            handle_uplink_packet(
                UplinkPacket {
                    conn_id,
                    generation: conn_io[&conn_id].socket.generation(),
                    bytes: SmallVec::from_slice_copy(&SRTLA_TYPE_REG_NGP.to_be_bytes()),
                },
                &mut connections,
                &conn_io,
                &mut reg,
                &instant_tx,
                &mut ClientDedup::new(),
                None,
                &listener,
                &SequenceTracker::new(),
                &config.snapshot(),
                &config,
            )
            .await;
            assert_eq!(reg.active_connections() == 0, starts);
            assert_eq!(reg.is_answer_due(conn_id, now_ms()), starts);
        }
    }
}
