//! Reliable ordered messages over an unreliable channel.
//!
//! Every packet carries a 16-bit sequence number and acknowledges the
//! peer's packets with an ack number plus a 32-bit bitfield covering the
//! 32 packets before it. Messages are delivered to the caller exactly once
//! and in send order; unacknowledged messages are retransmitted until acked
//! or a retry budget fails them.
//!
//! Wire format:
//!
//! ```text
//! | type 0x03 | seq u16 LE | ack u16 LE | ack bitfield u32 LE | flags u8 | payload |
//! ```
//!
//! An empty payload is an ack-only packet (also usable as a heartbeat).
//! Sequences wrap at 65536; comparisons are wrap-aware, so at most 32768
//! packets may be unacknowledged at once (the send buffer enforces far
//! less in practice).

use thiserror::Error;

/// Message type byte for reliable-ordered packets.
pub const MSG_RELIABLE: u8 = 0x03;

/// Flag: the ack/bitfield fields acknowledge real received packets.
/// Without it, a fresh endpoint's zeroed ack state would falsely
/// acknowledge the peer's sequence 0.
const FLAG_ACK_VALID: u8 = 0x01;

/// Bytes of header on every reliable packet.
pub const RELIABLE_HEADER_LEN: usize = 1 + 2 + 2 + 4 + 1;

/// Maximum messages awaiting acknowledgement before `send` refuses.
pub const MAX_UNACKED: usize = 4096;

/// Maximum out-of-order messages buffered ahead of the delivery watermark.
/// Packets further ahead are dropped and recovered by retransmission.
pub const MAX_PENDING: usize = 1024;

/// Errors from reliable endpoints.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ReliableError {
    /// Packet shorter than the reliable header.
    #[error("packet truncated: {len} bytes, header needs {RELIABLE_HEADER_LEN}")]
    Truncated { len: usize },

    /// Packet was not a reliable-ordered message.
    #[error("unknown message type {0:#04x}")]
    UnknownMessage(u8),

    /// Empty messages are reserved for ack-only packets.
    #[error("empty messages are not allowed; use make_ack() for ack-only packets")]
    EmptyMessage,

    /// Send buffer is full; the peer is too far behind.
    #[error("too many unacknowledged messages ({0})")]
    SendBufferFull(usize),
}

/// Wrap-aware sequence comparison: true if `a` is ahead of `b`.
///
/// Valid when the two are less than 32768 apart, which the send buffer
/// limit guarantees.
pub fn sequence_greater_than(a: u16, b: u16) -> bool {
    (a > b && a - b <= 32768) || (a < b && b - a > 32768)
}

#[derive(Debug)]
struct SentMessage {
    payload: Vec<u8>,
    last_sent: u64,
    retries: u32,
}

type PendingRing = Box<[Option<(u16, Vec<u8>)>]>;
type UnackedRing = Box<[Option<(u16, SentMessage)>]>;

/// One end of a reliable ordered message stream.
///
/// Both message tables are fixed-size rings indexed by `seq % capacity`
/// with the full sequence stored per slot, so lookups are one array access
/// instead of a hash probe. `unacked_live` lists occupied send slots in
/// send order (oldest first), which keeps ack sweeps proportional to the
/// number of outstanding messages rather than the ring size.
///
/// The rings allocate lazily: the send ring on the first `send`, the
/// receive ring on the first out-of-order message that must be buffered
/// behind a gap. Construction, ack-only traffic and in-order delivery
/// allocate no ring storage, so a session that only handshakes (or only
/// receives in order) never pays for tables it does not use. Capacities
/// are unchanged once allocated.
#[derive(Debug)]
pub struct ReliableEndpoint {
    send_seq: u16,
    recv_ack: u16,
    next_deliver: u16,
    // u16: capacities are at most MAX_UNACKED (4,096), so remembering
    // them while the rings are unallocated costs 4 bytes, not 16.
    send_capacity: u16,
    recv_capacity: u16,
    received_any: bool,
    recv_bitfield: u32,
    pending: PendingRing,
    unacked: UnackedRing,
    unacked_live: Vec<u16>,
    resend_interval: u64,
    max_retries: u32,
}

