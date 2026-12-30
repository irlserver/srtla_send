//! Two-link simulations of a path that dies while its link stays registered.
//!
//! The unit tests in `stall_deselect_tests` set a link's backlog and proof
//! stamps by hand. These drive the real sender logic with a small model of
//! the rest of the system instead, because the failure they guard against
//! only shows up in the interplay: NAKs and cumulative SRT ACKs that reach the
//! sender over the healthy link keep draining the dead link's packet log, so
//! its in-flight count never builds the backlog the stall guard used to
//! require, and the scheduler kept feeding the dead path for as long as the
//! link stayed registered.
//!
//! The sender side is production code on a simulated clock: link choice with
//! the best-path override for retransmits (`choose_link`), the 15 ms send
//! batching, duplicate probes on held-out links, the sequence tracker, ACK and
//! NAK dispatch (`apply_link_feedback`) and the 1 s housekeeping tick.
//!
//! The model follows `srtla_rec` and a live-mode SRT receiver:
//! - every data packet a link delivers counts toward that link's SRTLA ACK,
//!   sent back on the same link after every tenth one;
//! - keepalives are echoed on the link they arrived on;
//! - SRT ACKs (cumulative, every 10 ms) are broadcast on every link the
//!   receiver still has registered, including one whose inbound path is dead;
//! - NAKs go out on the link that delivered most recently, once on gap
//!   detection and again every 50 ms while the packet is still missing;
//! - a packet still missing when its 2000 ms latency budget runs out is
//!   dropped by the receiver. Those drops are what freezes the picture.
//!
//! Return paths can carry random extra delay, separately for keepalive echoes
//! and for the receiver's ACKs. With unequal round trips that reproduces the
//! race real links run: the broadcast SRT ACK over the faster path prunes the
//! slower link's packets before that link's own SRTLA ACK arrives. A link can
//! also have a capacity, which queues (and past `queue_ms` drops) what is sent on
//! it, so a faster link cannot take the whole stream.
//!
//! Loss and jitter use a fixed-seed generator so every run is identical.

#[cfg(test)]
mod tests {
    use std::cmp::Reverse;
    use std::collections::{BTreeMap, BinaryHeap, HashMap};

    use smallvec::SmallVec;
    use srtla_core::connection::{
        IN_FLIGHT_CAP_MIN_PACKETS, SrtlaConnection, SrtlaIncoming, TickSignals,
    };
    use srtla_core::mode::SchedulingMode;
    use srtla_core::selection::classifier::WeakLinkFilter;
    use srtla_core::selection::link_cc::LinkCcController;
    use srtla_core::utils::now_ms;

    use crate::config::ConfigSnapshot;
    use crate::sender::{SequenceTracker, apply_link_feedback, choose_link};
    use crate::test_helpers::create_test_connections;

    /// SRT receive latency, as CeraUI configures it.
    const LATENCY_MS: u64 = 2000;
    /// CeraUI's `--conn-timeout-ms`.
    const CONN_TIMEOUT_MS: u64 = 15_000;
    /// `srtla_rec` forgets a link after 10 s of silence, checked every 3 s.
    const RECEIVER_CONN_TIMEOUT_MS: u64 = 11_000;
    const SRT_ACK_PERIOD_MS: u64 = 10;
    const NAK_REPORT_PERIOD_MS: u64 = 50;
    const RECV_ACK_INT: usize = 10;
    /// `HOUSEKEEPING_INTERVAL_MS` in the sender loop.
    const HOUSEKEEPING_MS: u64 = 1000;

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum PathState {
        /// Delivers both ways, each direction losing `loss_permille` packets.
        Alive { loss_permille: u32 },
        /// Nothing from the sender reaches the receiver, but the receiver's
        /// own packets (SRT ACK broadcasts) still reach the sender until the
        /// receiver times the link out. This is a cut on the receiver's input,
        /// or an uplink that only fails outbound.
        DeadInbound,
        /// Nothing gets through in either direction: an AP that vanished
        /// without a deauth, or an upstream that went dark.
        Blackhole,
        /// Keepalives pass both ways and every data packet is lost, as on a
        /// path that drops large packets.
        DropsData,
    }

    #[derive(Clone, Copy)]
    struct Step {
        at_ms: u64,
        link: usize,
        state: PathState,
    }

    #[derive(Debug)]
    enum Ev {
        Arrive { link: usize, seq: u32 },
        KeepaliveArrive { link: usize, pkt: Vec<u8> },
        SrtlaAck { link: usize, seqs: Vec<u32> },
        KeepaliveEcho { link: usize, pkt: Vec<u8> },
        SrtAck { link: usize, last_acked: u32 },
        Nak { link: usize, seq: u32 },
    }

