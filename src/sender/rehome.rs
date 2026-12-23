//! Whole-bond re-home: move every uplink to a newly-resolved receiver address
//! and register from scratch.
//!
//! # Why the whole bond, or nothing
//!
//! SRTLA registration binds the bond to a receiver-generated connection id
//! (REG1 → REG2 → REG3). That id only means something to the receiver *instance*
//! that minted it, so repointing one uplink at a fresh DNS answer would split
//! the bond across two receiver identities — the moved link would arrive at an
//! instance that has never heard of our group and would be worse off than it was
//! talking to a stale address. The per-uplink reconnect path therefore never
//! swaps `io.remote` (it only warns; see [`super::connections`]). This module is
//! the one sanctioned place that address changes, and only because it changes it
//! for **every** uplink in the same housekeeping pass and then re-registers the
//! whole bond.
//!
//! # When it fires
//!
//! Conservatively, and only from the dead-bond branch of housekeeping. Every one
//! of these must hold:
//!
//! 1. Every uplink has timed out (`active_connections == 0`) *and* has stayed
//!    that way past the existing all-links-failed window
//!    ([`super::housekeeping::GLOBAL_TIMEOUT_MS`]) — the same timer that already
//!    decides the bond is unrecoverable, not a second parallel one. A bond with
//!    any live uplink is never re-homed.
//! 2. A fresh resolution of the receiver hostname succeeds *and* answers with
//!    none of the addresses the bond is pinned to. A failed or empty lookup is
//!    not drift, and a reordered multi-A answer that still lists one of our
//!    addresses is not drift either.
//! 3. The per-process rate limit allows it: at most one probe+re-home attempt
//!    per [`REHOME_MIN_INTERVAL_MS`].
//!
//! Condition 2 protects an address that works from a short outage. An address
//! that has never answered has nothing to protect: DNS may list a dead one first.
//! The bond then moves on to the next address in the answer, and tries again
//! every [`UNANSWERED_INTERVAL_MS`].
//!
//! Nothing about the wire changes: the move is the standard registration flow, indistinguishable to the C reference receiver,
//! BELABOX, or irlserver `srtla_rec` from a sender that just started.
//!
//! # Composing with a SIGHUP IP reload
//!
//! Re-home rebuilds whatever uplinks the bond currently has, so it always runs
//! against the local-IP set that the last accepted reload installed. In the
//! other direction, a reload dials each added uplink at the address the bond
//! already uses in that uplink's family, with no lookup. Only a family the bond
//! has no address in takes a fresh lookup, once per reload. A reload therefore
//! never splits the bond, and a reload after a re-home joins the address the
//! bond moved to. Neither order can leave uplinks split across two receivers.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use smallvec::SmallVec;
use srtla_core::connection::SrtlaConnection;
use srtla_core::registration::SrtlaRegistrationManager;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, warn};

use super::connections::{
    pinned_remotes, rebuild_uplink_socket, receiver_moved, recover_connection, send_registration,
};
use super::sequence::SequenceTracker;
use super::uplink::{ConnIoMap, ConnectionId, ReaderHandle, UplinkPacket, restart_reader_for};
use crate::net::{DnsResolver, ReceiverResolver, ResolvedAddrs, select_remote_for_source};

/// At most one re-home *attempt* per minute, process-wide. The limit covers the
/// DNS probe as well as the migration: housekeeping runs every second, and a
/// dead bond would otherwise mean a receiver lookup every second for as long as
/// the outage lasts.
pub const REHOME_MIN_INTERVAL_MS: u64 = 60_000;

/// The same limit while the receiver has never answered. With several addresses
/// this is about how long each one gets, and a bond that starts without coverage
/// must not stay on a dead one for a minute after coverage returns.
const UNANSWERED_INTERVAL_MS: u64 = 10_000;

/// Trigger-policy state for whole-bond re-home: the opt-out switch, the rate
/// limit, and the resolver seam.
pub struct RehomeGate {
    enabled: bool,
    resolver: Arc<dyn ReceiverResolver>,
    /// When we last spent a probe slot. `None` = never, so the first dead bond
    /// gets its lookup immediately.
    last_probe_ms: Option<u64>,
    /// Completed migrations. Log-only telemetry: [`crate::stats::StatsSnapshot`]
    /// is a published JSON/Prometheus contract and this counter is not worth
    /// widening it for.
    rehomes: u64,
}

