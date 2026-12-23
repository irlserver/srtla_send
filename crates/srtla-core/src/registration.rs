use rand::RngCore;
use smallvec::SmallVec;
use srtla_protocol::*;
use tracing::{debug, info, warn};

/// What the shell has to do after a registration packet arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrationEvent {
    /// The handshake moved on. Send every uplink what
    /// [`SrtlaRegistrationManager::packet_for`] now returns for it.
    Advanced,
    /// Like `Advanced`, and the receiver created a new group. It has forgotten
    /// every uplink that was registered.
    NewGroup,
    /// The receiver registered this uplink.
    Reg3,
    /// The receiver refused this uplink's registration.
    RegErr,
    /// A registration packet that changes nothing. It is not a sign of life.
    Ignored,
}

/// Registration control frames carry no authentication, and the uplink sockets
/// are deliberately unconnected (accept-any-source, for C-reference and NAT
/// interop), so anything that can reach an uplink's source port can forge one.
/// The manager therefore accepts a REG3 or a REG_ERR only while the addressed
/// uplink genuinely has that phase of the handshake in flight; anything else is
/// counted here and reported to the shell as [`RegistrationEvent::Ignored`].
#[derive(Debug, Default, Clone, Copy)]
struct OutOfPhaseCounters {
    /// REG2 frames whose id does not echo our half.
    reg2: u64,
    reg3: u64,
    reg_err: u64,
}

/// How long to wait for a first answer before asking for a group without one.
const FIRST_ANSWER_TIMEOUT_MS: u64 = 2_000;

/// The group handshake.
///
/// Every uplink that the receiver does not answer sends a REG2 with the id we
/// have. If the receiver does not know that id, it answers REG_NGP, and the
/// first uplink to hear one asks for a new group with a REG1. The REG2 that
/// comes back carries the new id, and every uplink then registers with it.
///
/// So the main state is which uplink's REG1 is unanswered, and
/// [`Self::packet_for`] is the only place that decides what an uplink sends.
/// All first REG2s leave together, which makes the first REG_NGP the one from
/// the uplink with the lowest round trip.
///
/// A receiver may also stay silent instead of answering REG_NGP. Until the first
/// answer, one uplink therefore sends a REG1 after `FIRST_ANSWER_TIMEOUT_MS`
/// while the others keep asking, and an answer to any of them takes over.
pub struct SrtlaRegistrationManager {
    pub srtla_id: [u8; SRTLA_ID_LEN],
    /// The uplink whose REG1 is unanswered. Keyed by `SrtlaConnection::conn_id`,
    /// which survives any reordering of the shell's connection vector.
    pending_reg2_conn: Option<u64>,
    /// No REG_NGP starts a new group before this time. While a REG1 is
    /// unanswered it is also when we stop waiting. After a new group id it lets
    /// late answers to REG2s with the old id pass by. Acting on one of those
    /// would create a second group and split the bond.
    pending_timeout_at_ms: u64,
    /// The pending uplink has not sent its REG1 yet.
    reg1_unsent: bool,
    /// How many REG1s went out without any answer from the receiver.
    unasked_reg1s: usize,
    /// Whether the receiver has answered any registration yet.
    receiver_answered: bool,
    /// Registered uplinks the receiver answers. See [`Self::set_active_connections`].
    active_connections: usize,
    pub has_connected: bool,
    /// Uplinks we have built a REG2 for. A REG3 is honored only for a member,
    /// and the grant is ONE-SHOT: `handle_reg3` consumes it, so a duplicate or
    /// replayed REG3 is not a registration. The next REG2 grants another one.
    awaiting_reg3: SmallVec<u64, 4>,
    out_of_phase: OutOfPhaseCounters,
}

impl Default for SrtlaRegistrationManager {
    fn default() -> Self {
        Self::new()
    }
}

