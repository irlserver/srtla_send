//! A NAT gives every uplink a new outside address while the stream runs.
//!
//! An SRTLA receiver knows a link by its source address and drops packets from
//! any other address without an answer, so the bond goes silent although every
//! path still works. Only a REG2 makes a new address known. SRT ends the session
//! after 5 s of silence, so the sender has to send one well before that.
//!
//! The receiver here forgets all addresses, which looks the same from both
//! ends as a NAT that changed them.
#![cfg(unix)]

use std::collections::HashSet;
use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use srtla_protocol::*;

const BIN: &str = env!("CARGO_BIN_EXE_srtla_send");
const LINKS: usize = 2;
const START_TIMEOUT: Duration = Duration::from_secs(10);
/// SRT's peer idle timeout is 5 s. The links must be back with time to spare.
const BACK_WITHIN: Duration = Duration::from_millis(3_500);

struct Sender(Child);

impl Drop for Sender {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Answers like `srtla_rec`.
struct Receiver {
    socket: UdpSocket,
    group_id: Option<Vec<u8>>,
    known: HashSet<SocketAddr>,
    reg1_count: usize,
    echoes: HashSet<SocketAddr>,
}

impl Receiver {
    fn new() -> Self {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        Self {
            socket,
            group_id: None,
            known: HashSet::new(),
            reg1_count: 0,
            echoes: HashSet::new(),
        }
    }

    /// Handles at most one packet.
    fn poll(&mut self) {
        let mut buf = [0u8; 2048];
        let (len, from) = match self.socket.recv_from(&mut buf) {
            Ok(received) => received,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => return,
            Err(e) => panic!("receiver socket failed: {e}"),
        };
        let packet = &buf[..len];
        let reply = |bytes: &[u8]| {
            self.socket.send_to(bytes, from).unwrap();
        };
        match u16::from_be_bytes([packet[0], packet[1]]) {
            SRTLA_TYPE_REG1 => {
                self.reg1_count += 1;
                let mut id = packet[2..].to_vec();
                id[SRTLA_ID_LEN / 2..].fill(0x5a);
                reply(&[&SRTLA_TYPE_REG2.to_be_bytes()[..], &id].concat());
                self.group_id = Some(id);
            }
            SRTLA_TYPE_REG2 if self.group_id.as_deref() == Some(&packet[2..]) => {
                self.known.insert(from);
                reply(&SRTLA_TYPE_REG3.to_be_bytes());
            }
            SRTLA_TYPE_REG2 => reply(&SRTLA_TYPE_REG_NGP.to_be_bytes()),
            SRTLA_TYPE_KEEPALIVE if self.known.contains(&from) => {
                self.echoes.insert(from);
                reply(packet);
            }
            _ => {}
        }
    }

    fn poll_until(&mut self, timeout: Duration, done: impl Fn(&Self) -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            self.poll();
            if done(self) {
                return true;
            }
        }
        false
    }
}

#[test]
fn links_come_back_on_their_sockets_before_srt_gives_up() {
    let mut receiver = Receiver::new();
    let dir = tempfile::tempdir().unwrap();
    let ips = dir.path().join("ips.txt");
    std::fs::write(&ips, "127.0.0.1\n".repeat(LINKS)).unwrap();
    let local = UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let port = receiver.socket.local_addr().unwrap().port().to_string();
    let _sender = Sender(
        Command::new(BIN)
            .args([&local.port().to_string(), "127.0.0.1", &port])
            .arg(&ips)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn srtla_send"),
    );

    assert!(
        receiver.poll_until(START_TIMEOUT, |r| r.echoes.len() == LINKS),
        "the links never registered"
    );
    let before = receiver.known.clone();
    let reg1_before = receiver.reg1_count;

    receiver.known.clear();
    receiver.echoes.clear();
    let forgotten = Instant::now();
    assert!(
        receiver.poll_until(BACK_WITHIN, |r| r.echoes.len() == LINKS),
        "only {} of {LINKS} links were back after {:?}",
        receiver.echoes.len(),
        forgotten.elapsed()
    );

    assert_eq!(receiver.known, before, "the links must keep their sockets");
    assert_eq!(
        receiver.reg1_count, reg1_before,
        "the group must stay the same"
    );
}