impl RehomeGate {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            resolver: Arc::new(DnsResolver),
            last_probe_ms: None,
            rehomes: 0,
        }
    }

    /// Claim this tick's probe slot, or report that the rate limit (or the
    /// opt-out) forbids one. Pure aside from the stamp it records.
    fn claim_probe(&mut self, now: u64, min_interval_ms: u64) -> bool {
        if !self.enabled {
            return false;
        }
        if let Some(last) = self.last_probe_ms
            && now.saturating_sub(last) < min_interval_ms
        {
            return false;
        }
        self.last_probe_ms = Some(now);
        true
    }

    /// Try to migrate the whole bond to a freshly-resolved receiver address.
    ///
    /// Called only from the dead-bond branch of housekeeping, which supplies the
    /// "every uplink has been down for longer than the all-failed window" half of
    /// the trigger; this method supplies the rate limit and the DNS-drift half.
    /// Returns `true` only when the bond was actually repointed, in which case the
    /// caller re-arms the all-failed timer to give the fresh registration a full
    /// window before the bond is declared unrecoverable.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn try_rehome(
        &mut self,
        connections: &mut SmallVec<SrtlaConnection, 4>,
        conn_io: &mut ConnIoMap,
        reg: &mut SrtlaRegistrationManager,
        seq_tracker: &mut SequenceTracker,
        reader_handles: &mut HashMap<ConnectionId, ReaderHandle>,
        packet_tx: &UnboundedSender<UplinkPacket>,
        receiver_host: &str,
        dead_for_ms: u64,
        now: u64,
    ) -> bool {
        // Every address the bond is currently pinned to. Startup dials every uplink
        // from one answer and a reload reuses the bond's address per family, so
        // this normally holds at most one address per family.
        let current: ResolvedAddrs = pinned_remotes(connections, conn_io);
        let Some(&pinned) = current.first() else {
            return false;
        };

        let answered = reg.receiver_answered();
        let min_interval_ms = if answered {
            REHOME_MIN_INTERVAL_MS
        } else {
            UNANSWERED_INTERVAL_MS
        };
        if !self.claim_probe(now, min_interval_ms) {
            return false;
        }

        let Some(fresh) = self
            .resolver
            .resolve(receiver_host.to_string(), pinned.port())
            .await
        else {
            return false;
        };

        let (reason, fresh) = if receiver_moved(&current, &fresh) {
            ("no longer resolves to", fresh)
        } else if !answered && let Some(next) = next_addresses(&current, &fresh) {
            ("has never answered at", next)
        } else {
            debug!(
                "bond down for {dead_for_ms}ms but {receiver_host} still resolves to it; not \
                 re-homing, normal reconnects continue"
            );
            return false;
        };

        let answers: SmallVec<String, 4> = fresh.iter().map(ToString::to_string).collect();
        // An answer that no uplink can reach is not somewhere to move. Migrating
        // would drop every link and leave nothing for a later re-home to repoint.
        if !connections
            .iter()
            .any(|conn| select_remote_for_source(&fresh, conn.local_ip).is_ok())
        {
            warn!(
                "{receiver_host} now resolves to [{}], but no uplink has an address in those \
                 families; not re-homing",
                answers.join(", ")
            );
            return false;
        }
        warn!(
            "re-homing the whole bond: {receiver_host} {reason} {pinned} and every uplink has \
             been down for {dead_for_ms}ms; moving {} uplink(s) to [{}] and re-registering from \
             scratch",
            connections.len(),
            answers.join(", ")
        );

        rehome_bond(
            connections,
            conn_io,
            reg,
            seq_tracker,
            reader_handles,
            packet_tx,
            &fresh,
            now,
        );
        self.rehomes = self.rehomes.saturating_add(1);
        true
    }
}