impl SrtlaRegistrationManager {
    pub fn new() -> Self {
        let mut id = [0u8; SRTLA_ID_LEN];
        rand::rng().fill_bytes(&mut id);
        Self {
            srtla_id: id,
            pending_reg2_conn: None,
            pending_timeout_at_ms: 0,
            reg1_unsent: false,
            unasked_reg1s: 0,
            receiver_answered: false,
            active_connections: 0,
            has_connected: false,
            awaiting_reg3: SmallVec::new(),
            out_of_phase: OutOfPhaseCounters::default(),
        }
    }

    /// Wind the handshake all the way back to its pre-REG1 state so the bond can
    /// register from scratch — used when the shell has repointed every uplink at
    /// a different receiver instance (whole-bond re-home).
    ///
    /// The receiver-issued half of `srtla_id` is discarded (it only ever meant
    /// something to the instance that minted it) but the sender's own half — the
    /// first half, the only part any receiver reads out of a REG1 — is **kept
    /// deliberately**. Receivers that derive their half deterministically from
    /// ours (HKDF over the client bytes) then reissue the identical `full_id`,
    /// so a load balancer tracking the bond by that id sees one continuous group
    /// across the move instead of a brand-new stream. A receiver that mints its
    /// half randomly is unaffected: it overwrites those bytes in its REG2
    /// exactly as it does for a first-time sender.
    ///
    /// The discarded half is re-randomized rather than zeroed, so the REG1 that
    /// follows is byte-for-byte the same *shape* a freshly started sender emits
    /// — the move must be indistinguishable on the wire from a new sender.
    ///
    /// Everything else is cleared, so the bond registers over the plain
    /// REG1/REG2/REG3 flow. `has_connected` survives. It records that this
    /// *process* has registered before, and it selects the shell's forwarding
    /// path: `handle_srt_datagram` uses the pre-registration link selection while it
    /// is false and the normal scheduler once it is true. Housekeeping also reads
    /// it to pick its log and error wording. Keeping it true across a re-home
    /// keeps the normal scheduler in use during the new handshake.
    pub fn reset_for_rehome(&mut self) {
        rand::rng().fill_bytes(&mut self.srtla_id[SRTLA_ID_LEN / 2..]);
        self.end_reg1_wait(0);
        self.receiver_answered = false;
        self.active_connections = 0;
        self.awaiting_reg3.clear();
    }

    /// Ask for a new group on this uplink.
    fn begin_reg1(&mut self, conn_id: u64, now_ms: u64) {
        self.pending_reg2_conn = Some(conn_id);
        self.pending_timeout_at_ms = now_ms + REG2_TIMEOUT * 1000;
        self.reg1_unsent = true;
    }

    /// Stop waiting for the answer to a REG1. No REG_NGP starts a new group
    /// before `ngp_from_ms`.
    fn end_reg1_wait(&mut self, ngp_from_ms: u64) {
        self.pending_reg2_conn = None;
        self.pending_timeout_at_ms = ngp_from_ms;
    }

    /// Arm the one-shot REG3 grant for `conn_id`.
    ///
    /// Sans-IO caveat: the manager builds packets and the shell transmits them,
    /// so the grant is armed when a REG2 is *queued*, not when it provably left
    /// the host (the fork this is ported from can gate on the send result). A
    /// REG2 the kernel then drops therefore leaves a grant armed for one
    /// handshake window — deliberately the liveness-safe direction: over-arming
    /// can only admit a REG3 for an uplink we did try to register, whereas
    /// under-arming would silently refuse a legitimate registration.
    fn arm_reg3_grant(&mut self, conn_id: u64) {
        if !self.awaiting_reg3.contains(&conn_id) {
            self.awaiting_reg3.push(conn_id);
        }
    }

    fn revoke_reg3_grant(&mut self, conn_id: u64) {
        self.awaiting_reg3.retain(|&id| id != conn_id);
    }

