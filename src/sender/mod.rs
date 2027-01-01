mod client_dedup;
mod client_pin;
mod connections;
mod housekeeping;
mod no_link_log;
mod packet_handler;
mod rehome;
mod reload;
mod sequence;
mod status;
mod uplink;
mod uplink_recv;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;

use anyhow::{Context, Result, anyhow};
pub(crate) use client_dedup::ClientDedup;
use client_pin::ClientPin;
// Re-export connection management functions for tests
pub use connections::{
    apply_connection_changes, apply_link_weights, create_connections, create_connections_from_ips,
    recover_connection, reload_lookup,
};
// Re-export public items used by tests
pub use housekeeping::GLOBAL_TIMEOUT_MS;
use housekeeping::handle_housekeeping;
use no_link_log::NoLinkLog;
// Re-exported so the ACK/NAK forward dedup tests drive the real receive path.
#[cfg(test)]
pub(crate) use packet_handler::handle_uplink_packet;
// Re-exported for the NAK-attribution conformance tests so they drive the real
// production path rather than a mirrored copy.
#[cfg(test)]
pub(crate) use packet_handler::{
    apply_link_feedback, attribute_nak, choose_link, note_srt_session_start,
    process_connection_events,
};
use packet_handler::{
    drain_packet_queue, flush_all_batches_at, handle_srt_datagram, handle_uplink_packet_at,
};
pub use rehome::{REHOME_MIN_INTERVAL_MS, RehomeGate};
pub use sequence::{SEQ_TRACKING_SIZE, SEQUENCE_TRACKING_MAX_AGE_MS, SequenceTracker};
use smallvec::SmallVec;
use srtla_core::connection::{LINK_WEIGHT_MIN, normalise_link_weights};
use srtla_core::registration::SrtlaRegistrationManager;
use status::log_connection_status;
use tokio::net::UdpSocket;
#[cfg(unix)]
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tokio::time::{self, Duration, Instant};
use tracing::{debug, info, warn};
// `ConnIo` is constructed only by tests (production builds it inside
// `connections::connect_uplink`); re-export it just for the test surface.
#[cfg(any(test, feature = "test-internals"))]
pub use uplink::ConnIo;
pub use uplink::ConnIoMap;
#[cfg(test)]
pub(crate) use uplink::UplinkPacket;
use uplink::{ConnectionId, ReaderHandle, create_uplink_channel, restart_reader_for, sync_readers};
// Re-exported so the handshake-sniffing tests drive the real receive path.
#[cfg(test)]
pub(crate) use uplink_recv::process_uplink_packet;

use crate::config::DynamicConfig;
pub use crate::net::ReceiverResolver;
// Scripted resolver seam for tests that drive the re-home trigger policy.
#[cfg(any(test, feature = "test-internals"))]
pub use crate::net::StubResolver;
use crate::net::{ResolveFuture, resolve_remote_all};
use crate::stats::SharedStats;

pub const HOUSEKEEPING_INTERVAL_MS: u64 = 1000;
const STATUS_LOG_INTERVAL_MS: u64 = 30_000;

/// Run the sender with its uplink IPs read from `ips_file`. On unix, SIGHUP
/// rereads the file and applies the difference without restarting.
///
/// Same as [`run_sender_with_uplink_reload`] without an uplink channel.
#[allow(clippy::too_many_arguments)]
pub async fn run_sender_with_config(
    local_srt_port: u16,
    listen_addr: IpAddr,
    receiver_host: &str,
    receiver_port: u16,
    ips_file: &str,
    config: DynamicConfig,
    shared_stats: SharedStats,
    critical_window: srtla_core::priority::CriticalWindow,
    subscription_hub: crate::subscriptions::SubscriptionHub,
    binder: std::sync::Arc<dyn crate::net::UplinkBinder>,
) -> Result<()> {
    run_sender_with_uplink_reload(
        local_srt_port,
        listen_addr,
        receiver_host,
        receiver_port,
        ips_file,
        config,
        shared_stats,
        critical_window,
        subscription_hub,
        binder,
        None::<watch::Receiver<Vec<IpAddr>>>,
    )
    .await
}