    struct Rng(u64);
    impl Rng {
        fn permille(&mut self) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % 1000) as u32
        }
    }

    #[derive(Default, Debug)]
    struct Outcome {
        /// Simulated ms from the first cut until the dead link was held out.
        gated_after_ms: Option<u64>,
        /// Payload packets (new or retransmit, not probe) put on the cut link while it
        /// was cut.
        payload_into_dead_path: u64,
        /// Of those, sent after it was first held out: new packets and SRT
        /// retransmits.
        fresh_after_gate: u64,
        retransmits_after_gate: u64,
        /// Packets the receiver had to drop because they missed the latency.
        receiver_drops: u64,
        /// Simulated ms from the path's recovery until it was readmitted.
        readmitted_after_ms: Option<u64>,
        stall_gate_events: u64,
        /// Simulated ms from the cut to the last payload packet (new or
        /// retransmit, not probe) put on the cut link before it healed.
        last_payload_after_cut_ms: Option<u64>,
        /// Payload packets put on the cut link more than 5 s after the cut.
        payload_after_5s: u64,
        /// Simulated ms from the path's recovery to the first payload packet
        /// put on it, and how many it got from then on.
        payload_after_heal_ms: Option<u64>,
        payload_after_heal: u64,
    }

    struct Sim<const N: usize = 2> {
        conns: SmallVec<SrtlaConnection, 4>,
        classic: bool,
        rtt_ms: [u64; N],
        state: [PathState; N],
        /// Packets per second each link can carry; 0 = unlimited.
        cap_pps: [u64; N],
        /// A capacity-limited link drops what would wait longer than this.
        queue_ms: [f64; N],
        /// Find late and lossy links, as the sender loop does once a second.
        classifier: WeakLinkFilter,
        link_cc: LinkCcController,
        latency_ms: u64,
        /// The encoder ignores a loss report this soon after it resent the packet,
        /// as libsrt does for one round trip.
        resend_gap_ms: u64,
        resent_at: HashMap<u32, u64>,
        link_free_at: [f64; N],
        last_arrival: [u64; N],
        rng: Rng,
        events: BinaryHeap<Reverse<(u64, u64)>>,
        payloads: HashMap<u64, Ev>,
        next_ev: u64,
        // Sender side.
        tracker: SequenceTracker,
        next_seq: u32,
        last_idx: Option<usize>,
        // Receiver side.
        first_sent: BTreeMap<u32, u64>,
        missing: BTreeMap<u32, u64>,
        received_upto: u32,
        max_seen: Option<u32>,
        recv_batch: [Vec<u32>; N],
        last_active_link: usize,
        receiver_drops: u64,
        /// Extra random delay (0..=n ms) on keepalive echoes and on the
        /// receiver's ACKs, per packet.
        echo_jitter_ms: u64,
        ack_jitter_ms: u64,
        /// Per-link payload packets sent, ms spent held out (latched or
        /// pulled), and worst rejoin backoff seen.
        payload_sent: [u64; N],
        held_out_ms: [u64; N],
        max_backoff: [u32; N],
        /// Longest a link went without delivery proof after the first 5 s.
        max_proof_age_ms: [u64; N],
        /// Set once the watched link has been held out during a cut.
        watch_gated: bool,
        watch_cut: bool,
        watch: usize,
        fresh_after_gate: u64,
        retransmits_after_gate: u64,
        cut_started: u64,
        /// When the watched link healed, `None` before.
        healed_at: Option<u64>,
        first_payload_after_heal_ms: Option<u64>,
        payload_after_heal: u64,
        last_payload_after_cut_ms: Option<u64>,
        dead_payload_ms: Vec<u64>,
        /// Per link, a window (simulated ms from the start, end exclusive) in
        /// which the receiver's SRTLA ACKs on that link are lost while
        /// everything else on it gets through.
        srtla_ack_gap: [Option<(u64, u64)>; N],
        /// Per link, a window in which nothing the receiver sends back on
        /// that link arrives (SRTLA ACKs, keepalive echoes, SRT ACK and NAK
        /// reports), while what the sender puts on it still gets through.
        return_gap: [Option<(u64, u64)>; N],
        /// Per link, each hold-out as (start, end) in simulated ms from the
        /// start; `None` while it lasts.
        gate_spans: [Vec<(u64, Option<u64>)>; N],
        t0: u64,
        /// Payload comes in one burst every this many ms, as an encoder hands
        /// over a frame at a time. 0 spreads it evenly.
        burst_ms: u64,
        /// Changes to a link's round trip (a handover) as (ms, link, rtt).
        rtt_steps: Vec<(u64, usize, u64)>,
        /// Changes to a link's capacity as (ms, link, packets/s).
        cap_steps: Vec<(u64, usize, u64)>,
        /// Distinct sequences the receiver got, and how many of its arrivals
        /// came after a later sequence had already arrived.
        delivered: std::collections::HashSet<u32>,
        reordered: u64,
        arrivals: u64,
        /// First ms (from the start) each link was weak for delay.
        delay_weak_at: [Option<u64>; N],
        /// Size of a data packet. 16 bytes keeps the bond under the weak-link
        /// classifier's throughput floor, so it never runs; 1316 is a real
        /// SRT packet, and the classifier judges every link.
        packet_bytes: usize,
    }

    impl<const N: usize> Sim<N> {
        fn new(rtt_ms: [u64; N], seed: u64) -> Self {
            let rt = tokio::runtime::Runtime::new().unwrap();
            let conns = rt.block_on(create_test_connections(N));
            Self {
                conns,
                classic: false,
                rtt_ms,
                state: [PathState::Alive { loss_permille: 0 }; N],
                cap_pps: [0; N],
                queue_ms: [300.0; N],
                classifier: WeakLinkFilter::new(),
                link_cc: LinkCcController::new(),
                latency_ms: LATENCY_MS,
                resend_gap_ms: 0,
                resent_at: HashMap::new(),
                link_free_at: [0.0; N],
                last_arrival: [0; N],
                rng: Rng(seed),
                events: BinaryHeap::new(),
                payloads: HashMap::new(),
                next_ev: 0,
                tracker: SequenceTracker::new(),
                next_seq: 0,
                last_idx: None,
                first_sent: BTreeMap::new(),
                missing: BTreeMap::new(),
                received_upto: 0,
                max_seen: None,
                recv_batch: std::array::from_fn(|_| Vec::new()),
                last_active_link: 0,
                receiver_drops: 0,
                echo_jitter_ms: 0,
                ack_jitter_ms: 0,
                payload_sent: [0; N],
                held_out_ms: [0; N],
                max_backoff: [0; N],
                max_proof_age_ms: [0; N],
                watch_gated: false,
                watch_cut: false,
                watch: 0,
                fresh_after_gate: 0,
                retransmits_after_gate: 0,
                cut_started: 0,
                healed_at: None,
                first_payload_after_heal_ms: None,
                payload_after_heal: 0,
                last_payload_after_cut_ms: None,
                dead_payload_ms: Vec::new(),
                srtla_ack_gap: [None; N],
                return_gap: [None; N],
                gate_spans: std::array::from_fn(|_| Vec::new()),
                t0: 0,
                burst_ms: 0,
                rtt_steps: Vec::new(),
                cap_steps: Vec::new(),
                delivered: std::collections::HashSet::new(),
                reordered: 0,
                arrivals: 0,
                delay_weak_at: [None; N],
                packet_bytes: 16,
            }
        }

        fn config(&self) -> ConfigSnapshot {
            ConfigSnapshot {
                mode: if self.classic {
                    SchedulingMode::Classic
                } else {
                    SchedulingMode::Enhanced
                },
                quality_enabled: !self.classic,
                conn_timeout_ms: CONN_TIMEOUT_MS,
                negotiated_latency_ms: self.latency_ms as u32,
                ..ConfigSnapshot::default()
            }
        }

        fn schedule(&mut self, at: u64, ev: Ev) {
            self.next_ev += 1;
            self.payloads.insert(self.next_ev, ev);
            self.events.push(Reverse((at, self.next_ev)));
        }

        fn jitter(&mut self, max_ms: u64) -> u64 {
            if max_ms == 0 {
                0
            } else {
                self.rng.permille() as u64 % (max_ms + 1)
            }
        }

        /// One-way delay back to the sender on `link` for a receiver ACK.
        fn ack_delay(&mut self, link: usize) -> u64 {
            self.rtt_ms[link] / 2 + self.jitter(self.ack_jitter_ms)
        }

        /// Whether one packet makes it from sender to receiver on `link`.
        fn forward_ok(&mut self, link: usize, data: bool) -> bool {
            match self.state[link] {
                PathState::DropsData => !data,
                PathState::Alive { loss_permille } => self.rng.permille() >= loss_permille,
                _ => false,
            }
        }

        /// Whether one packet makes it from receiver to sender on `link`.
        fn return_ok(&mut self, link: usize, now: u64) -> bool {
            let ms = now.saturating_sub(self.t0);
            if self.return_gap[link].is_some_and(|(from, to)| (from..to).contains(&ms)) {
                return false;
            }
            match self.state[link] {
                PathState::Alive { loss_permille } => self.rng.permille() >= loss_permille,
                PathState::DeadInbound => {
                    now.saturating_sub(self.last_arrival[link]) < RECEIVER_CONN_TIMEOUT_MS
                }
                PathState::Blackhole => false,
                PathState::DropsData => true,
            }
        }

        /// When a packet sent on `link` now reaches the receiver, or `None`
        /// if the link loses it or its queue is full.
        fn forward_arrival(&mut self, link: usize, now: u64, data: bool) -> Option<u64> {
            let mut leave = now as f64;
            if self.cap_pps[link] > 0 {
                let start = self.link_free_at[link].max(now as f64);
                if start - now as f64 > self.queue_ms[link] {
                    return None;
                }
                self.link_free_at[link] = start + 1000.0 / self.cap_pps[link] as f64;
                leave = start;
            }
            if !self.forward_ok(link, data) {
                return None;
            }
            Some(leave.ceil() as u64 + self.rtt_ms[link] / 2)
        }

        fn data_packet(&self, seq: u32, retransmit: bool) -> Vec<u8> {
            let mut pkt = vec![0u8; self.packet_bytes];
            pkt[..4].copy_from_slice(&seq.to_be_bytes());
            if retransmit {
                srtla_protocol::SrtData::set_retransmit(&mut pkt);
            }
            pkt
        }

        /// Drain `link`'s send batch onto the wire.
        fn flush(&mut self, link: usize, now: u64) {
            let batch = self.conns[link].take_batch(now);
            for data in &batch {
                let Some(seq) = srtla_protocol::SrtData::sequence_number(data) else {
                    continue;
                };
                if let Some(at) = self.forward_arrival(link, now, true) {
                    self.schedule(at, Ev::Arrive { link, seq });
                }
            }
        }

        /// Route one payload packet the way the shell does: choose a link
        /// (retransmits get the best-path override), queue it, and queue a
        /// duplicate probe on each held-out link when its cadence is due.
        fn send_payload(&mut self, now: u64, cfg: &ConfigSnapshot, seq: u32, rtx: bool) -> usize {
            let lost_on = if rtx {
                self.tracker.get(seq, now)
            } else {
                None
            };
            let idx = choose_link(&mut self.conns, self.last_idx, now, cfg, rtx, lost_on)
                .expect("a link is always selectable");
            self.last_idx = Some(idx);
            let pkt = self.data_packet(seq, rtx);
            self.tracker.insert(seq, self.conns[idx].conn_id, now);
            self.payload_sent[idx] += 1;
            if idx == self.watch && self.watch_cut {
                self.last_payload_after_cut_ms = Some(now - self.cut_started);
                self.dead_payload_ms.push(now - self.cut_started);
            }
            if idx == self.watch
                && let Some(healed) = self.healed_at
            {
                self.first_payload_after_heal_ms.get_or_insert(now - healed);
                self.payload_after_heal += 1;
            }
            if idx == self.watch && self.watch_cut && self.watch_gated {
                if rtx {
                    self.retransmits_after_gate += 1;
                } else {
                    self.fresh_after_gate += 1;
                }
            }
            if self.conns[idx].queue_data_packet(&pkt, Some(seq), now) {
                self.flush(idx, now);
            }
            for i in 0..self.conns.len() {
                if i == idx {
                    continue;
                }
                let pkt = self.data_packet(seq, false);
                if self.conns[i].maybe_queue_probe_packet(&pkt, seq, now) == Some(true) {
                    self.flush(i, now);
                }
            }
            idx
        }

        fn feedback(&mut self, link: usize, now: u64, incoming: SrtlaIncoming) {
            self.conns[link].last_received = Some(now);
            let classic = self.classic;
            apply_link_feedback(
                link,
                &mut self.conns,
                &self.tracker,
                classic,
                &incoming,
                now,
            );
        }

        fn receiver_tick(&mut self, now: u64, ms: u64) {
            // Latency deadline: a packet still missing is dropped for good.
            let late: Vec<u32> = self
                .missing
                .keys()
                .copied()
                .filter(|s| self.first_sent[s] + self.latency_ms <= now)
                .collect();
            for s in late {
                self.missing.remove(&s);
                self.receiver_drops += 1;
            }
            self.advance_cumulative();
            if ms.is_multiple_of(SRT_ACK_PERIOD_MS) && self.received_upto > 0 {
                let last_acked = self.received_upto - 1;
                for link in 0..N {
                    if self.return_ok(link, now) {
                        let at = now + self.ack_delay(link);
                        self.schedule(at, Ev::SrtAck { link, last_acked });
                    }
                }
            }
            if ms.is_multiple_of(NAK_REPORT_PERIOD_MS) {
                let link = self.last_active_link;
                let due: Vec<u32> = self
                    .missing
                    .iter()
                    .filter(|(_, last)| now.saturating_sub(**last) >= NAK_REPORT_PERIOD_MS)
                    .map(|(s, _)| *s)
                    .collect();
                for s in due {
                    self.missing.insert(s, now);
                    if self.return_ok(link, now) {
                        let at = now + self.ack_delay(link);
                        self.schedule(at, Ev::Nak { link, seq: s });
                    }
                }
            }
        }

        fn advance_cumulative(&mut self) {
            let Some(max) = self.max_seen else { return };
            while self.received_upto <= max && !self.missing.contains_key(&self.received_upto) {
                self.received_upto += 1;
            }
        }

        fn on_arrive(&mut self, now: u64, link: usize, seq: u32) {
            self.arrivals += 1;
            if self.max_seen.is_some_and(|max| seq < max) {
                self.reordered += 1;
            }
            self.delivered.insert(seq);
            self.last_arrival[link] = now;
            self.last_active_link = link;
            self.recv_batch[link].push(seq);
            if self.recv_batch[link].len() == RECV_ACK_INT {
                let seqs = std::mem::take(&mut self.recv_batch[link]);
                let ms = now - self.t0;
                let gap =
                    self.srtla_ack_gap[link].is_some_and(|(from, to)| (from..to).contains(&ms));
                if self.return_ok(link, now) && !gap {
                    let at = now + self.ack_delay(link);
                    self.schedule(at, Ev::SrtlaAck { link, seqs });
                }
            }
            match self.max_seen {
                Some(max) if seq <= max => {
                    self.missing.remove(&seq);
                }
                prev => {
                    let from = prev.map_or(0, |m| m + 1);
                    for gap in from..seq {
                        if seq.saturating_sub(gap) < 4096 && !self.missing.contains_key(&gap) {
                            self.missing.insert(gap, now);
                            if self.return_ok(link, now) {
                                let at = now + self.ack_delay(link);
                                self.schedule(at, Ev::Nak { link, seq: gap });
                            }
                        }
                    }
                    self.max_seen = Some(seq);
                }
            }
        }

        fn deliver(&mut self, now: u64, cfg: &ConfigSnapshot, ev: Ev) {
            match ev {
                Ev::Arrive { link, seq } => self.on_arrive(now, link, seq),
                Ev::KeepaliveArrive { link, pkt } => {
                    self.last_arrival[link] = now;
                    if self.return_ok(link, now) {
                        let at = now + self.rtt_ms[link] / 2 + self.jitter(self.echo_jitter_ms);
                        self.schedule(at, Ev::KeepaliveEcho { link, pkt });
                    }
                }
                Ev::SrtlaAck { link, seqs } => {
                    let incoming = SrtlaIncoming {
                        srtla_ack_numbers: SmallVec::from_slice_copy(&seqs),
                        read_any: true,
                        ..Default::default()
                    };
                    self.feedback(link, now, incoming);
                }
                Ev::KeepaliveEcho { link, pkt } => {
                    self.conns[link].last_received = Some(now);
                    self.conns[link].handle_keepalive_echo(&pkt, now);
                }
                Ev::SrtAck { link, last_acked } => {
                    // The wire field names the first sequence still owed.
                    let incoming = SrtlaIncoming {
                        ack_numbers: smallvec::smallvec![last_acked + 1],
                        read_any: true,
                        ..Default::default()
                    };
                    self.feedback(link, now, incoming);
                }
                Ev::Nak { link, seq } => {
                    let incoming = SrtlaIncoming {
                        nak_numbers: smallvec::smallvec![seq],
                        read_any: true,
                        ..Default::default()
                    };
                    self.feedback(link, now, incoming);
                    let recent = self
                        .resent_at
                        .get(&seq)
                        .is_some_and(|at| now - at < self.resend_gap_ms);
                    if self.missing.contains_key(&seq) && !recent {
                        self.resent_at.insert(seq, now);
                        self.send_payload(now, cfg, seq, true);
                    }
                }
            }
        }

        /// The sender's 1 s housekeeping tick, as far as it touches the links:
        /// keepalives (and the extra one an RTT measurement asks for), window
        /// recovery and phase transitions.
        fn housekeeping(&mut self, now: u64) {
            for link in 0..self.conns.len() {
                let mut kas = Vec::new();
                if self.conns[link].needs_keepalive(now) {
                    kas.push(self.conns[link].keepalive_packet(now).to_vec());
                }
                if self.conns[link].needs_rtt_measurement(now) {
                    kas.push(self.conns[link].keepalive_packet(now).to_vec());
                }
                for pkt in kas {
                    if let Some(at) = self.forward_arrival(link, now, false) {
                        self.schedule(at, Ev::KeepaliveArrive { link, pkt });
                    }
                }
                if !self.classic {
                    self.conns[link].perform_window_recovery(now);
                }
                self.conns[link].calculate_bitrate(now);
                self.conns[link].update_phase(now);
            }
            let verdicts = self
                .classifier
                .classify(&self.conns, self.latency_ms as u32, now)
                .per_link;
            let link_cc = self.link_cc.tick_all(&self.conns, now);
            for conn in self.conns.iter_mut() {
                let verdict = verdicts.iter().find(|v| v.conn_id == conn.conn_id);
                conn.apply_tick_signals(TickSignals {
                    weak: verdict.is_some_and(|v| v.weak),
                    weak_for_delay: verdict.is_some_and(|v| v.reason.is_delay()),
                    loss_degraded: link_cc
                        .get(&conn.conn_id)
                        .is_some_and(|cc| cc.loss_degraded),
                    ..TickSignals::default()
                });
            }
        }

        /// Run `duration_ms` at `rate_pps` payload packets per second.
        /// `watch` is the link whose cut/recovery the outcome describes.
        fn run(
            &mut self,
            rate_pps: u64,
            duration_ms: u64,
            steps: &[Step],
            watch: usize,
        ) -> Outcome {
            let cfg = self.config();
            self.watch = watch;
            let t0 = now_ms() + 1_000;
            self.t0 = t0;
            for c in self.conns.iter_mut() {
                c.last_received = Some(t0);
            }
            let cut_at = steps
                .iter()
                .find(|s| s.link == watch && !matches!(s.state, PathState::Alive { .. }))
                .map(|s| s.at_ms);
            let heal_at = steps
                .iter()
                .find(|s| {
                    s.link == watch
                        && cut_at.is_some_and(|c| s.at_ms > c)
                        && matches!(s.state, PathState::Alive { .. })
                })
                .map(|s| s.at_ms);
            let mut out = Outcome::default();
            let mut sent_acc: u64 = 0;
            for ms in 0..duration_ms {
                let now = t0 + ms;
                for s in steps.iter().filter(|s| s.at_ms == ms) {
                    self.state[s.link] = s.state;
                }
                for &(at, link, rtt) in &self.rtt_steps.clone() {
                    if at == ms {
                        self.rtt_ms[link] = rtt;
                    }
                }
                for &(at, link, cap) in &self.cap_steps.clone() {
                    if at == ms {
                        self.cap_pps[link] = cap;
                    }
                }
                for l in 0..N {
                    if self.delay_weak_at[l].is_none() && self.conns[l].weak_for_delay {
                        self.delay_weak_at[l] = Some(ms);
                    }
                }
                self.watch_cut = cut_at.is_some_and(|c| ms >= c) && heal_at.is_none_or(|h| ms < h);
                if cut_at == Some(ms) {
                    self.cut_started = now;
                }
                if heal_at == Some(ms) {
                    self.healed_at = Some(now);
                }
                while let Some(Reverse((at, id))) = self.events.peek().copied() {
                    if at > now {
                        break;
                    }
                    self.events.pop();
                    let ev = self.payloads.remove(&id).unwrap();
                    self.deliver(now, &cfg, ev);
                }
                if ms % HOUSEKEEPING_MS == HOUSEKEEPING_MS / 2 {
                    self.housekeeping(now);
                }
                sent_acc += rate_pps;
                let due = self.burst_ms == 0 || ms % self.burst_ms == 0;
                while due && sent_acc >= 1000 {
                    sent_acc -= 1000;
                    let seq = self.next_seq;
                    self.next_seq += 1;
                    self.first_sent.insert(seq, now);
                    self.send_payload(now, &cfg, seq, false);
                }
                for link in 0..N {
                    if self.conns[link].needs_batch_flush(now) {
                        self.flush(link, now);
                    }
                }
                self.receiver_tick(now, ms);
                for l in 0..N {
                    let gated = self.conns[l].is_stall_gated();
                    if gated {
                        self.held_out_ms[l] += 1;
                    }
                    match self.gate_spans[l].last_mut() {
                        Some((_, end @ None)) if !gated => *end = Some(ms),
                        Some((_, None)) => {}
                        _ if gated => self.gate_spans[l].push((ms, None)),
                        _ => {}
                    }
                    self.max_backoff[l] =
                        self.max_backoff[l].max(self.conns[l].stall_rejoin_backoff());
                    let proof = self.conns[l].last_ack_or_rtt_sample_ms;
                    if ms > 5_000 && proof != 0 {
                        self.max_proof_age_ms[l] = self.max_proof_age_ms[l].max(now - proof);
                    }
                }
                let gated = self.conns[watch].is_stall_gated();
                if self.watch_cut && gated {
                    self.watch_gated = true;
                }
                if let Some(c) = cut_at
                    && ms >= c
                    && out.gated_after_ms.is_none()
                    && gated
                {
                    out.gated_after_ms = Some(ms - c);
                }
                if let Some(h) = heal_at
                    && ms >= h
                    && out.readmitted_after_ms.is_none()
                    && !gated
                {
                    out.readmitted_after_ms = Some(ms - h);
                }
            }
            out.payload_into_dead_path = self.dead_payload_ms.len() as u64;
            out.payload_after_heal_ms = self.first_payload_after_heal_ms;
            out.payload_after_heal = self.payload_after_heal;
            out.last_payload_after_cut_ms = self.last_payload_after_cut_ms;
            out.payload_after_5s =
                self.dead_payload_ms.iter().filter(|&&t| t > 5_000).count() as u64;
            out.fresh_after_gate = self.fresh_after_gate;
            out.retransmits_after_gate = self.retransmits_after_gate;
            out.receiver_drops = self.receiver_drops;
            out.stall_gate_events = self.conns[watch].stall_gate_events();
            out
        }

        fn share(&self, link: usize) -> f64 {
            self.payload_sent[link] as f64 / self.payload_sent.iter().sum::<u64>() as f64
        }
    }

    /// A 30 s outage of link 0, as in the field runs.
    fn cut_and_heal(state: PathState) -> Vec<Step> {
        vec![
            Step {
                at_ms: 20_000,
                link: 0,
                state,
            },
            Step {
                at_ms: 50_000,
                link: 0,
                state: PathState::Alive { loss_permille: 0 },
            },
        ]
    }

    /// Both links lossy from 5 s on.
    fn lossy(loss_permille: [u32; 2]) -> Vec<Step> {
        (0..2)
            .map(|link| Step {
                at_ms: 5_000,
                link,
                state: PathState::Alive {
                    loss_permille: loss_permille[link],
                },
            })
            .collect()
    }

    /// Keepalive echoes up to 20 ms late, receiver ACKs up to 10 ms late.
    fn jittered<const N: usize>(rtts: [u64; N], seed: u64) -> Sim<N> {
        let mut sim = Sim::new(rtts, seed);
        sim.echo_jitter_ms = 20;
        sim.ack_jitter_ms = 10;
        sim
    }

    /// Payload rates from the field runs (0.3 to 1 Mbit/s of 1316-byte
    /// packets is about 30 to 95 packets/s) and above.
    const RATES_PPS: [u64; 3] = [30, 100, 400];

    fn assert_never_held_out<const N: usize>(sim: &Sim<N>, what: &str) {
        assert_eq!(
            sim.held_out_ms,
            [0; N],
            "{what}: a live link was held out (latch or pull) for {:?} ms, {:?} latches",
            sim.held_out_ms,
            sim.conns
                .iter()
                .map(|c| c.stall_gate_events())
                .collect::<Vec<_>>()
        );
    }

    // --- A dead path ---

    /// Rates at which the dead link stops getting payload within the
    /// staleness floor: about 0.7 Mbit/s and up. Below, the count of 50
    /// unproven packets takes longer to fill (see the low-rate test).
    const FIELD_RATES_PPS: [u64; 3] = [67, 100, 400];

    /// The cut link stopped getting payload within `bound_ms` of the cut. A
    /// link the scheduler had (nearly) stopped using passes trivially.
    /// A slow stream fills a dead link up to its in-flight cap, and it gets nothing
    /// more. That can be too few packets for the stall guard to hold it out.
    fn stopped_when_full(out: &Outcome) -> bool {
        out.payload_into_dead_path <= IN_FLIGHT_CAP_MIN_PACKETS as u64 + 1
    }

    fn assert_fed_at_most(out: &Outcome, bound_ms: u64, what: &str) {
        if let Some(last) = out.last_payload_after_cut_ms {
            assert!(
                last <= bound_ms || stopped_when_full(out),
                "{what}: the dead link still got payload {last} ms after the cut, {out:?}"
            );
        }
    }

    #[test]
    fn a_path_that_dies_inbound_stops_getting_payload_within_1600_ms() {
        for rate in FIELD_RATES_PPS {
            let mut sim = Sim::new([7, 7], 0x5eed_0001 ^ rate);
            let out = sim.run(rate, 70_000, &cut_and_heal(PathState::DeadInbound), 0);
            assert!(
                out.gated_after_ms.is_some() || stopped_when_full(&out),
                "{rate} pkt/s: {out:?}"
            );
            assert_fed_at_most(&out, 1_600, &format!("{rate} pkt/s"));
            assert_eq!(out.receiver_drops, 0, "{rate} pkt/s: {out:?}");
        }
    }

    #[test]
    fn a_path_whose_uplink_dies_stops_getting_payload_within_400_ms() {
        // The receiver's SRT ACKs keep reaching the sender on the cut link, so
        // it never goes quiet; what stops is its own SRTLA ACKs. Judged on
        // those, it is pulled a few of its round trips after the cut instead
        // of waiting for the unproven-send floor.
        for rtts in [[7, 7], [7, 25], [40, 40], [60, 25]] {
            for rate in FIELD_RATES_PPS {
                let mut sim = Sim::new(rtts, 0x5eed_0011 ^ rate);
                let out = sim.run(rate, 70_000, &cut_and_heal(PathState::DeadInbound), 0);
                assert!(
                    out.gated_after_ms.is_some() || stopped_when_full(&out),
                    "{rtts:?} {rate} pkt/s: {out:?}"
                );
                assert_fed_at_most(&out, 400, &format!("{rtts:?} {rate} pkt/s"));
                assert_eq!(out.receiver_drops, 0, "{rtts:?} {rate} pkt/s: {out:?}");
            }
        }
    }

    #[test]
    fn a_blackholed_path_stops_getting_payload_within_1600_ms() {
        for rate in FIELD_RATES_PPS {
            let mut sim = Sim::new([7, 7], 0x5eed_0002 ^ rate);
            let out = sim.run(rate, 70_000, &cut_and_heal(PathState::Blackhole), 0);
            assert!(
                out.gated_after_ms.is_some() || stopped_when_full(&out),
                "{rate} pkt/s: {out:?}"
            );
            assert_fed_at_most(&out, 1_600, &format!("{rate} pkt/s"));
            assert_eq!(out.receiver_drops, 0, "{rate} pkt/s: {out:?}");
        }
    }

    #[test]
    fn a_dead_path_gets_no_payload_once_held_out() {
        // Neither new packets nor SRT retransmits may go there once it is
        // held out while its sibling is usable; only duplicate probes do.
        for state in [PathState::DeadInbound, PathState::Blackhole] {
            for rate in [30, 67, 100, 400] {
                let mut sim = Sim::new([7, 25], 0x5eed_0003 ^ rate);
                let out = sim.run(rate, 70_000, &cut_and_heal(state), 0);
                assert_eq!(
                    (out.fresh_after_gate, out.retransmits_after_gate),
                    (0, 0),
                    "{state:?} {rate} pkt/s: payload after the hold-out, {out:?}"
                );
            }
        }
    }

    #[test]
    fn a_recovered_path_is_readmitted_once_after_the_dwell() {
        // An 8 s outage: shorter than both the receiver's and the sender's
        // link timeouts, so the stall gate alone decides when the link
        // comes back (a longer one goes through re-registration instead).
        let steps = |state| {
            vec![
                Step {
                    at_ms: 20_000,
                    link: 0,
                    state,
                },
                Step {
                    at_ms: 28_000,
                    link: 0,
                    state: PathState::Alive { loss_permille: 0 },
                },
            ]
        };
        let mut held_out = 0;
        for state in [PathState::DeadInbound, PathState::Blackhole] {
            for rate in [67, 100, 400, 1_000] {
                let mut sim = Sim::new([7, 7], 0x5eed_0004 ^ rate);
                let out = sim.run(rate, 60_000, &steps(state), 0);
                assert_eq!(out.receiver_drops, 0, "{state:?} {rate} pkt/s, {out:?}");
                if out.gated_after_ms.is_none() {
                    assert!(stopped_when_full(&out), "{state:?} {rate} pkt/s, {out:?}");
                    continue;
                }
                held_out += 1;
                let back = out
                    .readmitted_after_ms
                    .expect("the healed link must be readmitted");
                // First echo within a keepalive period, then the 2 s dwell.
                assert!(
                    (2_000..=4_000).contains(&back),
                    "{state:?} {rate} pkt/s: readmitted {back} ms after healing, {out:?}"
                );
                assert_eq!(out.stall_gate_events, 1, "{state:?} {rate} pkt/s, {out:?}");
            }
        }
        assert!(held_out > 0, "no run tested the way back");
    }

    #[test]
    fn a_dead_link_is_caught_on_jittered_unequal_paths() {
        // Either link of a 7/25 ms pair dies, inbound only or both ways.
        for (watch, rate) in [(0, 67), (0, 103), (1, 103), (0, 401)] {
            for state in [PathState::DeadInbound, PathState::Blackhole] {
                for seed in 0..4u64 {
                    let mut sim = jittered([7, 25], 0xd00d ^ rate ^ (seed << 20));
                    let steps = [Step {
                        at_ms: 20_000 + seed * 131,
                        link: watch,
                        state,
                    }];
                    let out = sim.run(rate, 40_000, &steps, watch);
                    assert_fed_at_most(
                        &out,
                        1_600,
                        &format!("link {watch} {state:?} at {rate} pkt/s, seed {seed}"),
                    );
                    assert!(out.stall_gate_events <= 1, "{out:?}");
                }
            }
        }
    }

    #[test]
    fn a_dead_link_at_low_rates_stops_getting_payload_within_five_seconds() {
        // 20 to 50 packets/s in total. The link fills up to its in-flight cap or
        // is held out. Lost score makes the last packets before that slow to come,
        // so bound them.
        for rtts in [[30, 30], [7, 25]] {
            for state in [PathState::DeadInbound, PathState::Blackhole] {
                for rate in [20, 30, 40, 50] {
                    let (mut into, mut late) = (0, 0);
                    for seed in 0..8u64 {
                        let mut sim = jittered(rtts, 0xdead ^ rate ^ (seed << 20));
                        let steps = [Step {
                            at_ms: 20_000 + seed * 131,
                            link: 0,
                            state,
                        }];
                        let out = sim.run(rate, 40_000, &steps, 0);
                        into += out.payload_into_dead_path;
                        late += out.payload_after_5s;
                    }
                    assert!(
                        late * 10 <= into || into <= 8 * IN_FLIGHT_CAP_MIN_PACKETS as u64,
                        "{rtts:?} ms {state:?} at {rate} pkt/s: {late} of {into} packets into the \
                         dead link came more than 5 s after the cut"
                    );
                }
            }
        }
    }

    #[test]
    fn classic_mode_holds_out_a_dead_link_and_keeps_live_ones() {
        for rate in FIELD_RATES_PPS {
            let mut sim = jittered([7, 25], 0xc1a5 ^ rate);
            sim.classic = true;
            let _ = sim.run(rate, 60_000, &lossy([20, 20]), 0);
            assert_never_held_out(&sim, &format!("classic, 2 ‰ loss, {rate} pkt/s"));

            let mut sim = jittered([7, 25], 0xc1a6 ^ rate);
            sim.classic = true;
            let steps = [Step {
                at_ms: 20_000,
                link: 0,
                state: PathState::DeadInbound,
            }];
            let out = sim.run(rate, 40_000, &steps, 0);
            assert_fed_at_most(&out, 1_600, &format!("classic {rate} pkt/s"));
        }
    }

    // --- Resends ---

    /// What the receiver had to drop at a latency that leaves room for only a
    /// few resends.
    fn drops(mut sim: Sim, latency_ms: u64, rate: u64, steps: &[Step]) -> u64 {
        sim.latency_ms = latency_ms;
        sim.run(rate, 25_000, steps, 0).receiver_drops
    }

    #[test]
    fn a_cut_loses_nothing_at_short_latency() {
        // The dead link looks as good as before until the stall guard holds it
        // out, which takes longer than this latency.
        for state in [PathState::DeadInbound, PathState::Blackhole] {
            for (latency, rate) in [(200, 50), (200, 150), (300, 400), (500, 150)] {
                let sim = jittered([30, 45], 0x7e5e ^ rate);
                let steps = [Step {
                    at_ms: 15_000,
                    link: 0,
                    state,
                }];
                let lost = drops(sim, latency, rate, &steps);
                assert_eq!(lost, 0, "{state:?}, {latency} ms, {rate} pkt/s");
            }
        }
    }

    #[test]
    fn a_link_that_drops_only_data_loses_nothing() {
        // Its keepalive echoes keep it in the bond.
        for rate in [50, 150, 400] {
            let steps = [Step {
                at_ms: 10_000,
                link: 0,
                state: PathState::DropsData,
            }];
            let lost = drops(jittered([30, 45], 0xbeef ^ rate), 700, rate, &steps);
            assert_eq!(lost, 0, "{rate} pkt/s");
        }
    }

    #[test]
    fn an_overloaded_link_loses_little() {
        // Link 1 takes 60 packets/s and drops the rest. The result depends a lot on
        // the seed, so this looks at the average. At several times this rate the
        // loss detector can mark link 0 (2 % loss) as the bad one and more is lost.
        let (rate, seeds) = (150, 16);
        let lost: u64 = (0..seeds)
            .map(|seed| {
                let mut sim = jittered([40, 60], 0x4e4e ^ rate ^ (seed << 20));
                sim.cap_pps = [0, 60];
                drops(sim, 1_000, rate, &lossy([20, 0]))
            })
            .sum();
        let sent = rate * 25 * seeds;
        assert!(lost * 100 <= sent, "{lost} of {sent} lost");
    }

    #[test]
    fn a_dead_link_stays_held_out_while_its_sibling_pauses() {
        for rate in [100, 400] {
            let mut steps = vec![Step {
                at_ms: 10_000,
                link: 0,
                state: PathState::DeadInbound,
            }];
            for at_ms in (14_000..24_000).step_by(2_000) {
                steps.push(Step {
                    at_ms,
                    link: 1,
                    state: PathState::Blackhole,
                });
                steps.push(Step {
                    at_ms: at_ms + 500,
                    link: 1,
                    state: PathState::Alive { loss_permille: 0 },
                });
            }
            let out = jittered([30, 45], 0x1a7c ^ rate).run(rate, 25_000, &steps, 0);
            assert_eq!(
                (out.fresh_after_gate, out.retransmits_after_gate),
                (0, 0),
                "{rate} pkt/s: {out:?}"
            );
        }
    }

    // --- Overflow ---

    /// Link 0 carries 140 packets/s at 30 ms. Link 1 is `late`: its capacity in
    /// packets/s, its round trip and the longest queue it builds, both in ms.
    fn beside_a_late_link(late: (u64, u64, f64), rate: u64) -> (u64, Sim) {
        let (pps, rtt, queue_ms) = late;
        let mut sim = Sim::new([30, rtt], 0x0f10 ^ rate);
        sim.cap_pps = [140, pps];
        sim.queue_ms = [500.0, queue_ms];
        sim.resend_gap_ms = rtt;
        let lost = sim.run(rate, 60_000, &[], 0).receiver_drops;
        (lost, sim)
    }

    #[test]
    fn a_slow_late_link_gets_no_more_than_it_delivers() {
        // An EDGE modem: 8 packets/s with a queue of 3 s. Its packets arrive over
        // link 0 first, which must not make it look empty.
        for rate in [110, 125, 135] {
            let (lost, sim) = beside_a_late_link((8, 600, 3_000.0), rate);
            assert_eq!(lost, 0, "{rate} pkt/s");
            let sent = sim.payload_sent[1];
            assert!(
                sent <= 8 * 60,
                "{rate} pkt/s: {sent} packets on the slow link"
            );
        }
    }

    #[test]
    fn a_late_link_that_delivers_in_time_carries_the_overflow() {
        for rate in [200, 240] {
            let (lost, sim) = beside_a_late_link((140, 1_000, 500.0), rate);
            assert!(lost * 25 <= rate * 60, "{rate} pkt/s: {lost} lost");
            assert!(sim.payload_sent[1] >= (rate - 140) * 60, "{rate} pkt/s");
        }
    }

    #[test]
    fn two_links_near_their_limit_send_little_twice() {
        for (cap, rate) in [(140, 235), (280, 470), (560, 940)] {
            let mut sim = Sim::new([30, 30], 0x2b2b ^ rate);
            sim.cap_pps = [cap; 2];
            sim.queue_ms = [500.0; 2];
            let lost = sim.run(rate, 60_000, &[], 0).receiver_drops;
            assert_eq!(lost, 0, "{rate} pkt/s");
            let sent: u64 = sim.payload_sent.iter().sum();
            assert!(sent * 100 <= rate * 60 * 105, "{rate} pkt/s: {sent} sent");
        }
    }

    // --- Live links that must keep their place ---

    #[test]
    fn a_lossy_but_alive_path_is_never_held_out() {
        // 5 and 10 % loss each way on one link, two simulated minutes.
        for loss_permille in [50, 100] {
            for rate in RATES_PPS {
                let mut sim = Sim::new([7, 7], 0x5eed_0005 ^ rate ^ loss_permille as u64);
                let _ = sim.run(rate, 125_000, &lossy([loss_permille, 0]), 0);
                assert_never_held_out(&sim, &format!("{loss_permille}‰ at {rate} pkt/s"));
            }
        }
    }

    #[test]
    fn a_steadily_slower_link_is_never_held_out() {
        // One link 130 to 150 ms slower than the other, its receiver ACKs up to
        // 40 ms late, with and without 5 % loss each way: slow is not dead.
        // The missing-ACK pull waits on each link's own RTT and jitter.
        for rtts in [[20, 150], [20, 170]] {
            for ack_jitter_ms in [10, 40] {
                for loss in [0, 50] {
                    for rate in [67, 100, 400, 700] {
                        let mut sim = jittered(rtts, 0x51_0e ^ rate ^ (ack_jitter_ms << 16));
                        sim.ack_jitter_ms = ack_jitter_ms;
                        let _ = sim.run(rate, 65_000, &lossy([0, loss]), 0);
                        assert_never_held_out(
                            &sim,
                            &format!(
                                "{rtts:?} ms, ACKs up to {ack_jitter_ms} ms late, {loss}‰ at \
                                 {rate} pkt/s"
                            ),
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_very_lossy_link_is_rarely_held_out() {
        // 20 % loss each way (36 % of round trips fail): an occasional
        // hold-out is acceptable, a steady one is not. Bound the share of
        // time across seeds rather than pinning one seed's count.
        let mut held = 0u64;
        let mut total = 0u64;
        for rate in [67, 103, 401] {
            for seed in 0..4u64 {
                let mut sim = jittered([7, 25], 0x2020 ^ rate ^ (seed << 20));
                let _ = sim.run(rate, 125_000, &lossy([200, 0]), 0);
                held += sim.held_out_ms[0];
                total += 120_000;
            }
        }
        assert!(
            held * 100 <= total,
            "a 20 %-loss link was held out {held} of {total} ms"
        );
    }

    #[test]
    fn both_lossy_links_at_low_rates_keep_their_place() {
        // Two cellular links in poor coverage, 5 or 10 % loss each way on
        // both, 20 to 67 packets/s in total: the band where the count and the
        // floor are reached at about the same time. 144 runs of about three
        // simulated minutes; a threshold of 30 unproven sends held a live
        // link out 17 times here and 40 held one out 3 times.
        //
        // A link's proof is its SRTLA ACKs, one per ten delivered packets,
        // and a keepalive echo once a second, so holding out a live link
        // takes an echo and the ACK batches of the same stretch going missing
        // together. With the independent loss modelled here that is rare but
        // within reach of a sweep this size; correlated loss on a real link
        // makes it more likely. Such a hold-out is a false one the heuristic
        // accepts: the path was delivering and only the evidence for it was
        // lost. Bound it rather than pin zero.
        let mut latches = 0;
        let mut held_ms = 0;
        for rtts in [[30, 30], [7, 25]] {
            for loss in [50, 100] {
                for rate in [20, 25, 30, 40, 50, 67] {
                    for seed in 0..6u64 {
                        let mut sim = jittered(rtts, 0xf00d ^ rate ^ (seed << 20) ^ loss as u64);
                        let _ = sim.run(rate, 185_000, &lossy([loss, loss]), 0);
                        latches +=
                            sim.conns[0].stall_gate_events() + sim.conns[1].stall_gate_events();
                        held_ms += sim.held_out_ms[0] + sim.held_out_ms[1];
                    }
                }
            }
        }
        assert!(
            latches <= 2 && held_ms <= 2 * 5_000,
            "live lossy links were held out {latches} times, {held_ms} ms in total"
        );
    }

    /// Two lossless links with `rate` pkt/s in total, with nothing coming
    /// back on link 0 for `gap` ms from 20 s on (or, with `acks_only`, only its
    /// SRTLA ACKs missing) while everything it sends still arrives.
    fn return_gap_run(rtts: [u64; 2], rate: u64, gap: u64, acks_only: bool) -> Sim {
        let mut sim = Sim::new(rtts, 0x9a90 ^ gap);
        let window = Some((20_000, 20_000 + gap));
        if acks_only {
            sim.srtla_ack_gap[0] = window;
        } else {
            sim.return_gap[0] = window;
        }
        let _ = sim.run(rate, 50_000, &[], 0);
        sim
    }

    #[test]
    fn missing_srtla_acks_alone_do_not_hold_out_a_link_whose_echoes_arrive() {
        // Keepalives go out on every link once a second, busy or not, and
        // their echoes are proof too. In this setup (40 pkt/s in total, no
        // other loss) the proof never got 1.5 s old.
        for gap in [1_000, 3_000, 6_000] {
            for rtts in [[7, 25], [30, 30]] {
                let sim = return_gap_run(rtts, 40, gap, true);
                assert_never_held_out(&sim, &format!("{gap} ms without SRTLA ACKs, {rtts:?}"));
            }
        }
    }

    #[test]
    fn a_gap_in_a_live_links_return_traffic_never_holds_it_out() {
        // The path delivers, only the evidence for it is missing. Without evidence
        // the link fills up and gets no more, which is too few packets for the
        // stall guard. It carries again as soon as the evidence is back.
        for rtts in [[7, 25], [30, 30]] {
            for rate in [40, 200] {
                for gap in [500, 2_000, 6_000] {
                    let sim = return_gap_run(rtts, rate, gap, false);
                    let what = format!("{gap} ms return gap, {rtts:?}, {rate} pkt/s");
                    assert_never_held_out(&sim, &what);
                    assert_eq!(sim.receiver_drops, 0, "{what}");
                }
            }
        }
    }

    #[test]
    fn a_healthy_link_with_the_slower_return_path_is_never_held_out() {
        // Wi-Fi next to cellular, or two carriers: lossless but 18 to 40 ms
        // apart, at non-round packet rates. The faster link's capacity is
        // capped so the slower one carries a real share.
        for (rtts, rate, cap) in [
            ([20, 40], 97, 60),
            ([7, 25], 103, 60),
            ([30, 30], 67, 0),
            ([40, 80], 151, 90),
        ] {
            for seed in 0..4u64 {
                let mut sim = jittered(rtts, 0xabc0_0000 ^ rate ^ (seed << 20));
                sim.cap_pps = [cap, 0];
                let _ = sim.run(rate, 120_000, &[], 0);
                let what = format!("{rtts:?} ms at {rate} pkt/s, seed {seed}");
                assert_never_held_out(&sim, &what);
                assert!(
                    sim.share(1) >= 0.2,
                    "{what}: slower link share {:.2}",
                    sim.share(1)
                );
                // Carrying real load, it must keep earning SRTLA-ACK proof
                // between keepalive echoes rather than living on the echoes.
                assert!(
                    sim.max_proof_age_ms[1] < 800,
                    "{what}: the slower link went {} ms without proof",
                    sim.max_proof_age_ms[1]
                );
            }
        }
    }

    #[test]
    fn a_much_slower_lossy_link_keeps_its_place() {
        // 7 ms Wi-Fi next to 150 ms cellular with 1 to 3 % loss each way. The
        // receiver NAKs the slower link's packets as gaps before they arrive,
        // so their retransmits move to the faster link; the slower link's own
        // SRTLA ACKs must still count for it.
        for (loss, rate) in [([20, 20], 400), ([10, 10], 800), ([30, 20], 400)] {
            for seed in 0..2u64 {
                let mut sim = jittered([7, 150], 0x7150 ^ rate ^ (seed << 20));
                sim.cap_pps = [rate * 3 / 4, 0];
                let _ = sim.run(rate, 125_000, &lossy(loss), 0);
                assert_never_held_out(&sim, &format!("{loss:?}‰ at {rate} pkt/s, seed {seed}"));
            }
        }
    }

    #[test]
    fn a_slower_healthy_sibling_does_not_hold_out_the_fast_link() {
        // Unequal round trips (7 ms Wi-Fi next to 60 ms cellular) reorder
        // packets across the links and draw NAKs for packets that do arrive.
        for rate in RATES_PPS {
            let mut sim = Sim::new([7, 60], 0x5eed_0006 ^ rate);
            let _ = sim.run(rate, 60_000, &[], 0);
            assert_never_held_out(&sim, &format!("{rate} pkt/s"));
        }
    }

    // --- Link weights ---

    /// Two equal 3.2 Mbit/s links (about 300 packets/s), a 30 ms round trip
    /// and a 2 Mbit/s stream (190 packets/s). Weights are as the sender holds
    /// them after normalising, so 7 and 1 is one link set to "use more".
    /// The split of one run: two equal 3.2 Mbit/s links, a 2 Mbit/s stream
    /// in frame bursts every 33 ms, full-size packets so the weak-link
    /// classifier runs, and `weights` as the sender holds them.
    fn split(weights: [u8; 2], seed: u64, rate: u64) -> Sim {
        let mut sim = jittered([30, 30], 0x3e1 ^ seed);
        sim.cap_pps = [300, 300];
        sim.burst_ms = 33;
        sim.packet_bytes = 1316;
        sim.latency_ms = 1_000;
        for (conn, w) in sim.conns.iter_mut().zip(weights) {
            conn.set_link_weight(w);
        }
        sim.run(rate, 30_000, &[], 0);
        sim
    }

    #[test]
    fn equal_links_split_evenly_in_every_run() {
        for seed in 0..20 {
            let share = split([1, 1], seed, 190).share(0);
            assert!((0.35..=0.65).contains(&share), "seed {seed}: {share}");
        }
    }

    #[test]
    fn a_heavier_link_carries_its_share_in_every_run() {
        for seed in 0..20 {
            let first = split([7, 1], seed, 190).share(0);
            let second = split([1, 7], seed, 190).share(1);
            assert!(first >= 0.7, "seed {seed}: {first}");
            assert!(second >= 0.7, "seed {seed}: {second}");
        }
    }

    #[test]
    fn more_than_one_link_can_carry_fills_both() {
        // 4.2 Mbit/s, more than the preferred link carries alone.
        for seed in 0..20 {
            let sim = split([7, 1], seed, 400);
            assert_eq!(sim.receiver_drops, 0, "seed {seed}");
            assert!(sim.share(1) >= 0.3, "seed {seed}: {}", sim.share(1));
        }
    }

    #[test]
    fn a_heavier_link_that_dies_hands_over_as_fast_as_an_unweighted_one() {
        for state in [PathState::DeadInbound, PathState::Blackhole] {
            for rate in [190, 400] {
                let out = |weights: [u8; 2]| {
                    let mut sim = jittered([30, 30], 0xdead ^ rate);
                    sim.cap_pps = [600, 600];
                    sim.latency_ms = 1_000;
                    sim.packet_bytes = 1316;
                    for (conn, w) in sim.conns.iter_mut().zip(weights) {
                        conn.set_link_weight(w);
                    }
                    sim.run(rate, 40_000, &cut_and_heal(state), 0)
                };
                let plain = out([1, 1]);
                let weighted = out([7, 1]);
                assert_eq!(weighted.receiver_drops, 0, "{state:?} {rate}: {weighted:?}");
                assert_fed_at_most(&weighted, 1_600, &format!("{state:?} {rate}"));
                let slack = plain.gated_after_ms.unwrap_or(0) + 200;
                assert!(
                    weighted.gated_after_ms.is_some_and(|g| g <= slack),
                    "{state:?} {rate}: {weighted:?} against {plain:?}"
                );
            }
        }
    }

    // --- Scenario report ---

    /// One scenario's numbers, summed over seeds.
    #[derive(Debug, Default)]
    struct Report {
        sent: u64,
        delivered: u64,
        drops: u64,
        reordered: u64,
        arrivals: u64,
        payload: u64,
        shares: Vec<f64>,
        /// Mean ms from the start of the bloat until the bloated link was weak
        /// for delay, over the seeds where it was.
        caught_ms: Option<u64>,
    }

    struct Case<const N: usize> {
        name: &'static str,
        rtts: [u64; N],
        caps: [u64; N],
        queue_ms: [f64; N],
        weights: [u8; N],
        rate: u64,
        steps: Vec<Step>,
        rtt_steps: Vec<(u64, usize, u64)>,
        cap_steps: Vec<(u64, usize, u64)>,
        /// The link whose delay verdict the report times, and from when.
        watch_bloat: Option<(usize, u64)>,
    }

    const SEEDS: u64 = 5;

    fn report<const N: usize>(case: &Case<N>) -> Report {
        let mut r = Report {
            shares: vec![0.0; N],
            ..Report::default()
        };
        let mut caught = Vec::new();
        for seed in 0..SEEDS {
            let mut sim = jittered(case.rtts, 0x5ce7 ^ seed ^ case.rate);
            sim.cap_pps = case.caps;
            sim.queue_ms = case.queue_ms;
            sim.latency_ms = 1_000;
            sim.burst_ms = 33;
            sim.packet_bytes = 1316;
            sim.rtt_steps = case.rtt_steps.clone();
            sim.cap_steps = case.cap_steps.clone();
            for (conn, w) in sim.conns.iter_mut().zip(case.weights) {
                conn.set_link_weight(w);
            }
            let out = sim.run(case.rate, 60_000, &case.steps, 0);
            r.sent += u64::from(sim.next_seq);
            r.delivered += sim.delivered.len() as u64;
            r.drops += out.receiver_drops;
            r.reordered += sim.reordered;
            r.arrivals += sim.arrivals;
            r.payload += sim.payload_sent.iter().sum::<u64>();
            for (i, share) in r.shares.iter_mut().enumerate() {
                *share += sim.share(i) / SEEDS as f64;
            }
            if let Some((link, from)) = case.watch_bloat
                && let Some(at) = sim.delay_weak_at[link]
                && at >= from
            {
                caught.push(at - from);
            }
        }
        if !caught.is_empty() {
            r.caught_ms = Some(caught.iter().sum::<u64>() / caught.len() as u64);
        }
        r
    }

    fn print_case<const N: usize>(case: &Case<N>) {
        let r = report(case);
        let pct = |a: u64, b: u64| a as f64 * 100.0 / b.max(1) as f64;
        let shares: Vec<String> = r
            .shares
            .iter()
            .map(|s| format!("{:.0}", s * 100.0))
            .collect();
        println!(
            "| {} | {:.2} % | {} | {:.2} % | {:.1} % | {} | {} |",
            case.name,
            pct(r.delivered, r.sent),
            r.drops,
            pct(r.reordered, r.arrivals),
            pct(r.payload.saturating_sub(r.sent), r.sent),
            shares.join("/"),
            r.caught_ms.map_or("-".to_owned(), |ms| format!("{ms} ms")),
        );
    }

    fn two(name: &'static str, rtts: [u64; 2], weights: [u8; 2], rate: u64) -> Case<2> {
        Case {
            name,
            rtts,
            caps: [300, 300],
            queue_ms: [300.0; 2],
            weights,
            rate,
            steps: Vec::new(),
            rtt_steps: Vec::new(),
            cap_steps: Vec::new(),
            watch_bloat: None,
        }
    }

    /// Prints delivered share, receiver drops, reordered arrivals, payload
    /// sent beyond one copy per packet, per-link shares and the time to flag a
    /// bloated link, for the scenarios in the link-weight work. Run with
    /// `--nocapture --ignored`; it asserts nothing.
    #[test]
    #[ignore = "prints a report"]
    fn scenario_report() {
        println!(
            "| case | delivered | drops | reordered | extra sends | shares % | bloat caught |"
        );
        print_case(&two("equal links, equal weights", [30, 30], [1, 1], 190));
        print_case(&two("use more on link 0", [30, 30], [7, 1], 190));
        print_case(&two("use more on link 1", [30, 30], [1, 7], 190));
        print_case(&two("4 Mb/s, use more on link 0", [30, 30], [7, 1], 400));
        for (name, weights) in [
            ("bufferbloat on link 1", [1, 1]),
            ("bufferbloat on preferred link 1", [1, 7]),
        ] {
            let mut case = two(name, [30, 30], weights, 300);
            case.caps = [400, 400];
            case.queue_ms = [300.0, 4_000.0];
            case.cap_steps = vec![(20_000, 1, 60)];
            case.watch_bloat = Some((1, 20_000));
            print_case(&case);
        }
        let mut lossy_preferred = two("lossy preferred link 0 (3 %)", [30, 30], [7, 1], 190);
        lossy_preferred.steps = lossy([30, 0]);
        print_case(&lossy_preferred);
        let mut handover = two("handover on link 0, 30 to 120 ms", [30, 30], [1, 1], 190);
        handover.rtt_steps = vec![(20_000, 0, 120)];
        print_case(&handover);
        let mut handover_preferred = two("handover on preferred link 0", [30, 30], [7, 1], 190);
        handover_preferred.rtt_steps = vec![(20_000, 0, 120)];
        print_case(&handover_preferred);
        print_case(&two("Wi-Fi 15 ms and mobile 60 ms", [15, 60], [1, 1], 190));
        print_case(&two("same, use more on Wi-Fi", [15, 60], [7, 1], 190));
        print_case(&two("same, use more on mobile", [15, 60], [1, 7], 190));
        let mut dead = two("preferred link 0 dies 20 to 50 s", [30, 30], [7, 1], 190);
        dead.steps = cut_and_heal(PathState::Blackhole);
        print_case(&dead);
        for (name, weights) in [
            ("three links, equal", [1, 1, 1]),
            ("three links, use more on 0", [7, 1, 1]),
        ] {
            print_case(&Case {
                name,
                rtts: [30, 30, 30],
                caps: [300, 300, 300],
                queue_ms: [300.0; 3],
                weights,
                rate: 400,
                steps: Vec::new(),
                rtt_steps: Vec::new(),
                cap_steps: Vec::new(),
                watch_bloat: None,
            });
        }
    }

    /// Two equal links of real 1316-byte packets, so the classifier runs, with
    /// link 0 losing all data from `dies_ms` while it echoes keepalives, and
    /// delivering again from `heals_ms`.
    fn drops_data(
        rate: u64,
        seed: u64,
        dies_ms: u64,
        heals_ms: Option<u64>,
        run_ms: u64,
    ) -> (Sim, Outcome) {
        let mut sim = jittered([30, 45], seed);
        sim.packet_bytes = 1316;
        sim.burst_ms = 33;
        sim.latency_ms = 1_000;
        let mut steps = vec![Step {
            at_ms: dies_ms,
            link: 0,
            state: PathState::DropsData,
        }];
        if let Some(at_ms) = heals_ms {
            steps.push(Step {
                at_ms,
                link: 0,
                state: PathState::Alive { loss_permille: 0 },
            });
        }
        let out = sim.run(rate, run_ms, &steps, 0);
        (sim, out)
    }

    /// Payload put on link 0 more than 3 s after it stopped delivering.
    fn late_payload(sim: &Sim) -> usize {
        sim.dead_payload_ms.iter().filter(|&&t| t > 3_000).count()
    }

    #[test]
    fn a_link_that_never_delivers_gets_no_payload_after_its_first_seconds() {
        for rate in [60, 190, 400] {
            for seed in 0..3 {
                let (sim, out) = drops_data(rate, 0x0dd0 ^ (seed << 16) ^ rate, 0, None, 40_000);
                assert_eq!(late_payload(&sim), 0, "{rate} pkt/s, seed {seed}");
                assert_eq!(out.receiver_drops, 0, "{rate} pkt/s, seed {seed}");
                assert!(
                    sim.conns[0].weak && sim.conns[0].weak_for_delay,
                    "{rate} pkt/s, seed {seed}"
                );
                assert!(
                    sim.conns[0].is_quality_excluded(),
                    "{rate} pkt/s, seed {seed}"
                );
            }
        }
    }

    #[test]
    fn a_link_that_stops_delivering_while_it_echoes_keepalives_is_set_aside() {
        for rate in [60, 190, 400] {
            for seed in 0..3 {
                let (sim, out) =
                    drops_data(rate, 0x5d0d ^ (seed << 16) ^ rate, 10_000, None, 40_000);
                assert_eq!(late_payload(&sim), 0, "{rate} pkt/s, seed {seed}");
                assert_eq!(out.receiver_drops, 0, "{rate} pkt/s, seed {seed}");
                assert!(
                    sim.conns[0].weak && sim.conns[0].weak_for_delay,
                    "{rate} pkt/s, seed {seed}"
                );
                // It carried its part until then.
                assert!(
                    sim.share(0) > 0.1,
                    "{rate} pkt/s, seed {seed}: {:.3}",
                    sim.share(0)
                );
            }
        }
    }

    #[test]
    fn a_link_that_starts_delivering_after_30_s_comes_back() {
        for rate in [60, 190, 400] {
            for seed in 0..3 {
                let (sim, out) =
                    drops_data(rate, 0xc0de ^ (seed << 16) ^ rate, 0, Some(30_000), 60_000);
                assert_eq!(late_payload(&sim), 0, "{rate} pkt/s, seed {seed}");
                assert_eq!(out.receiver_drops, 0, "{rate} pkt/s, seed {seed}");
                // A re-test every 5 s finds it working, and it takes a real part
                // of the stream again.
                let back = out.payload_after_heal_ms.unwrap_or(u64::MAX);
                assert!(
                    back <= 6_000,
                    "{rate} pkt/s, seed {seed}: back after {back} ms"
                );
                assert!(
                    out.payload_after_heal * 4 >= rate * 30,
                    "{rate} pkt/s, seed {seed}: {} packets after it healed",
                    out.payload_after_heal
                );
                assert!(!sim.conns[0].weak, "{rate} pkt/s, seed {seed}");
            }
        }
    }
}