    /// What `conn_id` has to send to get registered: a REG2 with the group's id
    /// (which grants it a REG3), or the REG1 it owes. `None` while the answer to
    /// a REG1 is on its way, because that answer replaces the id.
    ///
    /// A REG1 is never repeated. A receiver answers a REG1 it has already served
    /// with REG_ERR, so a repeat within the round trip of a slow link would undo
    /// that link's registration.
    pub fn packet_for(&mut self, conn_id: u64) -> Option<[u8; SRTLA_TYPE_REG2_LEN]> {
        match self.pending_reg2_conn {
            Some(pending) if pending == conn_id => {
                std::mem::take(&mut self.reg1_unsent).then(|| {
                    info!("REG1 → uplink {conn_id:x}");
                    RegPacket::reg1(&self.srtla_id)
                })
            }
            Some(_) if self.receiver_answered => None,
            _ => {
                debug!("REG2 → uplink {conn_id:x}");
                self.arm_reg3_grant(conn_id);
                Some(RegPacket::reg2(&self.srtla_id))
            }
        }
    }

    /// The socket of `conn_id` did not take the packet from [`Self::packet_for`].
    /// Nothing will answer a REG1 that never left, so the next REG_NGP may start
    /// one on any uplink. A REG2 needs nothing, because the next tick repeats it.
    pub fn send_failed(&mut self, conn_id: u64) {
        if self.pending_reg2_conn == Some(conn_id) {
            self.end_reg1_wait(0);
        }
    }

    /// Whether the receiver has answered any registration since the start, or
    /// since the last [`Self::reset_for_rehome`].
    pub fn receiver_answered(&self) -> bool {
        self.receiver_answered
    }

    /// Whether an answer to `conn_id`'s REG1, or to its REG2 with a new id, may
    /// still be on its way. A new socket would throw it away.
    ///
    /// A receiver that has never answered does not count for a REG2, or an uplink
    /// that starts without coverage would keep a broken socket forever.
    pub fn is_answer_due(&self, conn_id: u64, now_ms: u64) -> bool {
        self.pending_reg2_conn == Some(conn_id)
            || (self.receiver_answered
                && now_ms < self.pending_timeout_at_ms
                && self.awaiting_reg3.contains(&conn_id))
    }

    pub fn process_registration_packet(
        &mut self,
        conn_id: u64,
        buf: &[u8],
        now_ms: u64,
    ) -> Option<RegistrationEvent> {
        match ControlPacket::packet_type(buf) {
            Some(SRTLA_TYPE_REG_NGP) => {
                debug!("REG_NGP from uplink {:x}", conn_id);
                Some(self.handle_reg_ngp(conn_id, now_ms))
            }
            Some(SRTLA_TYPE_REG2) => {
                debug!("REG2 from uplink {:x} (len={})", conn_id, buf.len());
                Some(self.handle_reg2(conn_id, buf, now_ms))
            }
            Some(SRTLA_TYPE_REG3) => {
                debug!("REG3 from uplink {:x}", conn_id);
                Some(self.handle_reg3(conn_id))
            }
            Some(SRTLA_TYPE_REG_ERR) => {
                debug!("REG_ERR from uplink {:x}", conn_id);
                Some(self.handle_reg_err(conn_id))
            }
            _ => None,
        }
    }

    /// Starts a new group unless an uplink works, or the last handshake step has
    /// not had its time: a REG_NGP then answers a REG2 with an older id. The REG1
    /// sent without any answer does not hold up the uplink that hears the first.
    fn handle_reg_ngp(&mut self, conn_id: u64, now_ms: u64) -> RegistrationEvent {
        let first_answer = !std::mem::replace(&mut self.receiver_answered, true);
        if self.active_connections > 0
            || self.pending_reg2_conn == Some(conn_id)
            || (!first_answer && now_ms < self.pending_timeout_at_ms)
        {
            debug!("REG_NGP from uplink {conn_id:x} ignored");
            return RegistrationEvent::Ignored;
        }
        self.begin_reg1(conn_id, now_ms);
        // The receiver does not know the id that these REG2s carried.
        self.awaiting_reg3.clear();
        RegistrationEvent::Advanced
    }

