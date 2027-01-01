use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;
use smallvec::SmallVec;
use srtla_core::connection::SrtlaConnection;
use srtla_core::registration::SrtlaRegistrationManager;
use srtla_core::utils::now_ms;
use tracing::{debug, info, warn};

use super::sequence::SequenceTracker;
use super::uplink::{ConnIo, ConnIoMap};
use crate::net::{
    BatchUdpSocket, ReceiverResolver, ResolveFuture, UplinkBinder, create_uplink_socket,
    resolve_remote_all, select_remote_for_source,
};

/// Send what this uplink needs to get registered, if anything.
pub fn send_registration(
    conn: &SrtlaConnection,
    conn_io: &ConnIoMap,
    reg: &mut SrtlaRegistrationManager,
) {
    let Some(pkt) = reg.packet_for(conn.conn_id) else {
        return;
    };
    if let Some(io) = conn_io.get(&conn.conn_id)
        && let Err(e) = io.socket.send(&pkt, io.remote)
    {
        debug!("{}: failed to send a registration: {e}", conn.label);
        reg.send_failed(conn.conn_id);
    }
}

/// Tell the handshake how many registered uplinks the receiver answers.
pub(super) fn count_answered(
    connections: &[SrtlaConnection],
    reg: &mut SrtlaRegistrationManager,
    now: u64,
) {
    reg.set_active_connections(connections.iter().filter(|c| c.is_answered(now)).count());
}

/// Look up the receiver for a reload to `new_ips`, if it needs that.
///
/// An added uplink joins the bond at the address the bond already uses in its
/// family, because registration ties the bond to one receiver instance. Only a
/// family the bond has no address in costs a lookup, at most one per reload.
pub fn reload_lookup(
    connections: &[SrtlaConnection],
    conn_io: &ConnIoMap,
    new_ips: &[IpAddr],
    receiver_host: &str,
    receiver_port: u16,
    resolver: &dyn ReceiverResolver,
) -> ResolveFuture {
    let pinned = pinned_remotes(connections, conn_io);
    if new_ips
        .iter()
        .all(|ip| select_remote_for_source(&pinned, *ip).is_ok())
    {
        return Box::pin(std::future::ready(None));
    }
    resolver.resolve(receiver_host.to_string(), receiver_port)
}

/// Apply a reloaded uplink list. `fresh` is the answer to [`reload_lookup`]. It
/// counts only for a family that no uplink has an address in.
///
/// `new_names` runs parallel to `new_ips` (empty: no uplink is named). Uplinks
/// are matched by their [`UplinkKey`], so a named uplink whose IP changed stays
/// and is rebound in place: same `conn_id`, weight and label, a new socket on the
/// new IP. Returns the ids of those links; the caller restarts their readers.
///
/// If none of the listed IPs can carry an uplink, the current ones stay, like
/// for a list without a valid IP.
#[allow(clippy::too_many_arguments)]
pub fn apply_connection_changes(
    connections: &mut SmallVec<SrtlaConnection, 4>,
    conn_io: &mut ConnIoMap,
    new_ips: &[IpAddr],
    new_weights: &[u8],
    new_names: &[Option<String>],
    receiver_host: &str,
    receiver_port: u16,
    last_selected_idx: &mut Option<usize>,
    seq_tracker: &mut SequenceTracker,
    binder: &Arc<dyn UplinkBinder>,
    fresh: &[SocketAddr],
    reg: &mut SrtlaRegistrationManager,
) -> SmallVec<u64, 4> {
    let keys = uplink_keys(new_ips, new_names);
    // Taken before the I/O map changes; a link keeps its key for the reload.
    let current: SmallVec<(u64, UplinkKey), 4> = connections
        .iter()
        .map(|c| (c.conn_id, conn_key(c, conn_io)))
        .collect();
    let key_of = |conn: &SrtlaConnection| {
        current
            .iter()
            .find(|(id, _)| *id == conn.conn_id)
            .map(|(_, key)| key.clone())
            .unwrap_or(UplinkKey::Ip(conn.local_ip))
    };
    let mut answers = pinned_remotes(connections, conn_io);
    let pinned = answers.len();
    for addr in fresh {
        if select_remote_for_source(&answers[..pinned], addr.ip()).is_err() {
            answers.push(*addr);
        }
    }

    // The first entry with a key is the one that counts, like the first entry
    // with an IP before uplinks had names.
    let added_idx: SmallVec<usize, 4> = (0..keys.len())
        .filter(|&i| keys.iter().position(|k| *k == keys[i]) == Some(i))
        .filter(|&i| !current.iter().any(|(_, key)| *key == keys[i]))
        .collect();
    let added_ips: SmallVec<IpAddr, 4> = added_idx.iter().map(|&i| new_ips[i]).collect();
    let added_weights: SmallVec<u8, 4> = added_idx
        .iter()
        .map(|&i| weight_for_key(&keys, new_weights, &keys[i]))
        .collect();
    let added_names: SmallVec<Option<String>, 4> = added_idx
        .iter()
        .map(|&i| name_at(new_names, i).map(str::to_owned))
        .collect();
    let mut added = create_connections(
        &added_ips,
        &added_weights,
        &added_names,
        &answers,
        receiver_host,
        receiver_port,
        binder,
        conn_io,
    );

    let (kept, removed): (SmallVec<_, 4>, SmallVec<_, 4>) = connections
        .drain(..)
        .partition(|c| keys.contains(&key_of(c)));
    *connections = kept;
    if connections.is_empty() && added.is_empty() {
        warn!("none of the reloaded IPs can carry an uplink; keeping the current ones");
        *connections = removed;
        return SmallVec::new();
    }

    if !removed.is_empty() {
        info!("removed {} stale connections", removed.len());
        *last_selected_idx = None;
        // Keyed by the stable conn_id, so this does not depend on positions.
        let removed_ids: SmallVec<u64, 4> = removed.iter().map(|c| c.conn_id).collect();
        reg.forget_connections(&removed_ids);
        for conn_id in removed_ids {
            seq_tracker.remove_connection(conn_id);
            conn_io.remove(&conn_id);
        }
    }

    // Weight changes on the links that stay (a reload may only re-weight).
    reweight(connections, |c| {
        weight_for_key(&keys, new_weights, &key_of(c))
    });
    let rebound = rebind_moved(connections, conn_io, new_ips, &keys, &answers, seq_tracker);

    for conn in added
        .iter()
        .chain(connections.iter().filter(|c| rebound.contains(&c.conn_id)))
    {
        send_registration(conn, conn_io, reg);
    }
    if added.len() < added_ips.len() {
        warn!("added {} of {} new uplinks", added.len(), added_ips.len());
    }
    connections.append(&mut added);
    rebound
}