/// An uplink list a host can send over the in-process reload channel.
///
/// A plain `Vec<IpAddr>` gives every uplink weight 1. A `Vec<(IpAddr, u8)>`
/// carries an operator link weight per uplink (1 to 10, like the second field
/// of an ips file line), normalised the same way. A `Vec<Uplink>` can also name
/// each uplink.
pub trait UplinkList: Clone + Send + Sync + 'static {
    /// The addresses and their weights, in the same order.
    fn weighted(&self) -> (SmallVec<IpAddr, 4>, SmallVec<u8, 4>);

    /// The name of each uplink, in the same order as [`Self::weighted`]; empty
    /// when none is named. See [`Uplink::name`].
    fn names(&self) -> SmallVec<Option<String>, 4> {
        SmallVec::new()
    }
}

/// One uplink of a host's list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Uplink {
    /// The source address the uplink's socket binds.
    pub ip: IpAddr,
    /// Operator link weight, 1 to 10, normalised like an ips file's.
    pub weight: u8,
    /// A stable name for the uplink (an interface, a modem slot), or `None` to
    /// know it by its IP. A named uplink keeps its identity when its IP changes:
    /// a reload rebinds it in place instead of replacing it. Two named uplinks
    /// may share an IP if the binder steers them apart
    /// ([`crate::net::UplinkBinder::bind_named`]). The name is part of the
    /// uplink's label, so it shows in logs and stats.
    pub name: Option<String>,
}

impl UplinkList for Vec<Uplink> {
    fn weighted(&self) -> (SmallVec<IpAddr, 4>, SmallVec<u8, 4>) {
        let ips = self.iter().map(|uplink| uplink.ip).collect();
        let mut weights: SmallVec<u8, 4> = self.iter().map(|uplink| uplink.weight).collect();
        normalise_link_weights(&mut weights);
        (ips, weights)
    }

    fn names(&self) -> SmallVec<Option<String>, 4> {
        self.iter().map(|uplink| uplink.name.clone()).collect()
    }
}

/// An uplink list as the event loop holds it: addresses, weights and names in
/// the same order (no names: an empty list).
type UplinkSet = (
    SmallVec<IpAddr, 4>,
    SmallVec<u8, 4>,
    SmallVec<Option<String>, 4>,
);

fn uplink_set<U: UplinkList>(list: &U) -> UplinkSet {
    let (ips, weights) = list.weighted();
    (ips, weights, list.names())
}

impl UplinkList for Vec<IpAddr> {
    fn weighted(&self) -> (SmallVec<IpAddr, 4>, SmallVec<u8, 4>) {
        (
            self.iter().copied().collect(),
            std::iter::repeat_n(LINK_WEIGHT_MIN, self.len()).collect(),
        )
    }
}

impl UplinkList for Vec<(IpAddr, u8)> {
    fn weighted(&self) -> (SmallVec<IpAddr, 4>, SmallVec<u8, 4>) {
        let ips = self.iter().map(|(ip, _)| *ip).collect();
        let mut weights: SmallVec<u8, 4> = self.iter().map(|(_, weight)| *weight).collect();
        normalise_link_weights(&mut weights);
        (ips, weights)
    }
}