/// Result of a resend sweep: packets to transmit and sequences that
/// exhausted their retry budget.
#[derive(Debug, Default)]
pub struct Resends {
    /// Packets to send now.
    pub packets: Vec<Vec<u8>>,
    /// Message sequences given up on.
    pub failed: Vec<u16>,
}

impl ReliableEndpoint {
    /// Creates an endpoint. `resend_interval` is in the caller's ticks.
    pub fn new(resend_interval: u64, max_retries: u32) -> Self {
        Self::with_rings::<MAX_UNACKED, MAX_PENDING>(resend_interval, max_retries)
    }

    // Sessions stop at the oldest unacked sequence + 32. Both directions
    // therefore fit 33 consecutive positions, rounded up to divide 2^16.
    pub(crate) fn session(resend_interval: u64) -> Self {
        Self::with_rings::<64, 64>(resend_interval, u32::MAX)
    }

    fn with_rings<const SEND: usize, const RECEIVE: usize>(
        resend_interval: u64,
        max_retries: u32,
    ) -> Self {
        const {
            assert!(SEND.is_power_of_two() && RECEIVE.is_power_of_two());
            assert!(SEND <= u16::MAX as usize && RECEIVE <= u16::MAX as usize);
        }
        Self {
            send_seq: 0,
            recv_ack: 0,
            recv_bitfield: 0,
            received_any: false,
            next_deliver: 0,
            pending: Vec::new().into_boxed_slice(),
            unacked: Vec::new().into_boxed_slice(),
            send_capacity: SEND as u16,
            recv_capacity: RECEIVE as u16,
            unacked_live: Vec::new(),
            resend_interval: resend_interval.max(1),
            max_retries,
        }
    }

    fn ensure_unacked(&mut self) {
        if self.unacked.is_empty() {
            self.unacked = (0..self.send_capacity as usize)
                .map(|_| None)
                .collect::<Vec<_>>()
                .into_boxed_slice();
        }
    }

    fn ensure_pending(&mut self) {
        if self.pending.is_empty() {
            self.pending = vec![None; self.recv_capacity as usize].into_boxed_slice();
        }
    }

    /// Heap bytes currently held by the two rings (0 until each ring's
    /// first use; see the type-level note on lazy allocation).
    #[cfg(test)]
    pub(crate) fn ring_bytes(&self) -> usize {
        std::mem::size_of_val(&*self.pending) + std::mem::size_of_val(&*self.unacked)
    }

    pub(crate) fn outstanding(&self, seq: u16) -> bool {
        !self.unacked.is_empty()
            && matches!(&self.unacked[seq as usize & (self.unacked.len() - 1)], Some((s, _)) if *s == seq)
    }

    /// Messages sent but not yet acknowledged.
    pub fn unacked_count(&self) -> usize {
        self.unacked_live.len()
    }

    /// Whether sending one more message keeps every outstanding sequence ackable.
    pub fn within_ack_horizon(&self) -> bool {
        self.unacked_live
            .iter()
            .all(|seq| self.send_seq.wrapping_sub(*seq) <= 32)
    }

    /// True once at least one data packet from the peer has been processed.
    pub fn has_received(&self) -> bool {
        self.received_any
    }

    fn build_packet(&self, seq: u16, payload: &[u8]) -> Vec<u8> {
        let mut p = Vec::with_capacity(RELIABLE_HEADER_LEN + payload.len());
        p.push(MSG_RELIABLE);
        p.extend_from_slice(&seq.to_le_bytes());
        p.extend_from_slice(&self.recv_ack.to_le_bytes());
        p.extend_from_slice(&self.recv_bitfield.to_le_bytes());
        p.push(if self.received_any { FLAG_ACK_VALID } else { 0 });
        p.extend_from_slice(payload);
        p
    }

    /// Queues a message and returns the packet to transmit now.
    pub fn send(&mut self, message: &[u8], now: u64) -> Result<Vec<u8>, ReliableError> {
        if message.is_empty() {
            return Err(ReliableError::EmptyMessage);
        }
        if self.unacked_live.len() >= self.send_capacity as usize {
            return Err(ReliableError::SendBufferFull(self.send_capacity as usize));
        }
        self.ensure_unacked();
        let seq = self.send_seq;
        let slot = seq as usize & (self.unacked.len() - 1);
        if self.unacked[slot].is_some() {
            // A live message a whole ring span behind would share this slot;
            // admitting another would make the two indistinguishable.
            return Err(ReliableError::SendBufferFull(self.send_capacity as usize));
        }
        self.send_seq = self.send_seq.wrapping_add(1);
        let packet = self.build_packet(seq, message);
        self.unacked[slot] = Some((
            seq,
            SentMessage {
                payload: message.to_vec(),
                last_sent: now,
                retries: 0,
            },
        ));
        self.unacked_live.push(seq);
        Ok(packet)
    }