/// Move every kept uplink whose IP changed onto a new socket on its new IP
/// (only a named uplink can: an unnamed one is its IP). Its `conn_id`, weight
/// and label stay; the protocol state resets as in any socket rebuild, because
/// the path changed. Returns the ids of the links that got a new socket.
fn rebind_moved(
    connections: &mut [SrtlaConnection],
    conn_io: &mut ConnIoMap,
    new_ips: &[IpAddr],
    keys: &[UplinkKey],
    answers: &[SocketAddr],
    seq_tracker: &mut SequenceTracker,
) -> SmallVec<u64, 4> {
    let mut rebound = SmallVec::new();
    let now = now_ms();
    for conn in connections.iter_mut() {
        let key = conn_key(conn, conn_io);
        let Some(ip) = keys.iter().position(|k| *k == key).map(|i| new_ips[i]) else {
            continue;
        };
        if ip == conn.local_ip {
            continue;
        }
        let Some(io) = conn_io.get_mut(&conn.conn_id) else {
            continue;
        };
        // A move to the other family dials the bond's address in that family,
        // the same one an uplink added in that family would get. Without one
        // the link stays as it is, so the next reload can still make the move.
        let remote = match select_remote_for_source(answers, ip) {
            Ok(remote) => remote,
            Err(e) => {
                warn!("{}: cannot move to {ip} yet: {e}", conn.label);
                continue;
            }
        };
        info!(
            "uplink {} moves from {} to {}",
            conn.label, conn.local_ip, ip
        );
        conn.move_to(ip, now);
        io.remote = remote;
        match rebuild_uplink_socket(conn, io, seq_tracker, now) {
            Ok(()) => rebound.push(conn.conn_id),
            Err(e) => {
                // Housekeeping retries the rebuild on the new IP on timeout.
                warn!("{}: no socket on {ip} yet: {e}", conn.label);
                recover_connection(conn, seq_tracker);
            }
        }
    }
    rebound
}

/// What identifies an uplink across reloads: its name if the host gave it one,
/// otherwise its IP. Kept apart from the label, which only shows it, so a name
/// that reads like an IP is still not that IP's unnamed uplink.
#[derive(Debug, Clone, PartialEq, Eq)]
enum UplinkKey {
    Named(String),
    Ip(IpAddr),
}

/// The [`UplinkKey`] of every entry of a list (`names` parallel to `ips`).
fn uplink_keys(ips: &[IpAddr], names: &[Option<String>]) -> SmallVec<UplinkKey, 4> {
    ips.iter()
        .enumerate()
        .map(|(i, ip)| match name_at(names, i) {
            Some(name) => UplinkKey::Named(name.to_owned()),
            None => UplinkKey::Ip(*ip),
        })
        .collect()
}

/// The [`UplinkKey`] of a live uplink: the name its I/O half carries, else its IP.
fn conn_key(conn: &SrtlaConnection, conn_io: &ConnIoMap) -> UplinkKey {
    match conn_io.get(&conn.conn_id).and_then(|io| io.name.as_deref()) {
        Some(name) => UplinkKey::Named(name.to_owned()),
        None => UplinkKey::Ip(conn.local_ip),
    }
}

/// How an uplink shows in logs and stats: by its name if it has one, otherwise
/// by its IP. Identity is its [`UplinkKey`].
fn uplink_label(receiver_host: &str, receiver_port: u16, ip: IpAddr, name: Option<&str>) -> String {
    match name {
        Some(name) => format!("{receiver_host}:{receiver_port} via {name}"),
        None => format!("{receiver_host}:{receiver_port} via {ip}"),
    }
}

/// The name of entry `i` of a list; `None` past the end (an empty `names` list
/// means no uplink is named).
fn name_at(names: &[Option<String>], i: usize) -> Option<&str> {
    names.get(i).and_then(|name| name.as_deref())
}

/// Operator weight for the uplink with `key` from the parallel `keys`/`weights`
/// lists (first match wins); 1 when the lists carry no weight for it.
/// [`weight_for`] by key instead of IP.
fn weight_for_key(keys: &[UplinkKey], weights: &[u8], key: &UplinkKey) -> u8 {
    keys.iter()
        .position(|candidate| candidate == key)
        .and_then(|i| weights.get(i).copied())
        .unwrap_or(srtla_core::connection::LINK_WEIGHT_MIN)
}

/// Operator weight for `ip` from the parallel `ips`/`weights` lists (first
/// match wins); 1 when the list carries no weight for it.
pub fn weight_for(ips: &[IpAddr], weights: &[u8], ip: IpAddr) -> u8 {
    ips.iter()
        .position(|candidate| *candidate == ip)
        .and_then(|i| weights.get(i).copied())
        .unwrap_or(srtla_core::connection::LINK_WEIGHT_MIN)
}

/// Set every existing connection's operator weight from the parallel
/// `ips`/`weights` lists, logging each change. A link the lists do not name
/// goes back to 1.
pub fn apply_link_weights(connections: &mut [SrtlaConnection], ips: &[IpAddr], weights: &[u8]) {
    reweight(connections, |c| weight_for(ips, weights, c.local_ip));
}

/// Set every connection's operator weight to `weight_of` it, logging each change.
fn reweight(connections: &mut [SrtlaConnection], weight_of: impl Fn(&SrtlaConnection) -> u8) {
    for conn in connections.iter_mut() {
        let weight = weight_of(conn);
        if let Some(prev) = conn.set_link_weight(weight) {
            info!(
                "uplink {} weight {} -> {}",
                conn.label, prev, conn.link_weight
            );
        }
    }
}

pub fn create_connections_from_ips(
    ips: &[IpAddr],
    weights: &[u8],
    answers: &[SocketAddr],
    receiver_host: &str,
    receiver_port: u16,
    binder: &Arc<dyn UplinkBinder>,
    conn_io: &mut ConnIoMap,
) -> SmallVec<SrtlaConnection, 4> {
    create_connections(
        ips,
        weights,
        &[],
        answers,
        receiver_host,
        receiver_port,
        binder,
        conn_io,
    )
}

