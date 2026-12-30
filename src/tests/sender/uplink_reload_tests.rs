//! Live uplink changes over the in-process channel of
//! [`run_sender_with_uplink_reload`], driven against a fake SRTLA receiver on
//! loopback. Nothing here depends on a signal, so it runs on every platform.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};

use socket2::Socket;
use srtla_protocol::{
    RegPacket, SRTLA_ID_LEN, SRTLA_TYPE_KEEPALIVE, SRTLA_TYPE_REG_NGP, SRTLA_TYPE_REG3,
};
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tokio::time::{Duration, Instant, sleep};

use crate::config::DynamicConfig;
use crate::net::UplinkBinder;
use crate::sender::run_sender_with_uplink_reload;
use crate::stats::SharedStats;
use crate::subscriptions::SubscriptionHub;

/// Binds every uplink to loopback, whatever its IP. The IPs stay distinct
/// uplink identities, so the test can add and remove them on one host.
struct LoopbackBinder;

impl UplinkBinder for LoopbackBinder {
    fn bind(&self, sock: &Socket, _ip: IpAddr) -> anyhow::Result<()> {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        sock.bind(&addr.into())?;
        Ok(())
    }
}

/// What the fake receiver saw.
#[derive(Default)]
struct ReceiverLog {
    /// REG1s, one per new group the sender asked for.
    reg1s: usize,
    /// Source addresses that registered into the group.
    registered: HashSet<SocketAddr>,
}

/// A minimal SRTLA receiver: one group, REG_NGP for an unknown id, REG3 for
/// the group id, keepalives echoed.
async fn run_fake_receiver(sock: UdpSocket, log: Arc<Mutex<ReceiverLog>>) {
    let mut group: Option<[u8; SRTLA_ID_LEN]> = None;
    let mut buf = [0u8; 2048];
    loop {
        let Ok((len, from)) = sock.recv_from(&mut buf).await else {
            return;
        };
        let pkt = &buf[..len];
        if RegPacket::is_reg1(pkt) {
            let mut id = [0u8; SRTLA_ID_LEN];
            id.copy_from_slice(&pkt[2..]);
            id[SRTLA_ID_LEN / 2..].fill(0x5a);
            group = Some(id);
            log.lock().unwrap().reg1s += 1;
            let _ = sock.send_to(&RegPacket::reg2(&id), from).await;
        } else if RegPacket::is_reg2(pkt) {
            if group.is_some_and(|id| pkt[2..] == id) {
                log.lock().unwrap().registered.insert(from);
                let _ = sock.send_to(&SRTLA_TYPE_REG3.to_be_bytes(), from).await;
            } else {
                let _ = sock.send_to(&SRTLA_TYPE_REG_NGP.to_be_bytes(), from).await;
            }
        } else if len >= 2 && u16::from_be_bytes([pkt[0], pkt[1]]) == SRTLA_TYPE_KEEPALIVE {
            let _ = sock.send_to(pkt, from).await;
        }
    }
}

/// The IPs of the connected uplinks in the latest stats snapshot, sorted.
fn connected_ips(stats: &SharedStats) -> Vec<IpAddr> {
    let mut ips: Vec<IpAddr> = stats
        .get()
        .links
        .iter()
        .filter(|l| l.connected)
        .map(|l| l.ip)
        .collect();
    ips.sort();
    ips
}

/// The IPs of every uplink in the latest stats snapshot, sorted.
fn all_ips(stats: &SharedStats) -> Vec<IpAddr> {
    let mut ips: Vec<IpAddr> = stats.get().links.iter().map(|l| l.ip).collect();
    ips.sort();
    ips
}