    fn handle_reg2(&mut self, conn_id: u64, buf: &[u8], now_ms: u64) -> RegistrationEvent {
        if self.pending_reg2_conn != Some(conn_id) || buf.len() < 2 + SRTLA_ID_LEN {
            return RegistrationEvent::Ignored;
        }
        // The first half is the nonce we sent in REG1, and every known
        // receiver echoes it. The uplink sockets accept any source, so a
        // REG2 without it is a forgery or a reply meant for another sender.
        let half = SRTLA_ID_LEN / 2;
        if buf[2..2 + half] != self.srtla_id[..half] {
            self.out_of_phase.reg2 = self.out_of_phase.reg2.saturating_add(1);
            self.log_out_of_phase(
                "REG2",
                "id does not echo our half",
                conn_id,
                self.out_of_phase.reg2,
            );
            return RegistrationEvent::Ignored;
        }
        self.srtla_id.copy_from_slice(&buf[2..2 + SRTLA_ID_LEN]);
        info!("REG2 from uplink {conn_id:x}: the receiver created our group");
        self.receiver_answered = true;
        self.end_reg1_wait(now_ms + REG3_TIMEOUT * 1000);
        RegistrationEvent::NewGroup
    }

    /// Accepts this REG3 only when it answers a REG2 this uplink actually
    /// has in flight. The grant is consumed on the way through, so a duplicate
    /// or replayed REG3 is rejected.
    ///
    /// A legitimate receiver only ever emits REG3 in reply to a REG2 from that
    /// exact source address, so the gate cannot reject a real one — including
    /// from a NAT-remapped receiver, since the grant is keyed on our uplink,
    /// not on the receiver's address.
    fn handle_reg3(&mut self, conn_id: u64) -> RegistrationEvent {
        if !self.awaiting_reg3.contains(&conn_id) {
            self.out_of_phase.reg3 = self.out_of_phase.reg3.saturating_add(1);
            self.log_out_of_phase(
                "REG3",
                "no matching registration in flight",
                conn_id,
                self.out_of_phase.reg3,
            );
            return RegistrationEvent::Ignored;
        }
        self.revoke_reg3_grant(conn_id);
        self.receiver_answered = true;
        self.has_connected = true;
        RegistrationEvent::Reg3
    }

    /// Accepts this REG_ERR only when it answers a handshake this uplink
    /// actually has in flight (awaiting REG2, or awaiting REG3).
    ///
    /// A forged 2-byte REG_ERR is the cheapest remote DoS against the sender:
    /// ungated, it force-disconnects an established, forwarding uplink and
    /// aborts an *unrelated* uplink's concurrent handshake. Phase-gating is a strictly
    /// better mitigation than rate-limiting: a real receiver only emits REG_ERR
    /// as a direct reply to a REG1/REG2 it just received from that address, so
    /// nothing legitimate is ever discarded, and a flood of forged ones is
    /// bounded at zero effect rather than "one teardown per rate-limit window".
    fn handle_reg_err(&mut self, conn_id: u64) -> RegistrationEvent {
        let awaiting_reg2 = self.pending_reg2_conn == Some(conn_id);
        let awaiting_reg3 = self.awaiting_reg3.contains(&conn_id);

        if !awaiting_reg2 && !awaiting_reg3 {
            self.out_of_phase.reg_err = self.out_of_phase.reg_err.saturating_add(1);
            self.log_out_of_phase(
                "REG_ERR",
                "no matching registration in flight",
                conn_id,
                self.out_of_phase.reg_err,
            );
            return RegistrationEvent::Ignored;
        }

        if awaiting_reg2 {
            debug!("REG_ERR for uplink {:x} while awaiting REG2", conn_id);
            self.end_reg1_wait(0);
        } else {
            debug!("REG_ERR for uplink {:x} while awaiting REG3", conn_id);
        }
        // An awaiting-REG3 REG_ERR revokes only its own grant.
        self.revoke_reg3_grant(conn_id);

        warn!("registration failed for connection {:x}", conn_id);
        RegistrationEvent::RegErr
    }