    /// Builds an ack-only packet (no message). Does not consume a sequence:
    /// it carries the current send position without queuing anything.
    pub fn make_ack(&self) -> Vec<u8> {
        self.build_packet(self.send_seq, &[])
    }

    /// Feeds one packet from the peer. Returns messages that became
    /// deliverable, in order (possibly empty).
    pub fn on_packet(&mut self, packet: &[u8], _now: u64) -> Result<Vec<Vec<u8>>, ReliableError> {
        if packet.len() < RELIABLE_HEADER_LEN {
            return Err(ReliableError::Truncated { len: packet.len() });
        }
        if packet[0] != MSG_RELIABLE {
            return Err(ReliableError::UnknownMessage(packet[0]));
        }
        let seq = u16::from_le_bytes([packet[1], packet[2]]);
        let ack = u16::from_le_bytes([packet[3], packet[4]]);
        let bitfield = u32::from_le_bytes([packet[5], packet[6], packet[7], packet[8]]);
        let flags = packet[9];
        let payload = &packet[RELIABLE_HEADER_LEN..];

        // Process the peer's acknowledgement of OUR packets, but only if
        // the peer has actually received something from us.
        if flags & FLAG_ACK_VALID != 0 && !self.unacked.is_empty() {
            let mask = self.unacked.len() - 1;
            let ring = &mut self.unacked;
            self.unacked_live.retain(|seq| {
                if is_acked(*seq, ack, bitfield) {
                    ring[*seq as usize & mask] = None;
                    false
                } else {
                    true
                }
            });
        }

        // Update our acknowledgement state for the peer's packets. This is
        // deliberately decoupled from delivery: a packet that falls outside
        // the 32-entry ack window can no longer be acknowledged, but it may
        // still carry a message we have never delivered.
        if !payload.is_empty() {
            self.update_ack_state(seq);
        }

        // Delivery: exactly once, in order. Duplicates are absorbed by the
        // pending ring (same seq) or by the next_deliver watermark (older).
        let mut delivered = Vec::new();
        if !payload.is_empty() {
            if seq == self.next_deliver {
                delivered.push(payload.to_vec());
                self.next_deliver = self.next_deliver.wrapping_add(1);
                while !self.pending.is_empty() {
                    let slot = self.next_deliver as usize & (self.pending.len() - 1);
                    if self.pending[slot]
                        .as_ref()
                        .is_none_or(|(s, _)| *s != self.next_deliver)
                    {
                        break;
                    }
                    if let Some((_, msg)) = self.pending[slot].take() {
                        delivered.push(msg);
                        self.next_deliver = self.next_deliver.wrapping_add(1);
                    }
                }
            } else if sequence_greater_than(seq, self.next_deliver)
                && (seq.wrapping_sub(self.next_deliver) as usize) < self.recv_capacity as usize
            {
                // Distance below the ring capacity means no two buffered
                // sequences can share a slot. First buffered message
                // allocates the receive ring.
                self.ensure_pending();
                let slot = seq as usize & (self.pending.len() - 1);
                if self.pending[slot].is_none() {
                    self.pending[slot] = Some((seq, payload.to_vec()));
                }
            }
            // Older than next_deliver: already delivered, drop.
            // Further ahead than the ring: dropped, recovered by resend.
        }
        Ok(delivered)
    }

    /// Records that the peer's packet `seq` arrived so future packets can
    /// acknowledge it.
    fn update_ack_state(&mut self, seq: u16) {
        if !self.received_any {
            self.received_any = true;
            self.recv_ack = seq;
            self.recv_bitfield = 0;
            return;
        }
        if seq == self.recv_ack {
            return;
        }
        if sequence_greater_than(seq, self.recv_ack) {
            let diff = seq.wrapping_sub(self.recv_ack) as u32;
            self.recv_bitfield = match diff {
                1..=31 => (self.recv_bitfield << diff) | (1 << (diff - 1)),
                32 => 1 << 31,
                _ => 0,
            };
            self.recv_ack = seq;
        } else {
            let d = self.recv_ack.wrapping_sub(seq) as u32;
            if d <= 32 {
                self.recv_bitfield |= 1 << (d - 1);
            }
            // Older than the ack window: cannot be acknowledged again.
        }
    }

