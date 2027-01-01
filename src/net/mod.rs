//! Uplink socket I/O (shell).
//!
//! The batched UDP socket (`recvmmsg`/`sendmmsg`), the egress-binding
//! strategies, and socket construction. This is the I/O layer the pure
//! connection/scheduler core sits on top of; it depends on the core (for the
//! shared `BATCH_SEND_SIZE`) and on `protocol` (for `MTU`), never the reverse.

// Darwin steers egress by interface index rather than by source address, so
// Apple targets need their own binder instead of `SourceIpBinder`.
#[cfg(target_vendor = "apple")]
pub mod apple;
pub mod batch_recv;
mod socket;

use std::net::SocketAddr;

#[cfg(target_vendor = "apple")]
pub use apple::AppleInterfaceBinder;
pub use batch_recv::{BatchUdpSocket, RecvMmsgBuffer, recv_udp_batch};
#[cfg(any(test, feature = "test-internals"))]
pub use socket::StubResolver;
// Host-side binder for platforms that steer egress by network handle (Android).
// Exported for library consumers; the CLI binary does not construct it. Unix
// only: it binds by raw fd, which Windows does not have.
#[cfg(unix)]
pub use socket::{CallbackBinder, NamedCallbackBinder};
pub use socket::{
    DnsResolver, ReceiverResolver, ResolveFuture, ResolvedAddrs, SourceIpBinder, UplinkBinder,
    create_uplink_socket, resolve_remote_all, select_remote_for_source,
};

/// How far a batch flush got before the socket refused it.
///
/// A batch is several datagrams and `sendmmsg` reports a short send rather than
/// blocking, so a failure lands *mid-batch*: `sent` datagrams are confirmed
/// away and the remaining `total - sent` never left the host. The shell needs
/// that split to describe the failure truthfully.
#[derive(Debug)]
pub struct BatchSendError {
    /// Datagrams the kernel confirmed before the failure.
    pub sent: usize,
    /// Datagrams the flush offered.
    pub total: usize,
    /// The error that ended the flush.
    pub source: std::io::Error,
}

impl std::fmt::Display for BatchSendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} of {} datagrams sent before the socket failed: {}",
            self.sent, self.total, self.source
        )
    }
}

impl std::error::Error for BatchSendError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Send the datagrams to `to` without waiting, and return how many the
/// kernel took.
///
/// This is the I/O half of [`srtla_core::connection::SrtlaConnection::flush_batch`].
/// A full send buffer ends the flush early. Waiting for room would hold up every
/// other uplink, because one task serves them all.
///
/// Any other failure carries how many datagrams were sent first, so the caller
/// never has to claim a whole batch was delivered when only a prefix of it was.
pub fn send_all_datagrams(
    socket: &BatchUdpSocket,
    bufs: &[&[u8]],
    to: SocketAddr,
) -> Result<usize, BatchSendError> {
    let mut sent = 0;
    while sent < bufs.len() {
        match socket.send_batch(&bufs[sent..], to) {
            Ok(0) => break,
            Ok(n) => sent += n,
            Err(e) if is_send_buffer_full(&e) => break,
            // A signal interrupted the syscall before it queued anything.
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(source) => {
                return Err(BatchSendError {
                    sent,
                    total: bufs.len(),
                    source,
                });
            }
        }
    }
    Ok(sent)
}

/// `EWOULDBLOCK` when the socket's buffer is full, `ENOBUFS` when the interface
/// queue is.
fn is_send_buffer_full(e: &std::io::Error) -> bool {
    if e.kind() == std::io::ErrorKind::WouldBlock {
        return true;
    }
    #[cfg(unix)]
    {
        e.raw_os_error() == Some(libc::ENOBUFS)
    }
    #[cfg(not(unix))]
    false
}

#[cfg(test)]
mod tests {
    use std::io::{Error, ErrorKind};

    use super::is_send_buffer_full;

    #[test]
    fn only_a_full_buffer_leaves_the_link_alone() {
        assert!(is_send_buffer_full(&Error::from(ErrorKind::WouldBlock)));
        #[cfg(unix)]
        {
            assert!(is_send_buffer_full(&Error::from_raw_os_error(
                libc::ENOBUFS
            )));
            assert!(!is_send_buffer_full(&Error::from_raw_os_error(
                libc::ENETUNREACH
            )));
        }
    }
}