/// Run the sender, taking live uplink changes from `uplinks` as well as from
/// SIGHUP.
///
/// This is the entry point for a host that runs the sender inside its own
/// process (a mobile or desktop app), where a signal would reach the whole app
/// and a file is awkward. It works the same on every platform.
///
/// - At startup, a non-empty list already in the channel is the initial uplink
///   set and `ips_file` is not read. An empty list falls back to `ips_file`.
/// - Each later value sent on the channel replaces the uplink set in place,
///   like a SIGHUP reload: new IPs get an uplink, missing ones are torn down,
///   and the ones that stay keep their sockets. The SRTLA group and the SRT
///   session survive. Weights come with the list (see [`UplinkList`]); a
///   reload may change only the weights.
/// - An empty list is refused and the current uplinks stay, like an ips file
///   without a valid IP.
/// - Dropping the [`watch::Sender`] stops the live updates; the sender keeps
///   running on the uplinks it has.
#[allow(clippy::too_many_arguments)]
pub async fn run_sender_with_uplink_reload<U: UplinkList>(
    local_srt_port: u16,
    listen_addr: IpAddr,
    receiver_host: &str,
    receiver_port: u16,
    ips_file: &str,
    config: DynamicConfig,
    shared_stats: SharedStats,
    critical_window: srtla_core::priority::CriticalWindow,
    subscription_hub: crate::subscriptions::SubscriptionHub,
    binder: std::sync::Arc<dyn crate::net::UplinkBinder>,
    mut uplinks: Option<watch::Receiver<U>>,
) -> Result<()> {
    info!(
        "starting srtla_send: local_srt_port={}, receiver={}:{}, ips_file={}, mode={}",
        local_srt_port,
        receiver_host,
        receiver_port,
        ips_file,
        config.mode()
    );
    // A SIGHUP kills a process that has no handler for it, and whoever started
    // this one may reload the IP list before the uplinks are up. The stream keeps
    // the signal until the event loop reads it.
    #[cfg(unix)]
    let mut sighup = signal(SignalKind::hangup())?;

    // Bind the local SRT listener FIRST, ahead of reading the ips file and
    // dialing any uplink. An encoder is typically pointed at this port the
    // moment the process is spawned, with no readiness handshake, so every
    // await before the bind is a window where that connect finds a closed port.
    // Uplink setup is the worst offender: it resolves the receiver hostname once
    // and then dials each bonded link, so with a hostname receiver the window
    // spans an uncached DNS lookup. Binding a UDP port needs nothing from the
    // uplinks, so it belongs up here.
    //
    // It also removes a rare startup failure: an uplink's ephemeral source port
    // landing on `local_srt_port` used to make this wildcard bind fail with
    // AddrInUse.
    let listen = SocketAddr::new(listen_addr, local_srt_port);
    let local_listener = UdpSocket::bind(listen)
        .await
        .context("bind local SRT UDP listener")?;
    info!("listening for SRT on {listen}");
    if listen_addr.is_unspecified() {
        info!(
            "the SRT listener accepts any interface; only the client pin guards it (use \
             --listen-addr 127.0.0.1 for an encoder on this device)"
        );
    }

    let from_channel = uplinks
        .as_mut()
        .map(|rx| uplink_set(&*rx.borrow_and_update()))
        .filter(|(ips, ..)| !ips.is_empty());
    let (ips, weights, names) = match from_channel {
        Some(set) => set,
        None => {
            let (ips, weights) = read_weighted_ip_list(ips_file)?;
            (ips, weights, SmallVec::new())
        }
    };
    debug!(
        "uplink IPs loaded: {}",
        describe_uplinks(&ips, &weights, &names)
    );
    if ips.is_empty() {
        return Err(anyhow!("no IPs in list: {}", ips_file));
    }

    // Shell-owned I/O half of every connection, keyed by conn_id (never by
    // index — so no lockstep with the connections vec through add/remove).
    let mut conn_io: ConnIoMap = std::collections::HashMap::new();
    // One answer for the whole bond, so every uplink in a family dials the same
    // receiver instance.
    let answers = resolve_remote_all(receiver_host, receiver_port)
        .await
        .with_context(|| format!("resolve receiver {receiver_host}"))?;
    let mut connections = create_connections(
        &ips,
        &weights,
        &names,
        &answers,
        receiver_host,
        receiver_port,
        &binder,
        &mut conn_io,
    );
    if connections.is_empty() {
        return Err(anyhow!("no uplinks available"));
    }

    let mut reg = SrtlaRegistrationManager::new();

    let (packet_tx, mut packet_rx) = create_uplink_channel();
    let mut reader_handles: HashMap<ConnectionId, ReaderHandle> = HashMap::new();
    sync_readers(&connections, &conn_io, &mut reader_handles, &packet_tx);

    let mut local_recv_buf = crate::net::RecvMmsgBuffer::new();
    let mut housekeeping_timer = time::interval_at(
        Instant::now() + Duration::from_millis(HOUSEKEEPING_INTERVAL_MS),
        Duration::from_millis(HOUSEKEEPING_INTERVAL_MS),
    );
    housekeeping_timer.set_missed_tick_behavior(time::MissedTickBehavior::Delay);

    // Batch flush timer (15ms interval like Moblin), armed only while at least
    // one connection has queued packets or pending NAKs.
    const BATCH_FLUSH_INTERVAL_MS: u64 = 15;
    let batch_flush_sleep = time::sleep(Duration::from_millis(BATCH_FLUSH_INTERVAL_MS));
    tokio::pin!(batch_flush_sleep);
    let mut batch_flush_armed = false;

    let mut status_elapsed_ms: u64 = 0;
    let mut client_pin = ClientPin::new();
    let mut last_session_isn: Option<u32> = None;
    let mut no_link_log = NoLinkLog::default();
    // Zero-allocation ring buffer for sequence tracking
    let mut seq_tracker = SequenceTracker::new();
    let mut client_dedup = ClientDedup::new();
    let mut last_selected_idx: Option<usize> = None;
    let mut all_failed_at: Option<u64> = None;
    // Whole-bond re-home: only ever consulted once every uplink has been down
    // past the all-failed window, and only then to follow the receiver hostname
    // to a genuinely new address. `--no-rehome` turns it off entirely.
    let mut rehome = RehomeGate::new(config.rehome_on_failure());
    // Weak-link classifier. Its per-link `weak` verdict is consumed by
    // Enhanced selection as an admission gate.
    let mut weak_link_filter = srtla_core::selection::classifier::WeakLinkFilter::new();
    // Per-link CC controller. `loss_degraded` feeds the loss gate;
    // `cc_target_bps` is reported in the stats.
    let mut link_cc_controller = srtla_core::selection::link_cc::LinkCcController::new();

    // An IP list that waits for its receiver lookup. The lookup runs beside the
    // event loop, because one that hangs would stop the stream.
    let mut pending_reload: Option<(UplinkSet, ResolveFuture)> = None;

    // SIGTERM/SIGINT drive a graceful `Ok(())` return so the process exits 0
    // under a supervisor instead of dying to the default signal action.
    #[cfg(unix)]
    let mut sigterm = signal(SignalKind::terminate())?;
    #[cfg(unix)]
    let mut sigint = signal(SignalKind::interrupt())?;

    // Main loop - run housekeeping frequently like C version
    // Run housekeeping once before entering the main event loop so we start in a clean state.
    {
        if let Err(err) = handle_housekeeping(
            &mut connections,
            &mut conn_io,
            &mut reg,
            &mut seq_tracker,
            receiver_host,
            &config.snapshot(),
            srtla_core::utils::now_ms(),
            &mut all_failed_at,
            &mut reader_handles,
            &packet_tx,
            &mut rehome,
        )
        .await
        {
            warn!("initial housekeeping failed: {err}");
        }
    }

    // Use a macro to avoid duplicating the event loop for Unix/non-Unix.
    // The only difference is the signal handling on Unix.
    macro_rules! event_loop {
        ($($sighup_branch:tt)*) => {
            loop {
                let needs_batch_timer = connections.iter().any(|c| c.needs_flush_timer());
                if needs_batch_timer && !batch_flush_armed {
                    batch_flush_sleep
                        .as_mut()
                        .reset(Instant::now() + Duration::from_millis(BATCH_FLUSH_INTERVAL_MS));
                    batch_flush_armed = true;
                } else if !needs_batch_timer && batch_flush_armed {
                    batch_flush_armed = false;
                }

                tokio::select! {
                    res = crate::net::recv_udp_batch(&local_listener, &mut local_recv_buf) => {
                        match res {
                            Ok(count) if count > 0 => {
                                let config_snap = config.snapshot();
                                for (src, pkt) in local_recv_buf.iter() {
                                    let Some(src) = src else {
                                        continue;
                                    };
                                    let packet_time_ms = srtla_core::utils::now_ms();
                                    handle_srt_datagram(
                                        pkt,
                                        src,
                                        &mut connections,
                                        &conn_io,
                                        &mut last_selected_idx,
                                        &mut seq_tracker,
                                        &mut client_pin,
                                        &mut no_link_log,
                                        &mut last_session_isn,
                                        reg.has_connected,
                                        &config_snap,
                                        &critical_window,
                                        packet_time_ms,
                                    );
                                }
                                drain_packet_queue(
                                    &mut packet_rx,
                                    &mut connections,
                                    &conn_io,
                                    &mut reg,
                                    &mut client_dedup,
                                    client_pin.addr(),
                                    &local_listener,
                                    &seq_tracker,
                                    &config_snap,
                                    &config,
                                );
                            }
                            Ok(_) => {}
                            Err(e) => warn!("error reading local SRT: {}", e),
                        }
                    }
                    packet = packet_rx.recv() => {
                        let config_snap = config.snapshot();
                        if let Some(packet) = packet {
                            let now_ms = srtla_core::utils::now_ms();
                            handle_uplink_packet_at(
                                packet,
                                &mut connections,
                                &conn_io,
                                &mut reg,
                                &mut client_dedup,
                                client_pin.addr(),
                                &local_listener,
                                &seq_tracker,
                                &config_snap,
                                &config,
                                now_ms,
                            );
                            drain_packet_queue(
                                &mut packet_rx,
                                &mut connections,
                                &conn_io,
                                &mut reg,
                                &mut client_dedup,
                                client_pin.addr(),
                                &local_listener,
                                &seq_tracker,
                                &config_snap,
                                &config,
                            );
                        } else {
                            return Ok(());
                        }
                    }
                    _ = housekeeping_timer.tick() => {
                        let tick_now_ms = srtla_core::utils::now_ms();
                        if let Err(err) = handle_housekeeping(
                            &mut connections,
                            &mut conn_io,
                            &mut reg,
                            &mut seq_tracker,
                            receiver_host,
                            &config.snapshot(),
                            tick_now_ms,
                            &mut all_failed_at,
                            &mut reader_handles,
                            &packet_tx,
                            &mut rehome,
                        ).await {
                            warn!("housekeeping failed: {err}");
                        }

                        // Run the weak-link classifier and per-link CC
                        // controller, stamp results onto each connection
                        // for selection to consume, and surface via stats.
                        let housekeeping_snap = config.snapshot();
                        let classification = weak_link_filter
                            .classify(
                                &connections,
                                housekeeping_snap.negotiated_latency_ms,
                                tick_now_ms,
                            );
                        let link_cc_snapshots = link_cc_controller
                            .tick_all(&connections, tick_now_ms);
                        for conn in connections.iter_mut() {
                            let entry = classification
                                .per_link
                                .iter()
                                .find(|e| e.conn_id == conn.conn_id);
                            let cc_snap = link_cc_snapshots.get(&conn.conn_id);
                            conn.apply_tick_signals(srtla_core::connection::TickSignals {
                                weak: entry.map(|e| e.weak).unwrap_or(false),
                                weak_for_delay: entry.is_some_and(|e| e.reason.is_delay()),
                                cc_backing_off: cc_snap
                                    .is_some_and(|s| s.state == srtla_core::selection::link_cc::CcState::BackingOff),
                                cc_target_bps: cc_snap.map(|s| s.target_bps).unwrap_or(0),
                                loss_degraded: cc_snap.map(|s| s.loss_degraded).unwrap_or(false),
                            });
                        }
                        // Empty, and so free, unless the host names its uplinks.
                        let link_names: HashMap<ConnectionId, String> = conn_io
                            .iter()
                            .filter_map(|(id, io)| Some((*id, io.name.clone()?)))
                            .collect();
                        shared_stats.update(
                            &connections,
                            &housekeeping_snap,
                            Some(&classification),
                            Some(&link_cc_snapshots),
                            Some(&link_names),
                        );

                        // Fan the fresh snapshot out to any `stats` subscribers
                        // on the async control socket; skip snapshot cloning
                        // and JSON serialization when nobody is subscribed.
                        if subscription_hub.has_subscribers() {
                            let snap = shared_stats.get();
                            subscription_hub.publish_serialize("stats", &snap).await;
                        }

                        status_elapsed_ms = status_elapsed_ms.saturating_add(HOUSEKEEPING_INTERVAL_MS);
                        if status_elapsed_ms >= STATUS_LOG_INTERVAL_MS {
                            log_connection_status(&connections, &conn_io, last_selected_idx, &config);
                            status_elapsed_ms = status_elapsed_ms.saturating_sub(STATUS_LOG_INTERVAL_MS);
                        }

                        sync_readers(&connections, &conn_io, &mut reader_handles, &packet_tx);
                        let config_snap = config.snapshot();
                        drain_packet_queue(
                            &mut packet_rx,
                            &mut connections,
                            &conn_io,
                            &mut reg,
                            &mut client_dedup,
                            client_pin.addr(),
                            &local_listener,
                            &seq_tracker,
                            &config_snap,
                            &config,
                        );
                    }
                    $($sighup_branch)*
                    update = next_uplink_list(&mut uplinks) => {
                        let Some(set) = update else {
                            info!("uplink channel closed; keeping current uplinks");
                            continue;
                        };
                        if set.0.is_empty() {
                            warn!("refusing empty uplink list; keeping current connections");
                            continue;
                        }
                        info!("received uplink list with {} IPs", set.0.len());
                        let lookup = reload_lookup(
                            &connections,
                            &conn_io,
                            &set.0,
                            receiver_host,
                            receiver_port,
                            &crate::net::DnsResolver,
                        );
                        // A newer list replaces one that still waits.
                        pending_reload = Some((set, lookup));
                    }
                    fresh = async { pending_reload.as_mut().unwrap().1.as_mut().await },
                        if pending_reload.is_some() =>
                    {
                        let ((ips, weights, names), _) = pending_reload.take().unwrap();
                        info!(
                            "applying uplink IPs: {}",
                            describe_uplinks(&ips, &weights, &names)
                        );
                        let rebound = apply_connection_changes(
                            &mut connections,
                            &mut conn_io,
                            &ips,
                            &weights,
                            &names,
                            receiver_host,
                            receiver_port,
                            &mut last_selected_idx,
                            &mut seq_tracker,
                            &binder,
                            &fresh.unwrap_or_default(),
                            &mut reg,
                        );
                        info!("connection changes applied successfully");
                        sync_readers(&connections, &conn_io, &mut reader_handles, &packet_tx);
                        // A rebound uplink kept its conn_id but has a new socket.
                        for conn in connections.iter().filter(|c| rebound.contains(&c.conn_id)) {
                            if let Some(io) = conn_io.get(&conn.conn_id) {
                                restart_reader_for(conn, io.socket.clone(), &mut reader_handles, &packet_tx);
                            }
                        }
                    }
                    _ = &mut batch_flush_sleep, if batch_flush_armed => {
                        batch_flush_armed = false;
                        let now = srtla_core::utils::now_ms();
                        flush_all_batches_at(&mut connections, &conn_io, &mut seq_tracker, now);
                        for c in connections.iter_mut() {
                            c.expire_pending_naks(now);
                        }
                    }
                }
            }
        };
    }

    #[cfg(unix)]
    event_loop! {
        _ = sighup.recv() => {
            info!("received SIGHUP - evaluating uplink IP reload from {}", ips_file);
            // Guard against a reload that resolves to zero usable IPs (missing,
            // empty, or all-garbage file): refuse it and keep the current links
            // up rather than applying an empty list, which would tear down every
            // connection in apply_connection_changes. Mirrors the C sender.
            match reload::analyze_ip_reload(ips_file) {
                reload::IpReload::Apply { ips, weights, first_invalid_line } => {
                    if let Some(line) = first_invalid_line {
                        warn!(
                            "ips file has an invalid entry starting at line {line}; applying valid IPs only"
                        );
                    }
                    let lookup = reload_lookup(
                        &connections,
                        &conn_io,
                        &ips,
                        receiver_host,
                        receiver_port,
                        &crate::net::DnsResolver,
                    );
                    // A newer list replaces one that still waits. An ips file
                    // names no uplink.
                    pending_reload = Some(((ips, weights, SmallVec::new()), lookup));
                }
                reload::IpReload::Refuse(reason) => {
                    warn!(
                        "refusing SIGHUP reload ({reason:?}); keeping current connections"
                    );
                }
            }
        }
        _ = sigterm.recv() => {
            info!("received SIGTERM - shutting down");
            return Ok(());
        }
        _ = sigint.recv() => {
            info!("received SIGINT - shutting down");
            return Ok(());
        }
    }

    #[cfg(not(unix))]
    event_loop! {}
}