    /// Resends messages whose ack is overdue. Rebuilds packets so resends
    /// carry the freshest ack state. Returns packets to send plus any
    /// sequences that exhausted `max_retries`.
    pub fn poll_resends(&mut self, now: u64) -> Resends {
        if self.unacked_live.is_empty() {
            return Resends::default();
        }
        let interval = self.resend_interval;
        let max_retries = self.max_retries;
        let mut out = Resends::default();
        let mut to_resend: Vec<u16> = Vec::new();
        {
            let mask = self.unacked.len() - 1;
            let ring = &mut self.unacked;
            let failed = &mut out.failed;
            // Live list is oldest-first, so resends leave in that order.
            self.unacked_live.retain(|seq| {
                let slot = *seq as usize & mask;
                let Some((_, msg)) = ring[slot].as_mut() else {
                    return false;
                };
                if now.saturating_sub(msg.last_sent) < interval {
                    return true;
                }
                if msg.retries >= max_retries {
                    failed.push(*seq);
                    ring[slot] = None;
                    return false;
                }
                msg.retries += 1;
                msg.last_sent = now;
                to_resend.push(*seq);
                true
            });
        }
        for seq in to_resend {
            let slot = seq as usize & (self.unacked.len() - 1);
            if let Some((_, msg)) = &self.unacked[slot] {
                out.packets.push(self.build_packet(seq, &msg.payload));
            }
        }
        out
    }
}

/// True if `seq` is acknowledged by `ack` + `bitfield`.
fn is_acked(seq: u16, ack: u16, bitfield: u32) -> bool {
    if seq == ack {
        return true;
    }
    if sequence_greater_than(ack, seq) {
        let d = ack.wrapping_sub(seq) as u32;
        return d <= 32 && bitfield & (1 << (d - 1)) != 0;
    }
    false
}

#[cfg(test)]
mod tests {
    #[test]
    fn session_rings_cover_the_full_ack_window_across_wrap() {
        let mut tx = ReliableEndpoint::session(1);
        let mut rx = ReliableEndpoint::session(1);
        // Rings allocate lazily, so compare capacity bytes here and
        // allocated bytes in `rings_allocate_lazily_on_first_use`.
        let capacity_bytes = |ep: &ReliableEndpoint| {
            ep.recv_capacity as usize * std::mem::size_of::<Option<(u16, Vec<u8>)>>()
                + ep.send_capacity as usize * std::mem::size_of::<Option<(u16, SentMessage)>>()
        };
        let full = ReliableEndpoint::new(1, 1);
        println!(
            "ring capacity bytes: standalone {}, session {}",
            capacity_bytes(&full),
            capacity_bytes(&tx)
        );
        assert!(capacity_bytes(&tx) * 32 < capacity_bytes(&full));
        assert_eq!(tx.ring_bytes(), 0);
        assert_eq!(full.ring_bytes(), 0);
        tx.send_seq = u16::MAX - 15;
        rx.next_deliver = tx.send_seq;
        for _ in 0..4 {
            let mut batch = Vec::new();
            while tx.within_ack_horizon() {
                batch.push(tx.send(&[batch.len() as u8], 0).unwrap());
            }
            assert_eq!(batch.len(), 33);
            for packet in batch[1..].iter().rev() {
                assert!(rx.on_packet(packet, 0).unwrap().is_empty());
            }
            tx.on_packet(&rx.make_ack(), 0).unwrap();
            assert_eq!(tx.poll_resends(1).packets, batch[..1]);
            assert_eq!(
                rx.on_packet(&batch[0], 1).unwrap(),
                (0..33).map(|i| vec![i]).collect::<Vec<_>>()
            );
            tx.on_packet(&rx.make_ack(), 1).unwrap();
            assert_eq!(tx.unacked_count(), 0);
        }
    }