/// [`create_connections_from_ips`] for a list whose uplinks may be named
/// (`names` parallel to `ips`; empty: none is).
#[allow(clippy::too_many_arguments)]
pub fn create_connections(
    ips: &[IpAddr],
    weights: &[u8],
    names: &[Option<String>],
    answers: &[SocketAddr],
    receiver_host: &str,
    receiver_port: u16,
    binder: &Arc<dyn UplinkBinder>,
    conn_io: &mut ConnIoMap,
) -> SmallVec<SrtlaConnection, 4> {
    let keys = uplink_keys(ips, names);
    let mut connections = SmallVec::new();
    for (i, ip) in ips.iter().enumerate() {
        let name = name_at(names, i);
        let dialed = match select_remote_for_source(answers, *ip) {
            Ok(remote) => connect_uplink(*ip, name, remote, receiver_host, receiver_port, binder),
            Err(e) => Err(e),
        };
        match dialed {
            Ok((mut conn, io)) => {
                conn.set_link_weight(weight_for_key(&keys, weights, &keys[i]));
                info!("added uplink {} (weight {})", conn.label, conn.link_weight);
                conn_io.insert(conn.conn_id, io);
                connections.push(conn);
            }
            Err(e) => warn!(
                "failed to add uplink {} -> {}:{}: {}",
                ip, receiver_host, receiver_port, e
            ),
        }
    }
    connections
}

/// Open a UDP socket bound to `ip`, steered onto its egress by `binder`, and
/// pair it with a fresh socket-free [`SrtlaConnection`]. The connection and its
/// [`ConnIo`] share a `conn_id` so the shell can key the I/O map by it.
fn connect_uplink(
    ip: IpAddr,
    name: Option<&str>,
    remote: SocketAddr,
    receiver_host: &str,
    receiver_port: u16,
    binder: &Arc<dyn UplinkBinder>,
) -> Result<(SrtlaConnection, ConnIo)> {
    use rand::RngCore;

    let sock = create_uplink_socket(ip)?;
    binder.bind_named(&sock, ip, name)?;
    sock.set_nonblocking(true)?;
    let socket = Arc::new(BatchUdpSocket::new(sock)?);

    let conn_id = rand::rng().next_u64();
    let label = uplink_label(receiver_host, receiver_port, ip, name);
    let conn = SrtlaConnection::new_registering(conn_id, label, ip, now_ms());
    let io = ConnIo {
        socket,
        binder: binder.clone(),
        remote,
        name: name.map(str::to_owned),
    };
    Ok((conn, io))
}

/// Put a link into recovery and drop the sequence ownership it can no longer
/// answer for.
///
/// [`SrtlaConnection::mark_for_recovery`] is a pure method: it clears the link's
/// own `packet_log`, but it cannot reach the shell's [`SequenceTracker`], which
/// still maps every sequence this link queued to its `conn_id`. A NAK arriving
/// after the reset would then be attributed to — and shrink the window of — a
/// link that has been wiped and cannot be responsible for that loss. The two
/// halves belong together, so every recovery site calls this instead of
/// `mark_for_recovery` directly.
pub fn recover_connection(conn: &mut SrtlaConnection, seq_tracker: &mut SequenceTracker) {
    conn.mark_for_recovery();
    seq_tracker.remove_connection(conn.conn_id);
}

/// Re-open this uplink's socket in place (same egress binding and remote) and
/// reset the connection's protocol state. The pure state reset lives on
/// [`SrtlaConnection::reset_for_reconnect`]; only the socket work is here. The
/// caller must respawn the reader from the new `io.socket`.
pub fn reconnect_uplink(
    conn: &mut SrtlaConnection,
    io: &mut ConnIo,
    receiver_host: &str,
    seq_tracker: &mut SequenceTracker,
    now: u64,
) -> Result<()> {
    rebuild_uplink_socket(conn, io, seq_tracker, now)?;
    spawn_receiver_dns_drift_check(receiver_host, io.remote, now);
    Ok(())
}

/// Re-open this uplink's socket and reset the connection's protocol state.
///
/// Shared by the per-uplink reconnect above and the whole-bond re-home in
/// [`super::rehome`], which repoints `io.remote` for *every* uplink first and
/// then rebuilds each socket through here. Re-home does not want the drift check
/// bolted onto `reconnect_uplink`: it has just re-resolved the hostname itself,
/// so re-asking would be a wasted lookup that could only warn about the address
/// it deliberately moved to.
pub(super) fn rebuild_uplink_socket(
    conn: &mut SrtlaConnection,
    io: &mut ConnIo,
    seq_tracker: &mut SequenceTracker,
    now: u64,
) -> Result<()> {
    let sock = create_uplink_socket(conn.local_ip)?;
    io.binder
        .bind_named(&sock, conn.local_ip, io.name.as_deref())?;
    sock.set_nonblocking(true)?;
    io.socket = Arc::new(BatchUdpSocket::new(sock)?);

    conn.reset_for_reconnect(now);
    // A reconnected link comes back with an empty packet log, so the tracker
    // must stop pointing already-queued sequences at it — same stale-ownership
    // problem `recover_connection` exists for, and a full socket reconnection is
    // the harder reset of the two.
    seq_tracker.remove_connection(conn.conn_id);
    Ok(())
}

/// At most one DNS-drift warning per minute across the whole process. Every
/// bonded uplink reconnects on its own schedule, so a receiver that really has
/// moved would otherwise print one line per link per retry.
const DNS_DRIFT_WARN_INTERVAL_MS: u64 = 60_000;
static LAST_DNS_DRIFT_WARN_MS: AtomicU64 = AtomicU64::new(0);

/// Claim the next drift-warning slot, or report that one was used recently.
///
/// `0` means "never warned", so the first drift always speaks up. The claim is
/// a compare-exchange: two uplinks reconnecting in the same millisecond produce
/// one warning, not two.
fn claim_dns_drift_warning(now: u64) -> bool {
    loop {
        let last = LAST_DNS_DRIFT_WARN_MS.load(Ordering::Relaxed);
        if last != 0 && now.saturating_sub(last) < DNS_DRIFT_WARN_INTERVAL_MS {
            return false;
        }
        // `now.max(1)` keeps 0 reserved for "never warned" on a clock that
        // could legitimately read 0.
        match LAST_DNS_DRIFT_WARN_MS.compare_exchange_weak(
            last,
            now.max(1),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return true,
            Err(_) => continue,
        }
    }
}

/// Has the receiver's hostname stopped answering with the address this uplink is
/// pinned to? An empty answer is not drift — it is a lookup that told us nothing.
fn dns_drift_detected(cached: SocketAddr, fresh: &[SocketAddr]) -> bool {
    !fresh.is_empty() && !fresh.contains(&cached)
}