/// The next uplink list from the host. `None` once the host drops its end of
/// the channel, after which this future never resolves again; without a channel
/// it never resolves at all.
async fn next_uplink_list<U: UplinkList>(
    uplinks: &mut Option<watch::Receiver<U>>,
) -> Option<UplinkSet> {
    let Some(rx) = uplinks.as_mut() else {
        return std::future::pending().await;
    };
    match rx.changed().await {
        Ok(()) => Some(uplink_set(&*rx.borrow_and_update())),
        Err(_) => {
            *uplinks = None;
            None
        }
    }
}

pub fn read_ip_list(path: &str) -> Result<SmallVec<IpAddr, 4>> {
    Ok(read_weighted_ip_list(path)?.0)
}

/// An uplink list for a log line, e.g. `192.168.0.15 (weight 10), 192.168.0.2
/// (weight 1)`; a named uplink is `wwan0 10.0.0.2 (weight 1)`.
fn describe_uplinks(ips: &[IpAddr], weights: &[u8], names: &[Option<String>]) -> String {
    ips.iter()
        .enumerate()
        .map(|(i, ip)| {
            let weight = weights
                .get(i)
                .copied()
                .unwrap_or(srtla_core::connection::LINK_WEIGHT_MIN);
            match names.get(i).and_then(|name| name.as_deref()) {
                Some(name) => format!("{name} {ip} (weight {weight})"),
                None => format!("{ip} (weight {weight})"),
            }
        })
        .collect::<SmallVec<_, 4>>()
        .join(", ")
}

/// [`read_ip_list`] plus the normalised operator weight of each IP (same
/// order). An unweighted file yields all 1s.
pub fn read_weighted_ip_list(path: &str) -> Result<(SmallVec<IpAddr, 4>, SmallVec<u8, 4>)> {
    let text = std::fs::read_to_string(Path::new(path)).context("read IPs file")?;
    // Shares the SIGHUP reload guard's parser so startup and reload agree on what
    // counts as a valid IP. At startup an empty or all-invalid file is tolerated
    // (returns an empty list); the zero-valid-IP refusal only matters on reload,
    // where dropping every live link would be worse than ignoring a bad edit.
    match reload::analyze_ip_reload_text(&text) {
        reload::IpReload::Apply {
            ips,
            weights,
            first_invalid_line,
        } => {
            if let Some(line) = first_invalid_line {
                warn!("ips file has an invalid entry starting at line {line}; skipping it");
            }
            Ok((ips, weights))
        }
        reload::IpReload::Refuse(_) => Ok((SmallVec::new(), SmallVec::new())),
    }
}