    /// Log the first rejection of each kind loudly, then drop to `debug!`: a
    /// spoofed flood must not turn into a log-amplification DoS of its own.
    fn log_out_of_phase(&self, kind: &str, reason: &str, conn_id: u64, count: u64) {
        if count == 1 {
            warn!(
                "{} for uplink {:x} ignored: {} (further out-of-phase frames logged at debug)",
                kind, conn_id, reason
            );
        } else {
            debug!(
                "{} for uplink {:x} ignored: {} ({} so far)",
                kind, conn_id, reason, count
            );
        }
    }

    /// The number of registered uplinks that the receiver answers, counted by
    /// the shell on every housekeeping tick. While it is above zero the group
    /// exists, so a REG_NGP does not start a new one.
    pub fn set_active_connections(&mut self, count: usize) {
        if count > self.active_connections {
            info!("connection established (active={count})");
        } else if count < self.active_connections {
            info!("connection(s) lost - active connections: {count}");
        }
        self.active_connections = count;
    }

    /// Give up on a REG1 that was not answered in time. If the receiver has not
    /// answered anything yet, send one without being asked, on the next of
    /// `uplinks` each time, because the first may have no coverage.
    pub fn check_timeouts(&mut self, uplinks: &[u64], now_ms: u64) {
        if let Some(conn_id) = self.pending_reg2_conn
            && now_ms >= self.pending_timeout_at_ms
        {
            warn!(
                "uplink {conn_id:x} got no answer to its REG1 within {} s",
                REG2_TIMEOUT
            );
            self.end_reg1_wait(0);
        }
        if self.receiver_answered || self.pending_reg2_conn.is_some() || uplinks.is_empty() {
            return;
        }
        if self.pending_timeout_at_ms == 0 {
            self.pending_timeout_at_ms = now_ms + FIRST_ANSWER_TIMEOUT_MS;
        } else if now_ms >= self.pending_timeout_at_ms {
            warn!("no answer from the receiver yet, sending a REG1 anyway");
            self.begin_reg1(uplinks[self.unasked_reg1s % uplinks.len()], now_ms);
            self.unasked_reg1s += 1;
        }
    }

    /// Forget the uplinks the shell removed, so an unanswered REG1 on one of
    /// them does not hold up the others and a grant cannot outlive its link.
    pub fn forget_connections(&mut self, removed: &[u64]) {
        if self
            .pending_reg2_conn
            .is_some_and(|id| removed.contains(&id))
        {
            self.end_reg1_wait(0);
        }
        self.awaiting_reg3.retain(|id| !removed.contains(id));
    }
}

// Test-only accessor methods for controlled field access. Gated on
// `test-internals` (not just `test`) so the parent srtla_send crate can reach
// them from its own cross-crate registration tests.
#[cfg(any(test, feature = "test-internals"))]
#[allow(dead_code)]
impl SrtlaRegistrationManager {
    pub fn srtla_id(&self) -> &[u8; SRTLA_ID_LEN] {
        &self.srtla_id
    }

    pub fn active_connections(&self) -> usize {
        self.active_connections
    }

    pub fn has_connected(&self) -> bool {
        self.has_connected
    }

    pub fn pending_reg2_conn(&self) -> Option<u64> {
        self.pending_reg2_conn
    }

    pub fn pending_timeout_at_ms(&self) -> u64 {
        self.pending_timeout_at_ms
    }

    /// REG2 frames rejected because their id does not echo our half.
    pub fn out_of_phase_reg2(&self) -> u64 {
        self.out_of_phase.reg2
    }

    /// REG3 frames rejected by the phase gate.
    pub fn out_of_phase_reg3(&self) -> u64 {
        self.out_of_phase.reg3
    }

    /// REG_ERR frames rejected by the phase gate.
    pub fn out_of_phase_reg_err(&self) -> u64 {
        self.out_of_phase.reg_err
    }

    pub fn is_awaiting_reg3(&self, conn_id: u64) -> bool {
        self.awaiting_reg3.contains(&conn_id)
    }
}