/// For each address in `current`, the one after it among the `fresh` answers of its
/// family, starting over at the end. `None` if there is no other address to try.
fn next_addresses(current: &[SocketAddr], fresh: &[SocketAddr]) -> Option<ResolvedAddrs> {
    let next = |pinned: &SocketAddr| {
        let mut family = ResolvedAddrs::new();
        for addr in fresh {
            if addr.is_ipv4() == pinned.is_ipv4() && !family.contains(addr) {
                family.push(*addr);
            }
        }
        let after = family.iter().position(|a| a == pinned).map_or(0, |i| i + 1);
        *family.iter().cycle().nth(after).unwrap_or(pinned)
    };
    let next: ResolvedAddrs = current.iter().map(next).collect();
    (next[..] != *current).then_some(next)
}

#[cfg(any(test, feature = "test-internals"))]
impl RehomeGate {
    /// Build a gate over a stub resolver, for tests that drive the trigger
    /// policy without DNS.
    pub fn with_resolver(enabled: bool, resolver: Arc<dyn ReceiverResolver>) -> Self {
        Self {
            enabled,
            resolver,
            last_probe_ms: None,
            rehomes: 0,
        }
    }

    pub fn rehome_count(&self) -> u64 {
        self.rehomes
    }
}

/// Repoint every uplink at the first `new_remotes` answer in its own address
/// family and restart registration.
///
/// An uplink whose family the answer no longer offers is dropped from the bond:
/// it has nothing it could send to, and keeping it would leave a socketless
/// participant in the handshake below. A later IP-list
/// reload that names it dials it fresh.
///
/// All-or-nothing in the sense that matters: the remote swap happens for the
/// whole bond in one pass, before any socket is rebuilt, so an uplink whose
/// socket rebuild then fails is still coherently part of the migrated bond — the
/// ordinary reconnect path picks it up on a later tick and dials the *new*
/// address. The bond can never end up half on one receiver instance and half on
/// another.
#[allow(clippy::too_many_arguments)]
fn rehome_bond(
    connections: &mut SmallVec<SrtlaConnection, 4>,
    conn_io: &mut ConnIoMap,
    reg: &mut SrtlaRegistrationManager,
    seq_tracker: &mut SequenceTracker,
    reader_handles: &mut HashMap<ConnectionId, ReaderHandle>,
    packet_tx: &UnboundedSender<UplinkPacket>,
    new_remotes: &[SocketAddr],
    now: u64,
) {
    // Pass 1 — the atomic part, all from one DNS answer before any socket is
    // rebuilt. Nothing here can fail.
    connections.retain(
        |conn| match select_remote_for_source(new_remotes, conn.local_ip) {
            Ok(remote) => {
                if let Some(io) = conn_io.get_mut(&conn.conn_id) {
                    io.remote = remote;
                }
                true
            }
            Err(e) => {
                warn!("{}: {e}; dropping it from the re-homed bond", conn.label);
                conn_io.remove(&conn.conn_id);
                if let Some(reader) = reader_handles.remove(&conn.conn_id) {
                    reader.handle.abort();
                }
                seq_tracker.remove_connection(conn.conn_id);
                false
            }
        },
    );

    // Start the handshake over. `reset_for_rehome` keeps our half of the SRTLA id
    // (so a receiver deriving its half deterministically reissues the same full id
    // and a load balancer keeps tracking one group). The uplinks then register
    // exactly like those of a fresh sender.
    reg.reset_for_rehome();

    // Pass 2 — rebuild each socket against the new remote, reset the link's
    // protocol state, drop its sequence-tracker ownership, respawn its reader and
    // register it.
    for conn in connections.iter_mut() {
        // Without this the next tick could replace the new socket while the
        // answers to its first REG2 are on their way.
        conn.record_reconnect_attempt(now);
        let rebuilt = match conn_io.get_mut(&conn.conn_id) {
            Some(io) => rebuild_uplink_socket(conn, io, seq_tracker, now)
                .map(|()| restart_reader_for(conn, io.socket.clone(), reader_handles, packet_tx)),
            None => Err(anyhow::anyhow!("it has no I/O entry")),
        };
        match rebuilt {
            Ok(()) => send_registration(conn, conn_io, reg),
            Err(e) => {
                warn!(
                    "{}: failed to rebuild socket for re-home ({e}); leaving it to the reconnect \
                     path, which will dial the re-homed address",
                    conn.label
                );
                recover_connection(conn, seq_tracker);
                // The old receiver may still answer this socket, and that would pull
                // the bond back.
                if let Some(reader) = reader_handles.remove(&conn.conn_id) {
                    reader.handle.abort();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use srtla_core::utils::now_ms;

    use super::*;
    use crate::net::StubResolver;
    use crate::sender::uplink::create_uplink_channel;
    use crate::test_helpers::{create_test_conn_io_map, create_test_connection};

    fn addr(last: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, last)), 5000)
    }

    struct Bond {
        connections: SmallVec<SrtlaConnection, 4>,
        conn_io: ConnIoMap,
        reg: SrtlaRegistrationManager,
        seq_tracker: SequenceTracker,
        reader_handles: HashMap<ConnectionId, ReaderHandle>,
    }

    impl Bond {
        /// Two uplinks on 127.0.0.1 (so a socket rebuild really binds), both
        /// pinned to `remote`.
        async fn new(remote: SocketAddr) -> Self {
            let connections = smallvec::smallvec![
                create_test_connection().await,
                create_test_connection().await,
            ];
            let mut conn_io = create_test_conn_io_map(&connections);
            for io in conn_io.values_mut() {
                io.remote = remote;
            }
            Self {
                connections,
                conn_io,
                reg: SrtlaRegistrationManager::new(),
                seq_tracker: SequenceTracker::new(),
                reader_handles: HashMap::new(),
            }
        }

        fn receiver_answers(&mut self) {
            let ngp = srtla_protocol::SRTLA_TYPE_REG_NGP.to_be_bytes();
            let uplink = self.connections[0].conn_id;
            self.reg.process_registration_packet(uplink, &ngp, 0);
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

    #[test]
    fn next_addresses_go_round_within_each_family() {
        let list = [addr(1), v6(6000), addr(1), addr(2), addr(3)];
        for (from, to) in [(1, 2), (2, 3), (3, 1), (9, 1)] {
            assert_eq!(
                next_addresses(&[addr(from)], &list).as_deref(),
                Some(&[addr(to)][..])
            );
        }
        assert_eq!(
            next_addresses(&[v6(6000), addr(2)], &list).as_deref(),
            Some(&[v6(6000), addr(3)][..]),
            "a family with one address keeps it"
        );
        assert_eq!(next_addresses(&[addr(1)], &[addr(1), v6(6000)]), None);
        assert_eq!(next_addresses(&[addr(1)], &[]), None);
    }

    #[tokio::test]
    async fn an_address_that_never_answers_gives_way_to_the_next() {
        let list = || Some(vec![addr(1), addr(2)]);
        let mut bond = Bond::new(addr(1)).await;
        let resolver = StubResolver::new(vec![list(), list(), list()]);
        let mut gate = RehomeGate::with_resolver(true, resolver.clone());

        let t0 = now_ms();
        assert!(run_try_rehome(&mut bond, &mut gate, t0).await);
        assert_eq!(bond.remotes(), vec![addr(2)], "every uplink moved together");
        assert!(!run_try_rehome(&mut bond, &mut gate, t0 + 1_000).await);
        assert_eq!(resolver.calls(), 1);

        // This one does not answer either.
        let t1 = t0 + UNANSWERED_INTERVAL_MS;
        assert!(run_try_rehome(&mut bond, &mut gate, t1).await);
        assert_eq!(bond.remotes(), vec![addr(1)]);

        // This one does, so an outage no longer moves the bond.
        bond.receiver_answers();
        let t2 = t1 + REHOME_MIN_INTERVAL_MS;
        assert!(!run_try_rehome(&mut bond, &mut gate, t2).await);
        assert_eq!(resolver.calls(), 3);
        assert_eq!(bond.remotes(), vec![addr(1)]);
    }

    async fn run_try_rehome(bond: &mut Bond, gate: &mut RehomeGate, now: u64) -> bool {
        let (packet_tx, _packet_rx) = create_uplink_channel();
        gate.try_rehome(
            &mut bond.connections,
            &mut bond.conn_io,
            &mut bond.reg,
            &mut bond.seq_tracker,
            &mut bond.reader_handles,
            &packet_tx,
            "rec.example.com",
            30_000,
            now,
        )
        .await
    }

    #[test]
    fn receiver_moved_needs_every_pinned_address_to_be_gone() {
        // Still listed: not a move.
        assert!(!receiver_moved(&[addr(1)], &[addr(1)]));
        // Multi-A reorder that still lists ours: not a move.
        assert!(!receiver_moved(&[addr(1)], &[addr(2), addr(1)]));
        // One uplink is still on a listed address: not a move for the bond.
        assert!(!receiver_moved(&[addr(1), addr(2)], &[addr(2), addr(3)]));
        // Every pinned address is gone: a move.
        assert!(receiver_moved(&[addr(1), addr(2)], &[addr(3)]));
        // An empty answer told us nothing.
        assert!(!receiver_moved(&[addr(1)], &[]));
        // Nothing pinned: nothing to move.
        assert!(!receiver_moved(&[], &[addr(1)]));
    }

    #[test]
    fn probe_slot_is_rate_limited_and_respects_the_opt_out() {
        let mut gate = RehomeGate::new(true);
        assert!(
            gate.claim_probe(1_000, REHOME_MIN_INTERVAL_MS),
            "the first dead bond probes at once"
        );
        assert!(
            !gate.claim_probe(1_000 + REHOME_MIN_INTERVAL_MS - 1, REHOME_MIN_INTERVAL_MS),
            "a second attempt inside the window must be refused"
        );
        assert!(
            gate.claim_probe(1_000 + REHOME_MIN_INTERVAL_MS, REHOME_MIN_INTERVAL_MS),
            "the slot is due again once the window has passed"
        );

        let mut off = RehomeGate::new(false);
        assert!(!off.claim_probe(1_000, 0), "--no-rehome must never probe");
    }

    #[tokio::test]
    async fn a_failed_lookup_is_not_drift() {
        let old = addr(1);
        let mut bond = Bond::new(old).await;
        let resolver = StubResolver::new(vec![None]);
        let mut gate = RehomeGate::with_resolver(true, resolver.clone());

        assert!(!run_try_rehome(&mut bond, &mut gate, now_ms()).await);
        assert_eq!(resolver.calls(), 1);
        assert_eq!(bond.remotes(), vec![old], "the bond must stay put");
        assert_eq!(gate.rehome_count(), 0);
    }

    #[tokio::test]
    async fn unchanged_dns_does_not_re_home() {
        let old = addr(1);
        let mut bond = Bond::new(old).await;
        bond.receiver_answers();
        // A reordered multi-A answer that still lists our address.
        let resolver = StubResolver::new(vec![Some(vec![addr(7), old])]);
        let mut gate = RehomeGate::with_resolver(true, resolver.clone());

        assert!(!run_try_rehome(&mut bond, &mut gate, now_ms()).await);
        assert_eq!(bond.remotes(), vec![old]);
        assert_eq!(gate.rehome_count(), 0);
    }

    #[tokio::test]
    async fn the_opt_out_skips_the_lookup_entirely() {
        let old = addr(1);
        let mut bond = Bond::new(old).await;
        let resolver = StubResolver::new(vec![Some(vec![addr(9)])]);
        let mut gate = RehomeGate::with_resolver(false, resolver.clone());

        assert!(!run_try_rehome(&mut bond, &mut gate, now_ms()).await);
        assert_eq!(resolver.calls(), 0, "--no-rehome must not even resolve");
        assert_eq!(bond.remotes(), vec![old]);
    }

    #[tokio::test]
    async fn drift_re_homes_once_then_is_rate_limited() {
        let old = addr(1);
        let new = addr(9);
        let mut bond = Bond::new(old).await;
        let resolver = StubResolver::new(vec![Some(vec![new]), Some(vec![new])]);
        let mut gate = RehomeGate::with_resolver(true, resolver.clone());

        let t0 = now_ms();
        assert!(run_try_rehome(&mut bond, &mut gate, t0).await);
        assert_eq!(bond.remotes(), vec![new], "every uplink moved together");
        assert_eq!(gate.rehome_count(), 1);

        // Still drifting (the stub would answer again), but inside the window.
        assert!(!run_try_rehome(&mut bond, &mut gate, t0 + 1_000).await);
        assert_eq!(resolver.calls(), 1, "the rate limit gates the lookup too");
        assert_eq!(gate.rehome_count(), 1);
    }

    #[tokio::test]
    async fn re_home_preserves_our_id_half_and_resets_to_pre_reg1() {
        let mut bond = Bond::new(addr(1)).await;

        // Model a bond that had fully registered against the old receiver, lost it,
        // and has a REG1 unanswered.
        let client_half: Vec<u8> = bond.reg.srtla_id()[..srtla_protocol::SRTLA_ID_LEN / 2].to_vec();
        bond.reg.srtla_id[srtla_protocol::SRTLA_ID_LEN / 2..].fill(0xab);
        let ngp = srtla_protocol::SRTLA_TYPE_REG_NGP.to_be_bytes();
        bond.reg.process_registration_packet(1, &ngp, now_ms());
        bond.reg.set_active_connections(1);

        let resolver = StubResolver::new(vec![Some(vec![addr(9)])]);
        let mut gate = RehomeGate::with_resolver(true, resolver);
        assert!(run_try_rehome(&mut bond, &mut gate, now_ms()).await);

        assert_eq!(
            &bond.reg.srtla_id()[..srtla_protocol::SRTLA_ID_LEN / 2],
            &client_half[..],
            "our half of the SRTLA id must survive the move so a deterministic receiver reissues \
             the same full id"
        );
        assert_ne!(
            &bond.reg.srtla_id()[srtla_protocol::SRTLA_ID_LEN / 2..],
            &[0xab; srtla_protocol::SRTLA_ID_LEN / 2][..],
            "the old receiver's half must be discarded, and re-randomized (not zeroed) so the \
             REG1 looks exactly like a fresh sender's"
        );

        assert_eq!(bond.reg.pending_reg2_conn(), None);
        assert_eq!(bond.reg.active_connections(), 0);
        assert!(
            bond.connections
                .iter()
                .all(|c| bond.reg.is_awaiting_reg3(c.conn_id)),
            "every uplink sent a REG2, like those of a fresh sender"
        );
    }

    #[tokio::test]
    async fn re_home_clears_connection_and_seq_tracker_state() {
        let mut bond = Bond::new(addr(1)).await;

        // Give both links live-looking state and sequence-tracker ownership.
        for conn in bond.connections.iter_mut() {
            conn.connected = true;
            conn.in_flight_packets = 5;
        }
        let owner = bond.connections[0].conn_id;
        let t0 = now_ms();
        bond.seq_tracker.insert(1000, owner, t0);
        assert_eq!(bond.seq_tracker.get(1000, t0), Some(owner));

        let resolver = StubResolver::new(vec![Some(vec![addr(9)])]);
        let mut gate = RehomeGate::with_resolver(true, resolver);
        assert!(run_try_rehome(&mut bond, &mut gate, t0).await);

        assert_eq!(
            bond.seq_tracker.get(1000, t0),
            None,
            "a re-homed link must not stay the owner of sequences it can no longer answer for"
        );
        for conn in &bond.connections {
            assert!(!conn.connected, "{} must be unregistered", conn.label);
            assert_eq!(conn.in_flight_packets, 0);
        }
        assert_eq!(
            bond.reader_handles.len(),
            bond.connections.len(),
            "every re-homed uplink gets a fresh reader"
        );
    }

    fn v6(port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::LOCALHOST), port)
    }

    #[tokio::test]
    async fn re_home_picks_the_answer_in_each_uplinks_family() {
        let mut bond = Bond::new(addr(1)).await;
        let resolver = StubResolver::new(vec![Some(vec![v6(6000), addr(2)])]);
        let mut gate = RehomeGate::with_resolver(true, resolver);

        assert!(run_try_rehome(&mut bond, &mut gate, now_ms()).await);
        assert_eq!(
            bond.remotes(),
            vec![addr(2)],
            "IPv4 uplinks skip the IPv6 answer listed first"
        );
    }

    #[tokio::test]
    async fn re_home_drops_uplinks_whose_family_the_answer_lacks() {
        use crate::net::{SourceIpBinder, UplinkBinder};
        use crate::sender::connections::create_connections_from_ips;

        let mut bond = Bond::new(addr(1)).await;
        let binder: Arc<dyn UplinkBinder> = Arc::new(SourceIpBinder);
        let added = create_connections_from_ips(
            &[IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)],
            &[],
            &["[::1]:5000".parse().unwrap()],
            "::1",
            5000,
            &binder,
            &mut bond.conn_io,
        );
        assert_eq!(added.len(), 1);
        let v6_id = added[0].conn_id;
        bond.connections.extend(added);

        let resolver = StubResolver::new(vec![Some(vec![addr(2)])]);
        let mut gate = RehomeGate::with_resolver(true, resolver);
        assert!(run_try_rehome(&mut bond, &mut gate, now_ms()).await);

        assert_eq!(bond.connections.len(), 2);
        assert!(bond.connections.iter().all(|c| c.conn_id != v6_id));
        assert!(!bond.conn_io.contains_key(&v6_id));
        assert!(!bond.reader_handles.contains_key(&v6_id));
        assert_eq!(bond.remotes(), vec![addr(2)]);
        for (idx, conn) in bond.connections.iter().enumerate() {
            assert!(
                bond.conn_io.contains_key(&conn.conn_id),
                "uplink {idx} must have a socket to answer on"
            );
        }
    }

    /// The old receiver may still answer the old socket, and that would pull the
    /// bond back.
    #[tokio::test]
    async fn an_uplink_without_a_new_socket_neither_asks_nor_hears_the_old_receiver() {
        let receiver = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let new = receiver.local_addr().unwrap();
        struct Fails;
        impl crate::net::UplinkBinder for Fails {
            fn bind(&self, _: &socket2::Socket, _: IpAddr) -> anyhow::Result<()> {
                anyhow::bail!("the interface is down")
            }
        }
        let mut bond = Bond::new(addr(1)).await;
        let (packet_tx, _packet_rx) = create_uplink_channel();
        let ids = [bond.connections[0].conn_id, bond.connections[1].conn_id];
        for conn in &bond.connections {
            let socket = bond.conn_io[&conn.conn_id].socket.clone();
            restart_reader_for(conn, socket, &mut bond.reader_handles, &packet_tx);
        }
        bond.conn_io.get_mut(&ids[0]).unwrap().binder = Arc::new(Fails);

        let resolver = StubResolver::new(vec![Some(vec![new])]);
        let mut gate = RehomeGate::with_resolver(true, resolver);
        assert!(run_try_rehome(&mut bond, &mut gate, now_ms()).await);
        for (id, moved) in [(ids[0], false), (ids[1], true)] {
            assert_eq!(bond.reg.is_awaiting_reg3(id), moved);
            assert_eq!(bond.reader_handles.contains_key(&id), moved);
        }
        assert_eq!(bond.remotes(), vec![new]);

        // Every tick registers it again, before it has a new socket.
        send_registration(&bond.connections[0], &bond.conn_io, &mut bond.reg);
        let old_socket = bond.conn_io[&ids[0]].socket.get_ref().local_addr().unwrap();
        let asked_from_old_socket =
            async { while receiver.recv_from(&mut [0; 512]).await.unwrap().1 != old_socket {} };
        tokio::time::timeout(std::time::Duration::from_secs(2), asked_from_old_socket)
            .await
            .expect("it must ask the new receiver");
    }

    #[tokio::test]
    async fn an_answer_no_uplink_can_reach_is_not_a_move() {
        let old = addr(1);
        let mut bond = Bond::new(old).await;
        let resolver = StubResolver::new(vec![Some(vec![v6(6000)])]);
        let mut gate = RehomeGate::with_resolver(true, resolver);

        assert!(!run_try_rehome(&mut bond, &mut gate, now_ms()).await);
        assert_eq!(bond.connections.len(), 2, "the bond must stay whole");
        assert_eq!(bond.remotes(), vec![old], "the bond must stay put");
        assert_eq!(gate.rehome_count(), 0);
    }
}