    #[test]
    fn session_payload_retention_is_exactly_ack_window_sized() {
        // Worst case for one session endpoint at uniform payload size
        // s: 33 unacked payloads retained for retransmission, and at
        // the peer 32 pending payloads buffered behind a one-message
        // gap. Ring slot storage is fixed regardless of s.
        let mut tx = ReliableEndpoint::session(8);
        let mut rx = ReliableEndpoint::session(8);
        // Lazy rings: nothing allocated until first send / first gap.
        assert_eq!(tx.ring_bytes(), 0);
        assert_eq!(rx.ring_bytes(), 0);
        let mut batch = Vec::new();
        while tx.within_ack_horizon() {
            batch.push(tx.send(&[0; 1173], 0).unwrap());
        }
        assert_eq!(batch.len(), 33);
        assert_eq!(tx.unacked_count(), 33);
        assert_eq!(
            tx.unacked
                .iter()
                .flatten()
                .map(|(_, m)| m.payload.len())
                .sum::<usize>(),
            33 * 1173
        );
        for packet in batch[1..].iter().rev() {
            assert!(rx.on_packet(packet, 0).unwrap().is_empty());
        }
        assert_eq!(
            rx.pending
                .iter()
                .flatten()
                .map(|(_, m)| m.len())
                .sum::<usize>(),
            32 * 1173
        );
        // Each side allocated only the ring it used: tx the send ring,
        // rx the receive ring. Together they are the old fixed 5,120.
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(tx.ring_bytes(), 3_072);
            assert_eq!(rx.ring_bytes(), 2_048);
        }
        tx.on_packet(&rx.make_ack(), 0).unwrap();
        assert_eq!(tx.unacked_count(), 1);
    }

    #[test]
    fn rings_allocate_lazily_on_first_use() {
        // A session endpoint used to allocate both rings (5,120 bytes
        // on 64-bit) at construction, i.e. during the handshake, even
        // if it never carried a reliable message. Now: construction,
        // ack-only traffic and in-order delivery allocate no ring;
        // the send ring appears on first send, the receive ring on
        // the first message buffered behind a gap.
        let mut tx = ReliableEndpoint::session(8);
        let mut rx = ReliableEndpoint::session(8);
        assert_eq!(tx.ring_bytes(), 0);
        assert_eq!(rx.ring_bytes(), 0);
        // Fresh-endpoint sweeps/lookups must not touch an empty ring.
        assert!(!tx.outstanding(0));
        assert!(tx.poll_resends(1_000).packets.is_empty());
        assert_eq!(tx.ring_bytes(), 0);
        // Ack-only packet: no ring on either side.
        assert!(rx.on_packet(&tx.make_ack(), 0).unwrap().is_empty());
        assert_eq!(rx.ring_bytes(), 0);
        // First send allocates only the send ring.
        let p0 = tx.send(b"zero", 0).unwrap();
        #[cfg(target_pointer_width = "64")]
        assert_eq!(tx.ring_bytes(), 3_072);
        // In-order delivery allocates no receive ring.
        assert_eq!(rx.on_packet(&p0, 0).unwrap(), [b"zero".to_vec()]);
        assert_eq!(rx.ring_bytes(), 0);
        // A gap (seq 2 before seq 1) allocates the receive ring, and
        // filling the gap still delivers both in order.
        let p1 = tx.send(b"one", 0).unwrap();
        let p2 = tx.send(b"two", 0).unwrap();
        assert!(rx.on_packet(&p2, 0).unwrap().is_empty());
        #[cfg(target_pointer_width = "64")]
        assert_eq!(rx.ring_bytes(), 2_048);
        assert_eq!(
            rx.on_packet(&p1, 0).unwrap(),
            [b"one".to_vec(), b"two".to_vec()]
        );
        // Standalone endpoints defer their much larger rings the same
        // way (229,376 capacity bytes on 64-bit).
        let mut full = ReliableEndpoint::new(8, 100);
        assert_eq!(full.ring_bytes(), 0);
        full.send(b"x", 0).unwrap();
        assert!(full.ring_bytes() > 0);
    }

    use super::*;

    fn pump(
        a: &mut ReliableEndpoint,
        b: &mut ReliableEndpoint,
        packets: Vec<Vec<u8>>,
    ) -> Vec<Vec<u8>> {
        let mut delivered = Vec::new();
        for p in packets {
            delivered.extend(b.on_packet(&p, 0).unwrap());
        }
        let _ = a;
        delivered
    }

    #[test]
    fn in_order_delivery() {
        let mut a = ReliableEndpoint::new(10, 100);
        let mut b = ReliableEndpoint::new(10, 100);
        let packets: Vec<_> = (0..5)
            .map(|i| a.send(format!("msg{i}").as_bytes(), 0).unwrap())
            .collect();
        let delivered = pump(&mut a, &mut b, packets);
        let texts: Vec<String> = delivered
            .iter()
            .map(|d| String::from_utf8(d.clone()).unwrap())
            .collect();
        assert_eq!(texts, ["msg0", "msg1", "msg2", "msg3", "msg4"]);
    }

    #[test]
    fn out_of_order_reordered() {
        let mut a = ReliableEndpoint::new(10, 100);
        let mut b = ReliableEndpoint::new(10, 100);
        let p0 = a.send(b"zero", 0).unwrap();
        let p1 = a.send(b"one", 0).unwrap();
        let p2 = a.send(b"two", 0).unwrap();
        // Deliver 2, 0, 1.
        let mut delivered = b.on_packet(&p2, 0).unwrap();
        assert!(delivered.is_empty());
        delivered.extend(b.on_packet(&p0, 0).unwrap());
        delivered.extend(b.on_packet(&p1, 0).unwrap());
        let texts: Vec<String> = delivered
            .iter()
            .map(|d| String::from_utf8(d.clone()).unwrap())
            .collect();
        assert_eq!(texts, ["zero", "one", "two"]);
    }

    #[test]
    fn duplicates_delivered_once() {
        let mut a = ReliableEndpoint::new(10, 100);
        let mut b = ReliableEndpoint::new(10, 100);
        let p0 = a.send(b"hello", 0).unwrap();
        let mut total = b.on_packet(&p0, 0).unwrap().len();
        total += b.on_packet(&p0, 0).unwrap().len();
        total += b.on_packet(&p0, 0).unwrap().len();
        assert_eq!(total, 1);
    }

    #[test]
    fn acks_clear_send_buffer() {
        let mut a = ReliableEndpoint::new(10, 100);
        let mut b = ReliableEndpoint::new(10, 100);
        let p0 = a.send(b"one", 0).unwrap();
        let p1 = a.send(b"two", 0).unwrap();
        assert_eq!(a.unacked_count(), 2);
        b.on_packet(&p0, 0).unwrap();
        b.on_packet(&p1, 0).unwrap();
        // b's ack state now covers both; send anything back to piggyback it.
        let back = b.send(b"reply", 0).unwrap();
        a.on_packet(&back, 0).unwrap();
        assert_eq!(a.unacked_count(), 0);
    }

    #[test]
    fn ack_bitfield_covers_32_back() {
        let mut a = ReliableEndpoint::new(10, 100);
        let mut b = ReliableEndpoint::new(10, 100);
        for seq in 0..48 {
            let packet = a.send(&[seq], 0).unwrap();
            if !(7..15).contains(&seq) {
                b.on_packet(&packet, 0).unwrap();
            }
        }
        a.on_packet(&b.make_ack(), 0).unwrap();
        // At ACK 47 the 32-bit history reaches 15, stranding sequences 0..14.
        assert_eq!(a.unacked_count(), 15);
    }

    #[test]
    fn resend_recovers_lost_packet() {
        let mut a = ReliableEndpoint::new(10, 100);
        let mut b = ReliableEndpoint::new(10, 100);
        let _lost = a.send(b"lost", 0).unwrap();
        let p1 = a.send(b"kept", 0).unwrap();
        b.on_packet(&p1, 0).unwrap(); // p0 "lost" in transit
        // Nothing delivered yet: p1 waits for p0.
        let rt = a.poll_resends(10);
        assert_eq!(rt.packets.len(), 2);
        let delivered = b.on_packet(&rt.packets[0], 10).unwrap();
        assert_eq!(delivered.len(), 2);
        assert_eq!(delivered[0], b"lost");
        assert_eq!(delivered[1], b"kept");
        assert!(b.on_packet(&rt.packets[1], 10).unwrap().is_empty());
    }

    #[test]
    fn retry_budget_fails_message() {
        let mut a = ReliableEndpoint::new(10, 3);
        a.send(b"doomed", 0).unwrap();
        let mut failed = Vec::new();
        for tick in 1..=5 {
            failed.extend(a.poll_resends(tick * 10).failed);
        }
        assert_eq!(failed.len(), 1);
        assert_eq!(a.unacked_count(), 0);
    }

    #[test]
    fn fresh_peer_does_not_falsely_ack_sequence_zero() {
        let mut a = ReliableEndpoint::new(10, 100);
        let mut b = ReliableEndpoint::new(10, 100);
        a.send(b"important", 0).unwrap();
        // b has received nothing; its packet must not ack a's seq 0.
        let from_b = b.send(b"hello", 0).unwrap();
        a.on_packet(&from_b, 0).unwrap();
        assert_eq!(a.unacked_count(), 1);
    }

    #[test]
    fn sequence_wraps_correctly() {
        let mut a = ReliableEndpoint::new(10, 100);
        let mut b = ReliableEndpoint::new(10, 100);
        // Push both endpoints past the u16 wrap, acking as we go so the
        // send buffer never fills.
        for i in 0..70_000u32 {
            let p = a.send(&i.to_le_bytes(), 0).unwrap();
            let delivered = b.on_packet(&p, 0).unwrap();
            assert_eq!(delivered.len(), 1);
            assert_eq!(delivered[0], i.to_le_bytes());
            if i % 25 == 0 {
                let ack = b.make_ack();
                a.on_packet(&ack, 0).unwrap();
            }
        }
        let ack = b.make_ack();
        a.on_packet(&ack, 0).unwrap();
        assert_eq!(a.unacked_count(), 0);
    }

    #[test]
    fn empty_and_malformed_rejected() {
        let mut a = ReliableEndpoint::new(10, 100);
        assert_eq!(a.send(&[], 0), Err(ReliableError::EmptyMessage));
        assert_eq!(
            a.on_packet(&[MSG_RELIABLE, 0, 0], 0),
            Err(ReliableError::Truncated { len: 3 })
        );
        assert_eq!(
            a.on_packet(&[0xEE, 0, 0, 0, 0, 0, 0, 0, 0, 0], 0),
            Err(ReliableError::UnknownMessage(0xEE))
        );
    }

    #[test]
    fn sequence_greater_than_wrap_cases() {
        assert!(sequence_greater_than(1, 0));
        assert!(sequence_greater_than(0, 65535));
        assert!(!sequence_greater_than(65535, 0));
        assert!(sequence_greater_than(32768, 0));
        assert!(!sequence_greater_than(32769, 0));
        assert!(!sequence_greater_than(5, 5));
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        /// Any permutation of delivery order still yields in-order,
        /// exactly-once delivery.
        #[test]
        fn reorder_still_delivers_in_order(
            messages in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 1..32), 1..64),
            seed in any::<u64>(),
        ) {
            let mut a = ReliableEndpoint::new(10, 100);
            let mut b = ReliableEndpoint::new(10, 100);
            let packets: Vec<Vec<u8>> = messages
                .iter()
                .map(|m| a.send(m, 0).unwrap())
                .collect();
            // Seeded shuffle.
            let mut order: Vec<usize> = (0..packets.len()).collect();
            let mut state = seed;
            for i in (1..order.len()).rev() {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                let j = (state >> 33) as usize % (i + 1);
                order.swap(i, j);
            }
            let mut delivered = Vec::new();
            for i in order {
                delivered.extend(b.on_packet(&packets[i], 0).unwrap());
            }
            prop_assert_eq!(delivered, messages);
        }

        /// With every packet duplicated, delivery is still exactly once.
        #[test]
        fn duplication_still_exactly_once(
            messages in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 1..16), 1..32),
        ) {
            let mut a = ReliableEndpoint::new(10, 100);
            let mut b = ReliableEndpoint::new(10, 100);
            let mut delivered = Vec::new();
            for m in &messages {
                let p = a.send(m, 0).unwrap();
                delivered.extend(b.on_packet(&p, 0).unwrap());
                delivered.extend(b.on_packet(&p, 0).unwrap());
            }
            prop_assert_eq!(delivered, messages);
        }
    }
}
