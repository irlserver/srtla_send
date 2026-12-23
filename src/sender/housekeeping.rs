use std::collections::HashMap;

use anyhow::{Result, anyhow};
use smallvec::SmallVec;
use srtla_core::config_snapshot::ConfigSnapshot;
use srtla_core::connection::SrtlaConnection;
use srtla_core::registration::SrtlaRegistrationManager;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, error, warn};

use super::connections::{count_answered, reconnect_uplink, recover_connection, send_registration};
use super::rehome::RehomeGate;
use super::sequence::SequenceTracker;
use super::uplink::{ConnIoMap, ConnectionId, ReaderHandle, UplinkPacket, restart_reader_for};

pub const GLOBAL_TIMEOUT_MS: u64 = 10_000;

/// Handle periodic housekeeping tasks.
///
/// With the ring buffer sequence tracker, we no longer need periodic cleanup
/// since old entries are naturally overwritten.
#[allow(clippy::too_many_arguments)]
pub async fn handle_housekeeping(
    connections: &mut SmallVec<SrtlaConnection, 4>,
    conn_io: &mut ConnIoMap,
    reg: &mut SrtlaRegistrationManager,
    seq_tracker: &mut SequenceTracker,
    receiver_host: &str,
    config: &ConfigSnapshot,
    now_ms: u64,
    all_failed_at: &mut Option<u64>,
    reader_handles: &mut HashMap<ConnectionId, ReaderHandle>,
    packet_tx: &UnboundedSender<UplinkPacket>,
    rehome: &mut RehomeGate,
) -> Result<()> {
    let uplinks: SmallVec<u64, 4> = connections.iter().map(|c| c.conn_id).collect();
    reg.check_timeouts(&uplinks, now_ms);

    // housekeeping: drive registration, send keepalives
    for conn in connections.iter_mut() {
        let timed_out = conn.check_timeout(config.conn_timeout_ms, now_ms);
        if timed_out && !reg.is_answer_due(conn.conn_id, now_ms) && conn.try_begin_reconnect(now_ms)
        {
            let label = conn.label.clone();
            if conn.telemetry(now_ms).connection_established_ms == 0 {
                debug!("{} initial registration timed out; retrying", label);
            } else {
                warn!("{} timed out; attempting full socket reconnection", label);
            }
            // Perform full socket reconnection (re-opens the socket in the
            // I/O map; the connection itself owns no socket).
            match conn_io.get_mut(&conn.conn_id) {
                Some(io) => {
                    if let Err(e) = reconnect_uplink(conn, io, receiver_host, seq_tracker, now_ms) {
                        warn!("{} failed to reconnect: {}", label, e);
                        // Fall back to recovery if reconnect fails
                        recover_connection(conn, seq_tracker);
                    } else {
                        restart_reader_for(conn, io.socket.clone(), reader_handles, packet_tx);
                    }
                }
                None => {
                    warn!("{} has no I/O entry; marking for recovery", label);
                    recover_connection(conn, seq_tracker);
                }
            }
        }

        // Before the keepalive, so that its echo proves a repaired link at once.
        if !conn.is_answered(now_ms) {
            send_registration(conn, conn_io, reg);
        }
        if timed_out {
            continue;
        }

        if let Some(ka) = conn.housekeeping_tick(config.mode.is_classic(), now_ms)
            && let Some(io) = conn_io.get(&conn.conn_id)
        {
            let _ = io.socket.send(&ka, io.remote);
        }

        // The reader task self-heals via CONN_TIMEOUT, but a task death
        // (panic / early return) would otherwise go undetected until that window.
        // Poll its handle cheaply each tick and respawn it for a still-active link
        // so inbound ACK/NAK/keepalive traffic resumes immediately, not seconds later.
        let reader_dead = reader_handles
            .get(&conn.conn_id)
            .is_some_and(|reader| reader.handle.is_finished());
        if reader_dead && let Some(io) = conn_io.get(&conn.conn_id) {
            warn!("{}: uplink reader task ended; restarting", conn.label);
            restart_reader_for(conn, io.socket.clone(), reader_handles, packet_tx);
        }
    }

    count_answered(connections, reg, now_ms);

    // Check for connection failures and output appropriate error messages
    // This matches the C implementation's connection_housekeeping logic
    let active_connections = connections
        .iter()
        .filter(|c| !c.is_timed_out(now_ms))
        .count();

    if active_connections == 0 {
        if all_failed_at.is_none() {
            // Monotonic ms stamp on the single now_ms() clock; the all-links-failed
            // timeout below is a plain difference against the per-tick now_ms.
            *all_failed_at = Some(now_ms);
        }

        if reg.has_connected {
            error!("warning: no available connections");
        }

        // Timeout when all connections have failed. Measure elapsed-time-since-failure
        // so a transient all-down blip only trips after a full GLOBAL_TIMEOUT_MS of
        // sustained failure, not the instant uptime exceeds it.
        if let Some(failed_at) = all_failed_at
            && now_ms.saturating_sub(*failed_at) > GLOBAL_TIMEOUT_MS
        {
            // The bond is genuinely dead: every uplink is timed out and has
            // stayed that way for a full all-failed window. That, and only
            // that, is where a whole-bond re-home is allowed to consider
            // moving to a newly-resolved receiver address — see
            // `super::rehome` for why it is all-or-nothing and why a bond with
            // any live uplink is never touched. It also decides for itself
            // whether there is another address to move to and whether the rate
            // limit permits an attempt; `false` means nothing changed and the existing
            // behaviour below stands.
            let dead_for_ms = now_ms.saturating_sub(*failed_at);
            if rehome
                .try_rehome(
                    connections,
                    conn_io,
                    reg,
                    seq_tracker,
                    reader_handles,
                    packet_tx,
                    receiver_host,
                    dead_for_ms,
                    now_ms,
                )
                .await
            {
                // The bond now points somewhere new and is re-registering from
                // REG1. Re-arm the timer so the fresh handshake gets a full
                // window before the bond is declared unrecoverable again.
                *all_failed_at = Some(now_ms);
                return Ok(());
            }

            if reg.has_connected {
                error!("Failed to re-establish any connections");
                return Err(anyhow!("Failed to re-establish any connections"));
            } else {
                error!("Failed to establish any initial connections");
                return Err(anyhow!("Failed to establish any initial connections"));
            }
        }
    } else {
        *all_failed_at = None;
    }

    // NOTE: With the ring buffer sequence tracker, no cleanup is needed.
    // Old entries are naturally overwritten when the buffer wraps around.

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use srtla_core::utils::now_ms;
    use srtla_protocol::{
        ControlPacket, SRTLA_TYPE_KEEPALIVE, SRTLA_TYPE_REG_NGP, SRTLA_TYPE_REG1, SRTLA_TYPE_REG2,
    };

    use super::*;
    use crate::net::StubResolver;
    use crate::sender::connections::rebuild_uplink_socket;
    use crate::sender::uplink::{create_uplink_channel, sync_readers};
    use crate::test_helpers::{
        create_test_conn_io_map, create_test_connection, create_test_connections,
    };

    const NGP: [u8; 2] = SRTLA_TYPE_REG_NGP.to_be_bytes();

    #[tokio::test]
    async fn dead_reader_is_restarted_for_active_connection() {
        let mut connections = smallvec::smallvec![create_test_connection().await];
        let conn_id = connections[0].conn_id;
        let mut conn_io = create_test_conn_io_map(&connections);
        let mut reg = SrtlaRegistrationManager::new();
        let mut all_failed_at: Option<u64> = None;
        let mut seq_tracker = SequenceTracker::new();

        let (packet_tx, _packet_rx) = create_uplink_channel();
        let mut reader_handles: HashMap<ConnectionId, ReaderHandle> = HashMap::new();
        sync_readers(&connections, &conn_io, &mut reader_handles, &packet_tx);

        // Abort the reader and let the runtime drive cancellation to completion,
        // reproducing a silently dead task (a handle that reports is_finished()).
        reader_handles.get(&conn_id).unwrap().handle.abort();
        for _ in 0..1000 {
            if reader_handles.get(&conn_id).unwrap().handle.is_finished() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            reader_handles.get(&conn_id).unwrap().handle.is_finished(),
            "reader task should be dead after abort"
        );

        handle_housekeeping(
            &mut connections,
            &mut conn_io,
            &mut reg,
            &mut seq_tracker,
            "127.0.0.1",
            &ConfigSnapshot::default(),
            now_ms(),
            &mut all_failed_at,
            &mut reader_handles,
            &packet_tx,
            &mut RehomeGate::new(false),
        )
        .await
        .expect("housekeeping on an active connection must not fail");

        // A finished handle can never un-finish itself; a live handle proves
        // housekeeping spawned a fresh reader in its place.
        assert!(
            !reader_handles.get(&conn_id).unwrap().handle.is_finished(),
            "housekeeping must respawn the dead reader for the still-active connection"
        );
    }

    /// What one uplink did over a number of ticks.
    struct Ticked {
        /// (tick, source port, packet type) of every registration sent.
        sent: Vec<(u64, u16, u16)>,
        /// The first tick that reported the bond as failed.
        failed_at: Option<u64>,
    }

    impl Ticked {
        /// The ticks whose registration left from a new socket.
        fn rebuilt_at(&self) -> Vec<u64> {
            self.sent
                .windows(2)
                .filter(|w| w[0].1 != w[1].1)
                .map(|w| w[1].0)
                .collect()
        }
    }

    /// Tick one uplink once a second against a receiver that never answers.
    /// `prepare` puts the uplink and the handshake into their starting state.
    async fn tick_one_uplink(
        ticks: u64,
        config: ConfigSnapshot,
        prepare: impl FnOnce(&mut SrtlaConnection, &mut SrtlaRegistrationManager, u64),
    ) -> Ticked {
        let receiver = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut connections: SmallVec<SrtlaConnection, 4> =
            smallvec::smallvec![create_test_connection().await];
        let mut conn_io = create_test_conn_io_map(&connections);
        let io = conn_io.get_mut(&connections[0].conn_id).unwrap();
        io.remote = receiver.local_addr().unwrap();
        let t0 = 1_000_000;
        rebuild_uplink_socket(&mut connections[0], io, &mut SequenceTracker::new(), t0).unwrap();
        // A receiver that has answered before.
        let mut reg = SrtlaRegistrationManager::new();
        let id = connections[0].conn_id;
        reg.process_registration_packet(id, &NGP, t0 - 100_000);
        reg.check_timeouts(&[id], t0 - 1_000);
        prepare(&mut connections[0], &mut reg, t0);

        let (packet_tx, _packet_rx) = create_uplink_channel();
        let mut reader_handles = HashMap::new();
        let mut all_failed_at = None;
        let mut ticked = Ticked {
            sent: Vec::new(),
            failed_at: None,
        };
        for tick in 0..ticks {
            let result = handle_housekeeping(
                &mut connections,
                &mut conn_io,
                &mut reg,
                &mut SequenceTracker::new(),
                "127.0.0.1",
                &config,
                t0 + tick * 1_000,
                &mut all_failed_at,
                &mut reader_handles,
                &packet_tx,
                &mut RehomeGate::new(false),
            )
            .await;
            if result.is_err() && ticked.failed_at.is_none() {
                ticked.failed_at = Some(tick);
            }
            let mut buf = [0u8; 512];
            while let Ok(Ok((n, from))) = tokio::time::timeout(
                std::time::Duration::from_millis(20),
                receiver.recv_from(&mut buf),
            )
            .await
            {
                let packet_type = ControlPacket::packet_type(&buf[..n]).unwrap();
                if packet_type != SRTLA_TYPE_KEEPALIVE {
                    ticked.sent.push((tick, from.port(), packet_type));
                }
            }
        }
        ticked
    }

    /// Four rebuilds a second apart, then one every 5 s, and a registration on
    /// every tick in between on the socket the link has.
    #[tokio::test]
    async fn a_dead_link_registers_every_second_between_its_rebuilds() {
        let ticked = tick_one_uplink(14, ConfigSnapshot::default(), |conn, _, now| {
            conn.reconnection.connection_established_ms = now - 50_000;
            conn.mark_for_recovery();
        })
        .await;
        let ticks: Vec<u64> = ticked.sent.iter().map(|sent| sent.0).collect();
        assert_eq!(ticks, (0..14).collect::<Vec<_>>(), "one per tick");
        assert_eq!(ticked.rebuilt_at(), [1, 2, 3, 8, 13]);
    }

    /// A new socket is not a sign of life. If it restarted the startup grace, a bond
    /// that never comes up would never count as failed.
    #[tokio::test]
    async fn a_bond_that_never_registers_fails_despite_its_rebuilds() {
        let ticked = tick_one_uplink(18, ConfigSnapshot::default(), |conn, _, now| {
            *conn = SrtlaConnection::new_registering(
                conn.conn_id,
                conn.label.clone(),
                conn.local_ip,
                now,
            );
        })
        .await;
        let ticks: Vec<u64> = ticked.sent.iter().map(|sent| sent.0).collect();
        assert_eq!(ticks, (0..18).collect::<Vec<_>>(), "one per tick");
        assert_eq!(ticked.rebuilt_at(), [5, 10, 15]);
        assert_eq!(ticked.failed_at, Some(16), "5 s of grace, then over 10 s");
    }

    #[tokio::test]
    async fn no_socket_is_rebuilt_while_a_reg1_is_unanswered() {
        let ticked = tick_one_uplink(6, ConfigSnapshot::default(), |conn, reg, now| {
            conn.reconnection.connection_established_ms = now - 50_000;
            conn.mark_for_recovery();
            reg.process_registration_packet(conn.conn_id, &NGP, now);
        })
        .await;
        let sent: Vec<(u64, u16)> = ticked.sent.iter().map(|s| (s.0, s.2)).collect();
        assert_eq!(
            sent,
            [
                (0, SRTLA_TYPE_REG1),
                (4, SRTLA_TYPE_REG2),
                (5, SRTLA_TYPE_REG2)
            ]
        );
        assert_eq!(ticked.rebuilt_at(), [4, 5], "once the wait is over");
    }

    /// A receiver that lost the group answers the REG2 of a silent link with
    /// REG_NGP. SRT gives up after 5 s, so the bond must act on it before then.
    #[tokio::test]
    async fn a_silent_bond_accepts_a_reg_ngp_before_its_links_time_out() {
        for (heard_ms_ago, silent) in [(1_000, false), (2_000, true)] {
            let mut fixture = RehomeFixture::new(remote(1)).await;
            let now = now_ms();
            fixture.keep_all_uplinks_live(now - heard_ms_ago);
            fixture.reg.set_active_connections(2);
            fixture
                .tick(&mut RehomeGate::new(false), now)
                .await
                .unwrap();
            let id = fixture.connections[0].conn_id;
            assert!(!fixture.connections[0].is_timed_out(now));
            fixture.reg.process_registration_packet(id, &NGP, now);
            assert_eq!(fixture.reg.pending_reg2_conn().is_some(), silent);
        }
    }

    /// Selection does not run on an idle bond, so the tick has to apply the setting.
    #[tokio::test]
    async fn an_idle_link_keeps_its_socket_for_the_configured_timeout() {
        for (conn_timeout_ms, rebuilt_at) in [(12_000, &[][..]), (5_000, &[1][..])] {
            let config = ConfigSnapshot {
                conn_timeout_ms,
                ..ConfigSnapshot::default()
            };
            let ticked = tick_one_uplink(2, config, |conn, _, now| {
                conn.connected = true;
                conn.last_received = Some(now - 4_500);
            })
            .await;
            assert_eq!(ticked.sent.len(), 2, "it re-registers in place meanwhile");
            assert_eq!(ticked.rebuilt_at(), rebuilt_at);
        }
    }

    /// The all-uplinks-failed timeout must measure time *since* the links failed,
    /// not the uptime captured at the moment of failure. With the buggy
    /// uptime-at-failure measure, the timer tripped on the first all-down pass as
    /// soon as total uptime exceeded `GLOBAL_TIMEOUT_MS`, erroring on a transient
    /// blip. Arming and the first re-check must not error; only a full
    /// `GLOBAL_TIMEOUT_MS` of sustained failure may fire it.
    ///
    /// `handle_housekeeping` takes `now` as an argument, so the elapsed-since-
    /// failure window is driven by the explicit timestamps passed here — no tokio
    /// virtual clock. `now_ms()` is monotonic and not tokio-controlled, so a paused
    /// clock could not drive this anymore.
    #[tokio::test]
    async fn all_failed_timeout_measures_elapsed_since_failure() {
        let mut connections = create_test_connections(2).await;
        let mut conn_io = create_test_conn_io_map(&connections);
        let mut reg = SrtlaRegistrationManager::new();
        // Models a stream that was established and then lost every link.
        reg.has_connected = true;
        let mut reader_handles: HashMap<ConnectionId, ReaderHandle> = HashMap::new();
        let (packet_tx, _packet_rx) = tokio::sync::mpsc::unbounded_channel::<UplinkPacket>();
        let mut all_failed_at: Option<u64> = None;
        let mut seq_tracker = SequenceTracker::new();

        let t0 = now_ms();

        // Drop all uplinks. Stamp the last reconnect attempt past the whole
        // test window so housekeeping reaches the timeout branch instead of
        // attempting a socket reconnection.
        for conn in connections.iter_mut() {
            conn.mark_for_recovery();
            conn.reconnection.last_reconnect_attempt_ms = t0 + 10 * GLOBAL_TIMEOUT_MS;
        }

        // Arm: first all-down pass. Uptime is irrelevant (only now - failed_at
        // matters), so arming must not error however long the process has run.
        let armed = handle_housekeeping(
            &mut connections,
            &mut conn_io,
            &mut reg,
            &mut seq_tracker,
            "127.0.0.1",
            &ConfigSnapshot::default(),
            t0,
            &mut all_failed_at,
            &mut reader_handles,
            &packet_tx,
            &mut RehomeGate::new(false),
        )
        .await;
        assert!(armed.is_ok(), "arming the all-failed timer must not error");
        assert!(all_failed_at.is_some(), "the failure timer should be armed");

        // Still within the window: no error until a full GLOBAL_TIMEOUT_MS elapses.
        let within = handle_housekeeping(
            &mut connections,
            &mut conn_io,
            &mut reg,
            &mut seq_tracker,
            "127.0.0.1",
            &ConfigSnapshot::default(),
            t0 + GLOBAL_TIMEOUT_MS - 1000,
            &mut all_failed_at,
            &mut reader_handles,
            &packet_tx,
            &mut RehomeGate::new(false),
        )
        .await;
        assert!(
            within.is_ok(),
            "no error until a full {GLOBAL_TIMEOUT_MS}ms has elapsed since the links failed"
        );

        // Past the window: fires.
        let fired = handle_housekeeping(
            &mut connections,
            &mut conn_io,
            &mut reg,
            &mut seq_tracker,
            "127.0.0.1",
            &ConfigSnapshot::default(),
            t0 + GLOBAL_TIMEOUT_MS + 1000,
            &mut all_failed_at,
            &mut reader_handles,
            &packet_tx,
            &mut RehomeGate::new(false),
        )
        .await;
        assert!(
            fired.is_err(),
            "the all-failed timeout must fire once a full {GLOBAL_TIMEOUT_MS}ms has elapsed since \
             failure"
        );
    }

    /// A bond in the shape the re-home trigger cares about: uplinks on
    /// 127.0.0.1 (so a socket rebuild really binds), all pinned to `remote`.
    struct RehomeFixture {
        connections: SmallVec<SrtlaConnection, 4>,
        conn_io: ConnIoMap,
        reg: SrtlaRegistrationManager,
        seq_tracker: SequenceTracker,
        reader_handles: HashMap<ConnectionId, ReaderHandle>,
        all_failed_at: Option<u64>,
    }

    impl RehomeFixture {
        async fn new(remote: SocketAddr) -> Self {
            let connections = smallvec::smallvec![
                create_test_connection().await,
                create_test_connection().await,
            ];
            let mut conn_io = create_test_conn_io_map(&connections);
            for io in conn_io.values_mut() {
                io.remote = remote;
            }
            let mut reg = SrtlaRegistrationManager::new();
            // Models a stream that was established and then lost, so the
            // all-failed branch takes the "re-establish" path.
            reg.has_connected = true;
            Self {
                connections,
                conn_io,
                reg,
                seq_tracker: SequenceTracker::new(),
                reader_handles: HashMap::new(),
                all_failed_at: None,
            }
        }

        /// Keep every uplink live as of `now` (fresh delivery proof, grace
        /// window open), so the bond reads as healthy however far the test
        /// clock has advanced.
        fn keep_all_uplinks_live(&mut self, now: u64) {
            for conn in self.connections.iter_mut() {
                conn.connected = true;
                conn.last_received = Some(now);
            }
        }

        fn receiver_answers(&mut self) {
            let ngp = srtla_protocol::SRTLA_TYPE_REG_NGP.to_be_bytes();
            let uplink = self.connections[0].conn_id;
            self.reg.process_registration_packet(uplink, &ngp, 0);
        }

        /// Drop every uplink and stamp its last reconnect attempt past the test
        /// window so housekeeping reaches the all-failed branch rather than
        /// spending the tick on per-link socket reconnections.
        fn kill_all_uplinks(&mut self, at: u64) {
            for conn in self.connections.iter_mut() {
                conn.mark_for_recovery();
                conn.reconnection.last_reconnect_attempt_ms = at + 10 * GLOBAL_TIMEOUT_MS;
            }
        }

        async fn tick(&mut self, gate: &mut RehomeGate, now: u64) -> Result<()> {
            let (packet_tx, _packet_rx) = create_uplink_channel();
            handle_housekeeping(
                &mut self.connections,
                &mut self.conn_io,
                &mut self.reg,
                &mut self.seq_tracker,
                "rec.example.com",
                &ConfigSnapshot::default(),
                now,
                &mut self.all_failed_at,
                &mut self.reader_handles,
                &packet_tx,
                gate,
            )
            .await
        }

        fn remotes(&self) -> Vec<SocketAddr> {
            let mut remotes: Vec<SocketAddr> = self
                .connections
                .iter()
                .map(|c| self.conn_io.get(&c.conn_id).unwrap().remote)
                .collect();
            remotes.sort();
            remotes.dedup();
            remotes
        }
    }

    fn remote(last: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, last)), 5000)
    }

    /// The most important half of the policy: a bond with a live uplink is never
    /// re-homed, however far the receiver's DNS has drifted. The lookup must not
    /// even happen — GeoDNS answers change constantly on a healthy bond.
    #[tokio::test]
    async fn a_healthy_bond_is_never_re_homed_however_much_dns_drifts() {
        let old = remote(1);
        let mut fixture = RehomeFixture::new(old).await;
        let resolver = StubResolver::new(vec![Some(vec![remote(9)])]);
        let mut gate = RehomeGate::with_resolver(true, resolver.clone());

        // Both uplinks stay live, so the all-failed timer never arms.
        let t0 = now_ms();
        for now in [t0, t0 + GLOBAL_TIMEOUT_MS * 3] {
            fixture.keep_all_uplinks_live(now);
            fixture
                .tick(&mut gate, now)
                .await
                .expect("a healthy bond must not error");
        }

        assert_eq!(resolver.calls(), 0, "a live bond must not even re-resolve");
        assert_eq!(fixture.remotes(), vec![old]);
        assert_eq!(gate.rehome_count(), 0);
        assert!(fixture.all_failed_at.is_none());
    }

    /// A dead bond alone is not enough: the receiver hostname must actually have
    /// stopped answering with the address we are pinned to. Otherwise the
    /// ordinary all-failed error path stands and normal reconnects continue.
    #[tokio::test]
    async fn a_dead_bond_with_unchanged_dns_is_not_re_homed() {
        let old = remote(1);
        let mut fixture = RehomeFixture::new(old).await;
        fixture.receiver_answers();
        // Answer with a reordered multi-A set that still lists our address.
        let resolver = StubResolver::new(vec![Some(vec![remote(7), old])]);
        let mut gate = RehomeGate::with_resolver(true, resolver.clone());

        let t0 = now_ms();
        fixture.kill_all_uplinks(t0);
        fixture
            .tick(&mut gate, t0)
            .await
            .expect("arming must not error");
        let fired = fixture
            .tick(&mut gate, t0 + GLOBAL_TIMEOUT_MS + 1_000)
            .await;

        assert_eq!(resolver.calls(), 1, "the probe runs, and answers 'no move'");
        assert_eq!(fixture.remotes(), vec![old], "the bond must stay put");
        assert_eq!(gate.rehome_count(), 0);
        assert!(
            fired.is_err(),
            "without drift the pre-existing all-failed error must still fire"
        );
    }

    /// A dead bond must not be re-homed before the existing all-failed window
    /// has elapsed — a blip where every modem drops for a second or two is
    /// exactly what that window exists to absorb.
    #[tokio::test]
    async fn a_dead_bond_inside_the_all_failed_window_is_not_probed() {
        let old = remote(1);
        let mut fixture = RehomeFixture::new(old).await;
        let resolver = StubResolver::new(vec![Some(vec![remote(9)])]);
        let mut gate = RehomeGate::with_resolver(true, resolver.clone());

        let t0 = now_ms();
        fixture.kill_all_uplinks(t0);
        fixture
            .tick(&mut gate, t0)
            .await
            .expect("arming must not error");
        fixture
            .tick(&mut gate, t0 + GLOBAL_TIMEOUT_MS - 1_000)
            .await
            .expect("inside the window nothing fires");

        assert_eq!(resolver.calls(), 0, "no probe inside the all-failed window");
        assert_eq!(fixture.remotes(), vec![old]);
    }

    /// The whole trigger, end to end: dead past the window plus real drift moves
    /// every uplink together, re-arms the all-failed timer instead of erroring,
    /// and is then rate-limited even though DNS still says the receiver moved.
    #[tokio::test]
    async fn a_dead_bond_with_drift_re_homes_once_then_is_rate_limited() {
        let old = remote(1);
        let new = remote(9);
        let mut fixture = RehomeFixture::new(old).await;
        let resolver = StubResolver::new(vec![Some(vec![new]), Some(vec![new])]);
        let mut gate = RehomeGate::with_resolver(true, resolver.clone());

        let t0 = now_ms();
        fixture.kill_all_uplinks(t0);
        fixture
            .tick(&mut gate, t0)
            .await
            .expect("arming must not error");

        let moved_at = t0 + GLOBAL_TIMEOUT_MS + 1_000;
        fixture
            .tick(&mut gate, moved_at)
            .await
            .expect("a successful re-home replaces the all-failed error");

        assert_eq!(fixture.remotes(), vec![new], "every uplink moved together");
        assert_eq!(gate.rehome_count(), 1);
        assert_eq!(
            fixture.all_failed_at,
            Some(moved_at),
            "the fresh registration gets a full window before the bond is declared unrecoverable \
             again"
        );
        assert!(
            fixture
                .connections
                .iter()
                .all(|c| fixture.reg.is_awaiting_reg3(c.conn_id)),
            "every uplink registers from scratch at the new address"
        );

        // The new address has answered and died too, inside the rate-limit window.
        fixture.receiver_answers();
        fixture.kill_all_uplinks(moved_at);
        let fired = fixture
            .tick(&mut gate, moved_at + GLOBAL_TIMEOUT_MS + 1_000)
            .await;
        assert_eq!(resolver.calls(), 1, "the rate limit gates the lookup too");
        assert_eq!(gate.rehome_count(), 1);
        assert!(fired.is_err(), "the all-failed error path stands meanwhile");
    }

    /// `--no-rehome` restores the pre-existing behaviour exactly.
    #[tokio::test]
    async fn the_opt_out_leaves_a_dead_drifted_bond_where_it_is() {
        let old = remote(1);
        let mut fixture = RehomeFixture::new(old).await;
        let resolver = StubResolver::new(vec![Some(vec![remote(9)])]);
        let mut gate = RehomeGate::with_resolver(false, resolver.clone());

        let t0 = now_ms();
        fixture.kill_all_uplinks(t0);
        fixture
            .tick(&mut gate, t0)
            .await
            .expect("arming must not error");
        let fired = fixture
            .tick(&mut gate, t0 + GLOBAL_TIMEOUT_MS + 1_000)
            .await;

        assert_eq!(resolver.calls(), 0);
        assert_eq!(fixture.remotes(), vec![old]);
        assert!(
            fired.is_err(),
            "the pre-existing all-failed error must fire"
        );
    }
}