async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uplinks_are_added_and_removed_live_over_the_channel() {
    let receiver = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let receiver_port = receiver.local_addr().unwrap().port();
    let log = Arc::new(Mutex::new(ReceiverLog::default()));
    tokio::spawn(run_fake_receiver(receiver, log.clone()));

    let a = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
    let b = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));
    let (uplinks_tx, uplinks_rx) = watch::channel(vec![a]);
    let stats = SharedStats::new();

    let sender = tokio::spawn({
        let stats = stats.clone();
        async move {
            run_sender_with_uplink_reload(
                0,
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                "127.0.0.1",
                receiver_port,
                // Never read: the channel already holds the initial list.
                "/nonexistent/srtla-send-uplinks.txt",
                DynamicConfig::new(),
                stats,
                srtla_core::priority::CriticalWindow::new(),
                SubscriptionHub::new(),
                Arc::new(LoopbackBinder),
                Some(uplinks_rx),
            )
            .await
        }
    });

    wait_for("the first uplink to register", || {
        connected_ips(&stats) == [a]
    })
    .await;

    uplinks_tx.send(vec![a, b]).unwrap();
    wait_for("the added uplink to register", || {
        connected_ips(&stats) == [a, b]
    })
    .await;
    assert_eq!(log.lock().unwrap().registered.len(), 2);

    uplinks_tx.send(vec![b]).unwrap();
    wait_for("the removed uplink to go", || all_ips(&stats) == [b]).await;
    assert_eq!(connected_ips(&stats), [b]);

    // An empty list is refused and the current uplink stays.
    uplinks_tx.send(Vec::new()).unwrap();
    sleep(Duration::from_millis(2500)).await;
    assert_eq!(connected_ips(&stats), [b]);

    // The sender never restarted: one group for the whole run, and no uplink
    // beyond the two the test asked for ever registered.
    let log = log.lock().unwrap();
    assert_eq!(log.reg1s, 1, "the sender asked for a second group");
    assert_eq!(log.registered.len(), 2);
    assert!(!sender.is_finished(), "the sender stopped");
    sender.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_the_channel_keeps_the_sender_running() {
    let receiver = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let receiver_port = receiver.local_addr().unwrap().port();
    let log = Arc::new(Mutex::new(ReceiverLog::default()));
    tokio::spawn(run_fake_receiver(receiver, log.clone()));

    let a = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
    let (uplinks_tx, uplinks_rx) = watch::channel(vec![a]);
    let stats = SharedStats::new();

    let sender = tokio::spawn({
        let stats = stats.clone();
        async move {
            run_sender_with_uplink_reload(
                0,
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                "127.0.0.1",
                receiver_port,
                "/nonexistent/srtla-send-uplinks.txt",
                DynamicConfig::new(),
                stats,
                srtla_core::priority::CriticalWindow::new(),
                SubscriptionHub::new(),
                Arc::new(LoopbackBinder),
                Some(uplinks_rx),
            )
            .await
        }
    });

    wait_for("the uplink to register", || connected_ips(&stats) == [a]).await;
    drop(uplinks_tx);
    sleep(Duration::from_millis(2500)).await;
    assert_eq!(connected_ips(&stats), [a]);
    assert!(!sender.is_finished(), "the sender stopped");
    sender.abort();
}

/// The weight of each uplink in the latest stats snapshot, sorted by IP.
fn weights(stats: &SharedStats) -> Vec<(IpAddr, u8)> {
    let mut links: Vec<(IpAddr, u8)> = stats.get().links.iter().map(|l| (l.ip, l.weight)).collect();
    links.sort();
    links
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn weights_travel_with_the_uplink_list() {
    let receiver = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let receiver_port = receiver.local_addr().unwrap().port();
    let log = Arc::new(Mutex::new(ReceiverLog::default()));
    tokio::spawn(run_fake_receiver(receiver, log.clone()));

    let a = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
    let b = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));
    let (uplinks_tx, uplinks_rx) = watch::channel(vec![(a, 5u8), (b, 1u8)]);
    let stats = SharedStats::new();

    let sender = tokio::spawn({
        let stats = stats.clone();
        async move {
            run_sender_with_uplink_reload(
                0,
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                "127.0.0.1",
                receiver_port,
                "/nonexistent/srtla-send-uplinks.txt",
                DynamicConfig::new(),
                stats,
                srtla_core::priority::CriticalWindow::new(),
                SubscriptionHub::new(),
                Arc::new(LoopbackBinder),
                Some(uplinks_rx),
            )
            .await
        }
    });

    wait_for("both uplinks with their weights", || {
        weights(&stats) == [(a, 5), (b, 1)]
    })
    .await;

    // A reload that only changes weights re-weights the links in place.
    uplinks_tx.send(vec![(a, 1), (b, 10)]).unwrap();
    wait_for("the new weights", || weights(&stats) == [(a, 1), (b, 10)]).await;
    assert_eq!(
        log.lock().unwrap().reg1s,
        1,
        "the sender asked for a second group"
    );
    assert!(!sender.is_finished(), "the sender stopped");
    sender.abort();
}