/// Every receiver address the bond's uplinks currently send to, deduplicated,
/// in connection order.
pub(super) fn pinned_remotes(
    connections: &[SrtlaConnection],
    conn_io: &ConnIoMap,
) -> SmallVec<SocketAddr, 4> {
    let mut pinned = SmallVec::new();
    for conn in connections {
        if let Some(io) = conn_io.get(&conn.conn_id)
            && !pinned.contains(&io.remote)
        {
            pinned.push(io.remote);
        }
    }
    pinned
}

/// Bond-wide form of [`dns_drift_detected`], used by the re-home trigger.
///
/// True only when the hostname answered with something and *none* of the
/// addresses the bond is currently pinned to appear in that answer. Requiring
/// every uplink to have been dropped from DNS (rather than any one of them) is
/// the conservative reading: a GeoDNS or round-robin zone that still lists one
/// of our addresses has not moved the receiver, it has merely reordered its
/// answer, and re-homing on that would thrash the bond for nothing.
pub(super) fn receiver_moved(current: &[SocketAddr], fresh: &[SocketAddr]) -> bool {
    !current.is_empty() && current.iter().all(|c| dns_drift_detected(*c, fresh))
}

/// Detect-only check that the receiver's hostname still resolves to the address
/// this uplink is pinned to.
///
/// This **never** swaps `io.remote`, not even when the re-resolution succeeds
/// and hands back a perfectly good new address. SRTLA registration binds the
/// whole bond to a receiver-generated connection ID (REG1/REG2/REG3): the ID
/// only means anything to the receiver instance that minted it. Repointing a
/// single uplink at a fresh DNS answer would split the bond across two receiver
/// identities — the new instance would not know our group, so that link would
/// end up worse off than it is talking to a stale address, while the rest of the
/// bond stayed where it was.
///
/// Migrating the *whole* bond together does exist — see [`super::rehome`] — but
/// it is deliberately not reachable from here. This check fires on a single
/// uplink's reconnect, which happens constantly on a healthy bond as individual
/// modems flap; tearing down a working stream because one link reconnected while
/// GeoDNS happened to answer differently would be far worse than the stale
/// address. Re-home only runs once the bond is *entirely* dead, where there is
/// nothing left to protect. On a healthy bond the operator still just gets this
/// warning and decides.
///
/// Runs detached so a slow or hanging resolver cannot delay the reconnect it was
/// triggered by — the reconnect is on the housekeeping tick of the main event
/// loop, and this is diagnostics.
fn spawn_receiver_dns_drift_check(receiver_host: &str, cached: SocketAddr, now: u64) {
    let host = receiver_host.to_string();
    tokio::spawn(async move {
        // A failed lookup is not a reconnect failure: DNS is often the first
        // thing to break when an uplink flaps, and the cached address is still
        // the best guess we have. Log at debug and stay put.
        match resolve_remote_all(&host, cached.port()).await {
            Ok(fresh) => {
                if dns_drift_detected(cached, &fresh) && claim_dns_drift_warning(now) {
                    let answers: SmallVec<String, 4> =
                        fresh.iter().map(|a| a.to_string()).collect();
                    warn!(
                        "receiver DNS drift: {host} no longer resolves to {cached} (now {}); \
                         keeping the current address because the bond is registered against this \
                         receiver instance",
                        answers.join(", ")
                    );
                }
            }
            Err(e) => debug!("could not re-resolve {host} on reconnect ({e}); keeping {cached}"),
        }
    });
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::time::Duration;

    use srtla_protocol::RegPacket;

    use super::*;

    fn addr(last: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, last)), 5000)
    }

    #[test]
    fn dns_drift_needs_a_fresh_answer_that_excludes_the_cached_address() {
        // The receiver still answers with the address we are pinned to.
        assert!(!dns_drift_detected(addr(1), &[addr(1)]));
        // Multi-A record: ours is still one of them.
        assert!(!dns_drift_detected(addr(1), &[addr(2), addr(1)]));
        // Our address is gone from the answer — that is drift.
        assert!(dns_drift_detected(addr(1), &[addr(2)]));
        // An empty answer told us nothing; it must not be read as drift.
        assert!(!dns_drift_detected(addr(1), &[]));
    }

    #[tokio::test]
    async fn pinned_remotes_dedups_in_connection_order() {
        let connections = crate::test_helpers::create_test_connections(3).await;
        let mut conn_io = crate::test_helpers::create_test_conn_io_map(&connections);
        for (conn, remote) in connections.iter().zip([addr(2), addr(1), addr(2)]) {
            conn_io.get_mut(&conn.conn_id).unwrap().remote = remote;
        }

        assert_eq!(
            pinned_remotes(&connections, &conn_io).as_slice(),
            &[addr(2), addr(1)]
        );
    }

    #[test]
    fn dns_drift_warning_is_rate_limited_across_the_process() {
        // The static is process-wide, so drive it from a base far past any
        // stamp another test could have left, and never reset it.
        let base = LAST_DNS_DRIFT_WARN_MS
            .load(Ordering::Relaxed)
            .saturating_add(DNS_DRIFT_WARN_INTERVAL_MS * 10);

        assert!(claim_dns_drift_warning(base), "first drift must warn");
        assert!(
            !claim_dns_drift_warning(base + DNS_DRIFT_WARN_INTERVAL_MS - 1),
            "a second uplink reconnecting inside the window must stay quiet"
        );
        assert!(
            claim_dns_drift_warning(base + DNS_DRIFT_WARN_INTERVAL_MS),
            "the warning is due again once the window has passed"
        );
    }

    #[test]
    fn remote_selection_follows_the_source_family_in_answer_order() {
        let v4a = addr(1);
        let v4b = addr(2);
        let v6: SocketAddr = "[2001:db8::1]:5000".parse().unwrap();
        let answers = [v6, v4a, v4b];

        assert_eq!(
            crate::net::select_remote_for_source(&answers, v4a.ip()).unwrap(),
            v4a
        );
        assert_eq!(
            crate::net::select_remote_for_source(&answers, v6.ip()).unwrap(),
            v6
        );
        assert!(crate::net::select_remote_for_source(&[v4a], v6.ip()).is_err());
        assert!(crate::net::select_remote_for_source(&[v6], v4a.ip()).is_err());
        assert!(crate::net::select_remote_for_source(&[], v4a.ip()).is_err());
    }

    const RELOAD_HOST: &str = "rec.example.com";
    const RELOAD_PORT: u16 = 5000;

    fn bond_remote() -> SocketAddr {
        "127.0.0.1:7001".parse().unwrap()
    }

    /// Two IPv4 links pinned to [`bond_remote`], labelled so a reload against
    /// [`RELOAD_HOST`] keeps them.
    async fn pinned_bond() -> (SmallVec<SrtlaConnection, 4>, ConnIoMap) {
        let mut connections = crate::test_helpers::create_test_connections(2).await;
        let mut conn_io = crate::test_helpers::create_test_conn_io_map(&connections);
        for conn in connections.iter_mut() {
            conn.label = format!("{RELOAD_HOST}:{RELOAD_PORT} via {}", conn.local_ip);
            conn_io.get_mut(&conn.conn_id).unwrap().remote = bond_remote();
        }
        (connections, conn_io)
    }

    async fn reload(
        connections: &mut SmallVec<SrtlaConnection, 4>,
        conn_io: &mut ConnIoMap,
        new_ips: &[IpAddr],
        resolver: &dyn ReceiverResolver,
    ) {
        reload_with(
            connections,
            conn_io,
            new_ips,
            resolver,
            &mut SrtlaRegistrationManager::new(),
        )
        .await;
    }

    async fn reload_with(
        connections: &mut SmallVec<SrtlaConnection, 4>,
        conn_io: &mut ConnIoMap,
        new_ips: &[IpAddr],
        resolver: &dyn ReceiverResolver,
        reg: &mut SrtlaRegistrationManager,
    ) {
        use crate::net::SourceIpBinder;

        let binder: Arc<dyn UplinkBinder> = Arc::new(SourceIpBinder);
        let fresh = reload_lookup(
            connections,
            conn_io,
            new_ips,
            RELOAD_HOST,
            RELOAD_PORT,
            resolver,
        )
        .await;
        apply_connection_changes(
            connections,
            conn_io,
            new_ips,
            &[],
            &[],
            RELOAD_HOST,
            RELOAD_PORT,
            &mut None,
            &mut SequenceTracker::new(),
            &binder,
            &fresh.unwrap_or_default(),
            reg,
        );
    }

    /// A reload of `new_ips` named by `names`, bound by `binder`. Returns what
    /// [`apply_connection_changes`] returns: the uplinks rebound in place.
    fn reload_named(
        connections: &mut SmallVec<SrtlaConnection, 4>,
        conn_io: &mut ConnIoMap,
        new_ips: &[IpAddr],
        names: &[Option<String>],
        binder: &Arc<dyn UplinkBinder>,
    ) -> SmallVec<u64, 4> {
        reload_named_with(connections, conn_io, new_ips, names, binder, &[])
    }

    /// [`reload_named`] with `fresh` as the answer of the receiver lookup.
    fn reload_named_with(
        connections: &mut SmallVec<SrtlaConnection, 4>,
        conn_io: &mut ConnIoMap,
        new_ips: &[IpAddr],
        names: &[Option<String>],
        binder: &Arc<dyn UplinkBinder>,
        fresh: &[SocketAddr],
    ) -> SmallVec<u64, 4> {
        apply_connection_changes(
            connections,
            conn_io,
            new_ips,
            &[],
            names,
            RELOAD_HOST,
            RELOAD_PORT,
            &mut None,
            &mut SequenceTracker::new(),
            binder,
            fresh,
            &mut SrtlaRegistrationManager::new(),
        )
    }

    #[tokio::test]
    async fn a_move_to_a_family_without_a_receiver_address_waits_for_the_next_reload() {
        let (mut connections, mut conn_io) = pinned_bond().await;
        let kept = [connections[0].local_ip, connections[1].local_ip];
        let mut names = vec![None, None];
        names.extend(named(&["wwan0"]));
        let binder: Arc<dyn UplinkBinder> = Arc::new(crate::net::SourceIpBinder);
        let v4: IpAddr = "127.0.0.1".parse().unwrap();
        reload_named(
            &mut connections,
            &mut conn_io,
            &[kept[0], kept[1], v4],
            &names,
            &binder,
        );
        let id = connections
            .iter()
            .find(|c| c.local_ip == v4)
            .unwrap()
            .conn_id;
        let v6: IpAddr = "::1".parse().unwrap();

        // The bond has no IPv6 receiver address, and the lookup found none.
        let rebound = reload_named(
            &mut connections,
            &mut conn_io,
            &[kept[0], kept[1], v6],
            &names,
            &binder,
        );

        assert!(rebound.is_empty());
        let conn = connections.iter().find(|c| c.conn_id == id).unwrap();
        assert_eq!(
            conn.local_ip, v4,
            "nothing changed, so the move can still happen"
        );
        assert_eq!(conn_io[&id].remote, bond_remote());

        // The next reload has an IPv6 answer.
        let v6_remote: SocketAddr = "[::1]:7001".parse().unwrap();
        reload_named_with(
            &mut connections,
            &mut conn_io,
            &[kept[0], kept[1], v6],
            &names,
            &binder,
            &[v6_remote],
        );

        let conn = connections.iter().find(|c| c.conn_id == id).unwrap();
        assert_eq!(conn.local_ip, v6);
        assert_eq!(conn_io[&id].remote, v6_remote);
    }

    #[tokio::test]
    async fn a_name_that_reads_like_an_ip_is_not_that_ips_unnamed_uplink() {
        let (mut connections, mut conn_io) = pinned_bond().await;
        let kept = [connections[0].local_ip, connections[1].local_ip];
        let binder: Arc<dyn UplinkBinder> = Arc::new(crate::net::SourceIpBinder);
        let mut names = vec![None, None];
        names.extend(named(&["127.0.0.1"]));
        // The named uplink sits on the wildcard address, which binds on every
        // OS; macOS has no loopback address besides 127.0.0.1.
        reload_named(
            &mut connections,
            &mut conn_io,
            &[kept[0], kept[1], "0.0.0.0".parse().unwrap()],
            &names,
            &binder,
        );
        let named_id = connections
            .iter()
            .find(|c| conn_io[&c.conn_id].name.is_some())
            .unwrap()
            .conn_id;

        // An ips file reload lists 127.0.0.1, unnamed.
        let unnamed: IpAddr = "127.0.0.1".parse().unwrap();
        let rebound = reload_named(
            &mut connections,
            &mut conn_io,
            &[kept[0], kept[1], unnamed],
            &[],
            &binder,
        );

        assert!(rebound.is_empty());
        assert!(
            connections.iter().all(|c| c.conn_id != named_id),
            "the named uplink is not in the list, so it goes"
        );
        let conn = connections.iter().find(|c| c.local_ip == unnamed).unwrap();
        assert_eq!(conn_io[&conn.conn_id].name, None);
        assert_eq!(conn.label, "rec.example.com:5000 via 127.0.0.1");
    }

    /// Binds like [`crate::net::SourceIpBinder`] and records the name of every
    /// socket it binds.
    #[derive(Default)]
    struct RecordingBinder(std::sync::Mutex<Vec<Option<String>>>);

    impl UplinkBinder for RecordingBinder {
        fn bind(&self, sock: &socket2::Socket, ip: IpAddr) -> Result<()> {
            self.bind_named(sock, ip, None)
        }

        fn bind_named(&self, sock: &socket2::Socket, ip: IpAddr, name: Option<&str>) -> Result<()> {
            self.0.lock().unwrap().push(name.map(str::to_owned));
            crate::net::SourceIpBinder.bind(sock, ip)
        }
    }

    fn named(names: &[&str]) -> Vec<Option<String>> {
        names.iter().map(|name| Some(name.to_string())).collect()
    }

    #[tokio::test]
    async fn two_named_uplinks_may_share_an_ip() {
        let (mut connections, mut conn_io) = pinned_bond().await;
        let kept = [connections[0].local_ip, connections[1].local_ip];
        let shared: IpAddr = "127.0.0.1".parse().unwrap();
        let mut names = vec![None, None];
        names.extend(named(&["wwan0", "wwan1"]));
        let binder: Arc<dyn UplinkBinder> = Arc::new(crate::net::SourceIpBinder);

        let rebound = reload_named(
            &mut connections,
            &mut conn_io,
            &[kept[0], kept[1], shared, shared],
            &names,
            &binder,
        );

        assert!(rebound.is_empty());
        let labels: Vec<&str> = connections
            .iter()
            .filter(|c| c.local_ip == shared)
            .map(|c| c.label.as_str())
            .collect();
        assert_eq!(
            labels,
            [
                "rec.example.com:5000 via wwan0",
                "rec.example.com:5000 via wwan1"
            ]
        );
        assert_eq!(conn_io.len(), 4);
    }

    #[tokio::test]
    async fn a_named_uplink_that_changes_ip_is_rebound_in_place() {
        let (mut connections, mut conn_io) = pinned_bond().await;
        let kept = [connections[0].local_ip, connections[1].local_ip];
        let mut names = vec![None, None];
        names.extend(named(&["wwan0"]));
        let recording = Arc::new(RecordingBinder::default());
        let binder: Arc<dyn UplinkBinder> = recording.clone();
        let before: IpAddr = "127.0.0.1".parse().unwrap();
        reload_named(
            &mut connections,
            &mut conn_io,
            &[kept[0], kept[1], before],
            &names,
            &binder,
        );
        let conn = connections.iter().find(|c| c.local_ip == before).unwrap();
        let (id, generation) = (conn.conn_id, conn_io[&conn.conn_id].socket.generation());

        // The modem re-attached and got another address. The wildcard address
        // binds on every OS; macOS has no loopback address besides 127.0.0.1.
        let after: IpAddr = "0.0.0.0".parse().unwrap();
        let rebound = reload_named(
            &mut connections,
            &mut conn_io,
            &[kept[0], kept[1], after],
            &names,
            &binder,
        );

        assert_eq!(rebound.as_slice(), &[id]);
        assert_eq!(connections.len(), 3, "not replaced: still three uplinks");
        let conn = connections.iter().find(|c| c.conn_id == id).unwrap();
        assert_eq!(conn.local_ip, after);
        assert_eq!(conn.label, "rec.example.com:5000 via wwan0");
        assert_ne!(conn_io[&id].socket.generation(), generation, "a new socket");
        assert_eq!(
            recording.0.lock().unwrap().as_slice(),
            &[Some("wwan0".to_string()), Some("wwan0".to_string())],
            "the binder gets the name when the uplink is added and when it is rebound"
        );
    }

    #[tokio::test]
    async fn an_unnamed_uplink_that_changes_ip_is_replaced() {
        let (mut connections, mut conn_io) = pinned_bond().await;
        let old = connections[1].conn_id;
        let binder: Arc<dyn UplinkBinder> = Arc::new(crate::net::SourceIpBinder);
        let moved: IpAddr = "127.0.0.1".parse().unwrap();
        let new_ips = [connections[0].local_ip, moved];

        let rebound = reload_named(&mut connections, &mut conn_io, &new_ips, &[], &binder);

        assert!(rebound.is_empty());
        assert!(connections.iter().all(|c| c.conn_id != old));
        assert_eq!(
            connections.iter().map(|c| c.local_ip).collect::<Vec<_>>()[1],
            moved
        );
    }

    #[test]
    fn an_uplink_list_carries_its_names() {
        use crate::sender::{Uplink, UplinkList};

        let ip: IpAddr = "10.0.0.2".parse().unwrap();
        let list = vec![
            Uplink {
                ip,
                weight: 10,
                name: Some("wwan0".into()),
            },
            Uplink {
                ip,
                weight: 1,
                name: None,
            },
        ];
        assert_eq!(list.weighted().0.as_slice(), &[ip, ip]);
        assert_eq!(list.names().as_slice(), &[Some("wwan0".to_string()), None]);
        assert!(vec![ip].names().is_empty(), "plain lists name nothing");
    }

    #[tokio::test]
    async fn reload_registers_an_uplink_added_to_a_registered_bond_at_once() {
        let receiver = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (mut connections, mut conn_io) = pinned_bond().await;
        for conn in connections.iter_mut() {
            conn_io.get_mut(&conn.conn_id).unwrap().remote = receiver.local_addr().unwrap();
        }
        connections[0].connected = true;
        let mut reg = SrtlaRegistrationManager::new();
        let added: IpAddr = "127.0.0.1".parse().unwrap();
        let new_ips = [connections[0].local_ip, connections[1].local_ip, added];
        let resolver = crate::net::StubResolver::new(vec![]);

        reload_with(
            &mut connections,
            &mut conn_io,
            &new_ips,
            &*resolver,
            &mut reg,
        )
        .await;

        let added_id = connections
            .iter()
            .find(|c| c.local_ip == added)
            .unwrap()
            .conn_id;
        assert!(reg.is_awaiting_reg3(added_id));
        let mut buf = [0u8; 512];
        let (n, _) = tokio::time::timeout(Duration::from_secs(1), receiver.recv_from(&mut buf))
            .await
            .expect("REG2 sent right after the reload, not on a later timeout")
            .unwrap();
        assert_eq!(&buf[..n], &RegPacket::reg2(reg.srtla_id())[..]);
    }

    #[tokio::test]
    async fn reload_leaves_an_added_uplink_alone_while_a_reg1_is_unanswered() {
        let receiver = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (mut connections, mut conn_io) = pinned_bond().await;
        for conn in connections.iter_mut() {
            conn_io.get_mut(&conn.conn_id).unwrap().remote = receiver.local_addr().unwrap();
        }
        let mut reg = SrtlaRegistrationManager::new();
        let ngp = srtla_protocol::SRTLA_TYPE_REG_NGP.to_be_bytes();
        reg.process_registration_packet(connections[0].conn_id, &ngp, now_ms());
        let added: IpAddr = "127.0.0.1".parse().unwrap();
        let new_ips = [connections[0].local_ip, connections[1].local_ip, added];
        let resolver = crate::net::StubResolver::new(vec![]);

        reload_with(
            &mut connections,
            &mut conn_io,
            &new_ips,
            &*resolver,
            &mut reg,
        )
        .await;

        let added_id = connections
            .iter()
            .find(|c| c.local_ip == added)
            .unwrap()
            .conn_id;
        assert!(!reg.is_awaiting_reg3(added_id));
        let mut buf = [0u8; 512];
        assert!(
            tokio::time::timeout(Duration::from_millis(200), receiver.recv_from(&mut buf))
                .await
                .is_err(),
            "the answer brings a new id, and then every uplink sends it"
        );
    }

    #[tokio::test]
    async fn reload_to_unusable_ips_keeps_the_current_uplinks() {
        let (mut connections, mut conn_io) = pinned_bond().await;
        let ids: Vec<u64> = connections.iter().map(|c| c.conn_id).collect();
        let resolver = crate::net::StubResolver::new(vec![]);
        // TEST-NET-1, which no interface here has.
        let unusable: IpAddr = "192.0.2.1".parse().unwrap();

        reload(&mut connections, &mut conn_io, &[unusable], &*resolver).await;

        assert_eq!(
            connections.iter().map(|c| c.conn_id).collect::<Vec<_>>(),
            ids
        );
        assert_eq!(conn_io.len(), 2);
    }

    /// Nothing will answer a REG1 that the socket did not take.
    #[tokio::test]
    async fn a_refused_reg1_does_not_hold_up_the_others() {
        let (connections, mut conn_io) = pinned_bond().await;
        let [first, second] = [connections[0].conn_id, connections[1].conn_id];
        // An IPv4 socket cannot send to an IPv6 address.
        conn_io.get_mut(&first).unwrap().remote = "[::1]:9".parse().unwrap();
        let mut reg = SrtlaRegistrationManager::new();
        let ngp = srtla_protocol::SRTLA_TYPE_REG_NGP.to_be_bytes();
        reg.process_registration_packet(first, &ngp, now_ms());
        assert_eq!(reg.pending_reg2_conn(), Some(first));

        send_registration(&connections[0], &conn_io, &mut reg);

        reg.process_registration_packet(second, &ngp, now_ms());
        assert_eq!(reg.pending_reg2_conn(), Some(second));
    }

    fn remote_via(
        connections: &[SrtlaConnection],
        conn_io: &ConnIoMap,
        ip: IpAddr,
    ) -> Option<SocketAddr> {
        connections
            .iter()
            .find(|c| c.local_ip == ip)
            .map(|c| conn_io[&c.conn_id].remote)
    }

    #[tokio::test]
    async fn reload_pin_dials_an_added_uplink_at_the_pinned_address() {
        let (mut connections, mut conn_io) = pinned_bond().await;
        let added: IpAddr = "127.0.0.1".parse().unwrap();
        let new_ips = [connections[0].local_ip, connections[1].local_ip, added];
        let resolver =
            crate::net::StubResolver::new(vec![Some(vec!["127.0.0.1:9999".parse().unwrap()])]);

        reload(&mut connections, &mut conn_io, &new_ips, &*resolver).await;

        assert_eq!(connections.len(), 3);
        assert_eq!(
            remote_via(&connections, &conn_io, added),
            Some(bond_remote())
        );
        assert_eq!(resolver.calls(), 0, "a family the bond has needs no lookup");
    }

    #[tokio::test]
    async fn reload_pin_replacing_every_ip_stays_on_the_bond_receiver() {
        let (mut connections, mut conn_io) = pinned_bond().await;
        let added: IpAddr = "127.0.0.1".parse().unwrap();
        let resolver =
            crate::net::StubResolver::new(vec![Some(vec!["127.0.0.1:9999".parse().unwrap()])]);

        reload(&mut connections, &mut conn_io, &[added], &*resolver).await;

        assert_eq!(connections.len(), 1);
        assert_eq!(connections[0].local_ip, added);
        assert_eq!(conn_io[&connections[0].conn_id].remote, bond_remote());
        assert_eq!(resolver.calls(), 0);
    }

    #[tokio::test]
    async fn reload_pin_looks_up_a_family_new_to_the_bond_once() {
        let (mut connections, mut conn_io) = pinned_bond().await;
        let kept = [connections[0].local_ip, connections[1].local_ip];
        let added: IpAddr = "::1".parse().unwrap();
        let resolver = crate::net::StubResolver::new(vec![Some(vec![
            "127.0.0.1:9999".parse().unwrap(),
            "[::1]:9999".parse().unwrap(),
        ])]);

        reload(
            &mut connections,
            &mut conn_io,
            &[kept[0], kept[1], added],
            &*resolver,
        )
        .await;

        assert_eq!(connections.len(), 3);
        assert_eq!(
            remote_via(&connections, &conn_io, added),
            Some("[::1]:9999".parse().unwrap())
        );
        for ip in kept {
            assert_eq!(
                remote_via(&connections, &conn_io, ip),
                Some(bond_remote()),
                "the fresh IPv4 answer must not move the bond"
            );
        }
        assert_eq!(resolver.calls(), 1);
    }

    #[tokio::test]
    async fn reload_pin_skips_a_new_family_when_the_lookup_fails() {
        let (mut connections, mut conn_io) = pinned_bond().await;
        let kept_ids: Vec<u64> = connections.iter().map(|c| c.conn_id).collect();
        let kept = [connections[0].local_ip, connections[1].local_ip];
        let added: IpAddr = "::1".parse().unwrap();
        let resolver = crate::net::StubResolver::new(vec![None]);

        reload(
            &mut connections,
            &mut conn_io,
            &[kept[0], kept[1], added],
            &*resolver,
        )
        .await;

        assert_eq!(
            connections.iter().map(|c| c.conn_id).collect::<Vec<_>>(),
            kept_ids
        );
        assert_eq!(remote_via(&connections, &conn_io, added), None);
        for ip in kept {
            assert_eq!(remote_via(&connections, &conn_io, ip), Some(bond_remote()));
        }
        assert_eq!(resolver.calls(), 1);
    }

    #[tokio::test]
    async fn startup_dials_only_sources_the_receiver_has_a_family_for() {
        use crate::net::SourceIpBinder;

        let binder: Arc<dyn UplinkBinder> = Arc::new(SourceIpBinder);
        let sources: [IpAddr; 2] = ["127.0.0.1".parse().unwrap(), "::1".parse().unwrap()];
        for receiver in ["127.0.0.1", "::1"] {
            let mut io = ConnIoMap::new();
            let answers = [SocketAddr::new(receiver.parse().unwrap(), 9000)];
            let connections = create_connections_from_ips(
                &sources,
                &[],
                &answers,
                receiver,
                9000,
                &binder,
                &mut io,
            );
            assert_eq!(connections.len(), 1);
            assert_eq!(connections[0].local_ip, receiver.parse::<IpAddr>().unwrap());
            let remote = io[&connections[0].conn_id].remote;
            assert_eq!(remote.ip(), receiver.parse::<IpAddr>().unwrap());
        }
    }

    /// An IPv4-mapped IPv6 source (`::ffff:a.b.c.d`) is an IPv4 address in
    /// IPv6 notation. It gets an IPv4 socket and dials the receiver's IPv4
    /// answer, so a receiver with only an A record still takes it, and a
    /// reconnect rebuilds it the same way.
    #[tokio::test]
    async fn a_mapped_ipv4_source_dials_the_ipv4_answer() {
        use crate::net::SourceIpBinder;

        let binder: Arc<dyn UplinkBinder> = Arc::new(SourceIpBinder);
        let mapped: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        let v4: SocketAddr = "127.0.0.1:9000".parse().unwrap();
        let v6: SocketAddr = "[::1]:9000".parse().unwrap();
        assert_eq!(
            crate::net::select_remote_for_source(&[v6, v4], mapped).unwrap(),
            v4
        );

        let mut io = ConnIoMap::new();
        let connections =
            create_connections_from_ips(&[mapped], &[], &[v4], "127.0.0.1", 9000, &binder, &mut io);
        assert_eq!(connections.len(), 1, "the mapped source must be dialed");
        let mut conn = connections.into_iter().next().unwrap();
        let entry = io.get_mut(&conn.conn_id).unwrap();
        assert_eq!(entry.remote, v4);

        rebuild_uplink_socket(&mut conn, entry, &mut SequenceTracker::new(), 100).unwrap();
        assert_eq!(entry.remote, v4);
    }

    /// The written form stays the link's identity, while the socket is bound to
    /// the plain IPv4 address and its datagrams really reach an IPv4-only
    /// receiver.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_mapped_ipv4_source_binds_ipv4_and_reaches_an_ipv4_receiver() {
        use crate::net::SourceIpBinder;

        let receiver = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let at = receiver.local_addr().unwrap();
        let binder: Arc<dyn UplinkBinder> = Arc::new(SourceIpBinder);
        let mapped: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        let mut io = ConnIoMap::new();
        let connections = create_connections_from_ips(
            &[mapped],
            &[],
            &[at],
            "127.0.0.1",
            at.port(),
            &binder,
            &mut io,
        );
        assert_eq!(connections.len(), 1);
        assert_eq!(
            connections[0].local_ip, mapped,
            "the written form is the identity"
        );
        let entry = &io[&connections[0].conn_id];
        let local = entry.socket.get_ref().local_addr().unwrap();
        assert!(local.is_ipv4(), "bound as {local}");
        entry.socket.send(b"hello", entry.remote).unwrap();
        let mut buf = [0u8; 16];
        let (n, from) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            receiver.recv_from(&mut buf),
        )
        .await
        .expect("the IPv4 receiver got nothing")
        .unwrap();
        assert_eq!(&buf[..n], b"hello");
        assert_eq!(from.ip(), "127.0.0.1".parse::<IpAddr>().unwrap());
    }

    /// A reload that adds a mapped source to an IPv4 bond pins it to the bond's
    /// IPv4 address without a lookup: the bond already has that family.
    #[tokio::test]
    async fn reload_pin_dials_a_mapped_ipv4_source_at_the_bond_address() {
        let (mut connections, mut conn_io) = pinned_bond().await;
        let added: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        let new_ips = [connections[0].local_ip, connections[1].local_ip, added];
        let resolver = crate::net::StubResolver::new(vec![]);

        reload(&mut connections, &mut conn_io, &new_ips, &*resolver).await;

        assert_eq!(connections.len(), 3);
        assert_eq!(
            remote_via(&connections, &conn_io, added),
            Some(bond_remote())
        );
        assert_eq!(resolver.calls(), 0, "the bond has an IPv4 address already");
    }

    /// A reload that adds a mapped source to an IPv6-only bond looks up the
    /// family new to the bond once, and takes the A record even when the answer
    /// lists the AAAA record first.
    #[tokio::test]
    async fn reload_looks_up_ipv4_for_a_mapped_source_new_to_an_ipv6_bond() {
        let (mut connections, mut conn_io) = pinned_bond().await;
        connections.truncate(1);
        let v6_remote: SocketAddr = "[::1]:7001".parse().unwrap();
        connections[0].local_ip = "::1".parse().unwrap();
        connections[0].label = format!("{RELOAD_HOST}:{RELOAD_PORT} via ::1");
        let id = connections[0].conn_id;
        conn_io.retain(|k, _| *k == id);
        conn_io.get_mut(&id).unwrap().remote = v6_remote;
        let added: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        let resolver = crate::net::StubResolver::new(vec![Some(vec![
            "[::1]:9999".parse().unwrap(),
            "127.0.0.1:9999".parse().unwrap(),
        ])]);
        let kept = connections[0].local_ip;

        reload(&mut connections, &mut conn_io, &[kept, added], &*resolver).await;

        assert_eq!(resolver.calls(), 1, "IPv4 is new to the bond");
        assert_eq!(
            remote_via(&connections, &conn_io, added),
            Some("127.0.0.1:9999".parse().unwrap())
        );
    }

    /// The failure family matching prevents: an IPv4 socket cannot send to an
    /// IPv6 receiver address at all.
    #[cfg(target_os = "linux")]
    #[test]
    fn ipv4_socket_cannot_reach_an_ipv6_receiver_address() {
        use crate::net::SourceIpBinder;

        let source: IpAddr = "127.0.0.1".parse().unwrap();
        let sock = create_uplink_socket(source).unwrap();
        SourceIpBinder.bind(&sock, source).unwrap();
        let v6: SocketAddr = "[::1]:9".parse().unwrap();
        let err = sock.send_to(b"x", &v6.into()).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EAFNOSUPPORT));
    }
}
