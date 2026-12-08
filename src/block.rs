//! Sending large blocks of data reliably over an unreliable channel.
//!
//! A block is fragmented (chapter 3), each fragment is tracked by the
//! sender, and the receiver acknowledges every fragment it accepts with a
//! per-fragment bitfield. Unacknowledged fragments are retransmitted after
//! a caller-defined interval, until the whole block is acknowledged or a
//! retry budget runs out.
//!
//! Wire messages (first byte is the message type):
//!
//! ```text
//! BLOCK_FRAGMENT: 0x01 | sequence u32 | id u8 | count u8 | payload ...
//! BLOCK_ACK:      0x02 | sequence u32 | count u8 | received bitfield ...
//! ```
//!
//! Like the rest of the crate, time is an abstract tick supplied by the
//! caller; nothing here reads a clock.

use std::collections::HashMap;

use thiserror::Error;

use crate::fragment::{FRAGMENT_HEADER_LEN, FragmentError, Fragmenter, Reassembler, Reassembly};

/// Message type byte for block fragments.
pub const MSG_BLOCK_FRAGMENT: u8 = 0x01;
/// Message type byte for block acknowledgements.
pub const MSG_BLOCK_ACK: u8 = 0x02;

const ACK_HEADER_LEN: usize = 1 + 4 + 1; // type + sequence + count

/// Errors from block transfer.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum BlockError {
    /// Fragmentation failed.
    #[error(transparent)]
    Fragment(#[from] FragmentError),

    /// All block slots are in use; complete or drop one first.
    #[error("send window full ({0} blocks in flight)")]
    WindowFull(usize),

    /// Packet was not a block message.
    #[error("unknown message type {0:#04x}")]
    UnknownMessage(u8),

    /// Ack packet shorter than its header.
    #[error("ack packet truncated: {len} bytes")]
    TruncatedAck { len: usize },

    /// Ack bitfield length does not match the declared fragment count.
    #[error("ack bitfield length {actual} does not match count {count}")]
    MalformedAck { count: u8, actual: usize },
}

/// Result of a retransmit sweep.
#[derive(Debug, Default)]
pub struct Retransmit {
    /// Fragment packets to send again.
    pub packets: Vec<Vec<u8>>,
    /// Blocks that exhausted their retry budget; delivery failed.
    pub failed: Vec<u32>,
}

#[derive(Debug)]
struct BlockState {
    /// Full wire packets, one per fragment (message byte included).
    packets: Vec<Vec<u8>>,
    acked: Vec<bool>,
    acked_count: usize,
    last_sent: Vec<u64>,
    retries: Vec<u32>,
}

/// Reliably sends blocks: fragments them, tracks acks, schedules resends.
#[derive(Debug)]
pub struct BlockSender {
    fragmenter: Fragmenter,
    next_sequence: u32,
    window: usize,
    resend_interval: u64,
    max_retries: u32,
    in_flight: HashMap<u32, BlockState>,
}

impl BlockSender {
    /// Creates a sender.
    ///
    /// - `mtu`: path MTU including all headers. One byte is reserved for
    ///   the message-type prefix, so fragments are built for `mtu - 1`.
    /// - `window`: max blocks in flight at once.
    /// - `resend_interval`: ticks before an unacked fragment is resent.
    /// - `max_retries`: resends per fragment before the block fails.
    pub fn new(
        mtu: usize,
        window: usize,
        resend_interval: u64,
        max_retries: u32,
    ) -> Result<Self, FragmentError> {
        Ok(Self {
            // The message-type byte rides in front of every fragment, so the
            // fragmenter must budget for it or full-size fragments exceed
            // the path MTU and get blackholed.
            fragmenter: Fragmenter::new(mtu.saturating_sub(1))?,
            next_sequence: 0,
            window: window.max(1),
            resend_interval: resend_interval.max(1),
            max_retries,
            in_flight: HashMap::new(),
        })
    }

    /// Blocks currently awaiting full acknowledgement.
    pub fn in_flight(&self) -> usize {
        self.in_flight.len()
    }

    /// Starts sending `data` as a new block. Returns the block sequence and
    /// the fragment packets to transmit immediately.
    pub fn send_block(&mut self, data: &[u8], now: u64) -> Result<(u32, Vec<Vec<u8>>), BlockError> {
        if self.in_flight.len() >= self.window {
            return Err(BlockError::WindowFull(self.window));
        }
        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.wrapping_add(1);

        let fragments = self.fragmenter.fragment(sequence, data)?;
        let count = fragments.len();
        let mut packets = Vec::with_capacity(count);
        for mut frag in fragments {
            frag.insert(0, MSG_BLOCK_FRAGMENT);
            packets.push(frag);
        }
        self.in_flight.insert(
            sequence,
            BlockState {
                packets: packets.clone(),
                acked: vec![false; count],
                acked_count: 0,
                last_sent: vec![now; count],
                retries: vec![0; count],
            },
        );
        Ok((sequence, packets))
    }

    /// Feeds an ack packet. Returns `Some(sequence)` when this ack completes
    /// a block. Acks for unknown or completed blocks are ignored.
    pub fn on_ack(&mut self, packet: &[u8]) -> Result<Option<u32>, BlockError> {
        let (sequence, count, bits) = parse_ack(packet)?;
        let Some(state) = self.in_flight.get_mut(&sequence) else {
            return Ok(None);
        };
        if state.acked.len() != count as usize {
            return Err(BlockError::MalformedAck {
                count,
                actual: state.acked.len(),
            });
        }
        for (i, acked) in bits.iter().enumerate() {
            if *acked && !state.acked[i] {
                state.acked[i] = true;
                state.acked_count += 1;
            }
        }
        if state.acked_count == state.acked.len() {
            self.in_flight.remove(&sequence);
            Ok(Some(sequence))
        } else {
            Ok(None)
        }
    }

    /// Returns fragments due for retransmission at tick `now`, and blocks
    /// that have exhausted their retry budget.
    pub fn poll_retransmits(&mut self, now: u64) -> Retransmit {
        let interval = self.resend_interval;
        let max_retries = self.max_retries;
        let mut out = Retransmit::default();
        let mut failed = Vec::new();
        for (seq, state) in &mut self.in_flight {
            let mut block_failed = false;
            for i in 0..state.packets.len() {
                if state.acked[i] || now.saturating_sub(state.last_sent[i]) < interval {
                    continue;
                }
                if state.retries[i] >= max_retries {
                    block_failed = true;
                    break;
                }
                state.retries[i] += 1;
                state.last_sent[i] = now;
                out.packets.push(state.packets[i].clone());
            }
            if block_failed {
                failed.push(*seq);
            }
        }
        for seq in &failed {
            self.in_flight.remove(seq);
        }
        out.failed = failed;
        out
    }
}

/// Result of feeding a packet to a [`BlockReceiver`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockEvent {
    /// Fragment accepted (or duplicate); send this ack back to the sender.
    Ack(Vec<u8>),
    /// A block finished; `ack` is the final acknowledgement to send.
    Complete { data: Vec<u8>, ack: Vec<u8> },
}

/// Receives blocks: reassembles fragments and produces acks.
#[derive(Debug)]
pub struct BlockReceiver {
    reassembler: Reassembler,
    /// Recently completed blocks: sequence -> fragment count. Lets the
    /// receiver re-ack late duplicate fragments instead of erroring.
    completed: std::collections::VecDeque<(u32, u8)>,
}

/// How many completed blocks the receiver remembers for re-acking.
const COMPLETED_ACK_CAP: usize = 1024;

impl BlockReceiver {
    /// Creates a receiver. `max_in_flight` and `timeout` are forwarded to
    /// the inner reassembler.
    pub fn new(max_in_flight: usize, timeout: u64) -> Self {
        Self {
            reassembler: Reassembler::new(max_in_flight, timeout),
            completed: std::collections::VecDeque::with_capacity(COMPLETED_ACK_CAP),
        }
    }

    /// Drops partial blocks idle past the timeout. Returns evicted count.
    pub fn evict_stale(&mut self, now: u64) -> usize {
        self.reassembler.evict_stale(now)
    }

    /// Feeds one `BLOCK_FRAGMENT` packet.
    pub fn insert(&mut self, packet: &[u8], tick: u64) -> Result<BlockEvent, BlockError> {
        match packet.first() {
            Some(&MSG_BLOCK_FRAGMENT) => {}
            Some(&other) => return Err(BlockError::UnknownMessage(other)),
            None => return Err(BlockError::TruncatedAck { len: 0 }),
        }
        let body = &packet[1..];
        let sequence = if body.len() >= FRAGMENT_HEADER_LEN {
            u32::from_le_bytes([body[0], body[1], body[2], body[3]])
        } else {
            0 // insert() below will return the truncation error
        };
        match self.reassembler.insert(body, tick)? {
            Reassembly::Complete(data) => {
                // All fragments present: ack everything.
                let count = count_from_packet(packet)?;
                if self.completed.len() == COMPLETED_ACK_CAP {
                    self.completed.pop_front();
                }
                self.completed.push_back((sequence, count));
                Ok(BlockEvent::Complete {
                    data,
                    ack: build_ack(sequence, count, &vec![true; count as usize]),
                })
            }
            Reassembly::Duplicate => {
                // Either a duplicate mid-flight or a replay of a completed
                // block; both deserve a fresh ack so lost acks recover.
                if let Some((_, count)) = self.completed.iter().find(|(s, _)| *s == sequence) {
                    return Ok(BlockEvent::Ack(build_ack(
                        sequence,
                        *count,
                        &vec![true; *count as usize],
                    )));
                }
                let (count, received) =
                    self.reassembler
                        .received_ids(sequence)
                        .ok_or(BlockError::MalformedAck {
                            count: 0,
                            actual: 0,
                        })?;
                Ok(BlockEvent::Ack(build_ack(sequence, count, &received)))
            }
            Reassembly::Pending => {
                let (count, received) =
                    self.reassembler
                        .received_ids(sequence)
                        .ok_or(BlockError::MalformedAck {
                            count: 0,
                            actual: 0,
                        })?;
                Ok(BlockEvent::Ack(build_ack(sequence, count, &received)))
            }
        }
    }
}

fn count_from_packet(packet: &[u8]) -> Result<u8, BlockError> {
    // type(1) + sequence(4) + id(1) + count(1)
    packet
        .get(1 + 5)
        .copied()
        .ok_or(BlockError::TruncatedAck { len: packet.len() })
}

fn build_ack(sequence: u32, count: u8, received: &[bool]) -> Vec<u8> {
    let mut ack = Vec::with_capacity(ACK_HEADER_LEN + count.div_ceil(8) as usize);
    ack.push(MSG_BLOCK_ACK);
    ack.extend_from_slice(&sequence.to_le_bytes());
    ack.push(count);
    let mut byte = 0u8;
    for (i, r) in received.iter().enumerate() {
        if *r {
            byte |= 1 << (i % 8);
        }
        if i % 8 == 7 {
            ack.push(byte);
            byte = 0;
        }
    }
    if received.len() % 8 != 0 {
        ack.push(byte);
    }
    ack
}

fn parse_ack(packet: &[u8]) -> Result<(u32, u8, Vec<bool>), BlockError> {
    if packet.first() != Some(&MSG_BLOCK_ACK) {
        return Err(BlockError::UnknownMessage(
            packet.first().copied().unwrap_or(0),
        ));
    }
    if packet.len() < ACK_HEADER_LEN {
        return Err(BlockError::TruncatedAck { len: packet.len() });
    }
    let sequence = u32::from_le_bytes([packet[1], packet[2], packet[3], packet[4]]);
    let count = packet[5];
    let bitfield = &packet[ACK_HEADER_LEN..];
    let expected = count.div_ceil(8) as usize;
    if bitfield.len() != expected {
        return Err(BlockError::MalformedAck {
            count,
            actual: bitfield.len(),
        });
    }
    let bits = (0..count)
        .map(|i| bitfield[(i / 8) as usize] & (1 << (i % 8)) != 0)
        .collect();
    Ok((sequence, count, bits))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 253) as u8).collect()
    }

    /// Pumps packets sender -> receiver and acks back until done or `max`
    /// ticks pass. No loss.
    fn transfer(block: &[u8]) -> (Vec<u8>, u64) {
        let mut sender = BlockSender::new(256, 4, 5, 100).unwrap();
        let mut receiver = BlockReceiver::new(16, 1000);
        let (seq, packets) = sender.send_block(block, 0).unwrap();
        let mut tick = 0u64;
        let mut wire: Vec<(u64, Vec<u8>)> = packets.into_iter().map(|p| (0, p)).collect();
        loop {
            tick += 1;
            assert!(tick < 10_000, "transfer did not finish");
            for (due, p) in std::mem::take(&mut wire) {
                if due <= tick {
                    match receiver.insert(&p, tick).unwrap() {
                        BlockEvent::Ack(ack) => {
                            if sender.on_ack(&ack).unwrap() == Some(seq) {
                                return (block.to_vec(), tick);
                            }
                        }
                        BlockEvent::Complete { data, ack } => {
                            let _ = sender.on_ack(&ack);
                            return (data, tick);
                        }
                    }
                }
            }
            let rt = sender.poll_retransmits(tick);
            assert!(rt.failed.is_empty());
            wire.extend(rt.packets.into_iter().map(|p| (tick, p)));
            receiver.evict_stale(tick);
        }
    }

    #[test]
    fn small_block_round_trip() {
        let block = data(1000);
        let (got, _) = transfer(&block);
        assert_eq!(got, block);
    }

    #[test]
    fn empty_block_round_trip() {
        let (got, _) = transfer(&[]);
        assert_eq!(got, Vec::<u8>::new());
    }

    #[test]
    fn window_limits_in_flight_blocks() {
        let mut sender = BlockSender::new(256, 2, 5, 100).unwrap();
        sender.send_block(&data(100), 0).unwrap();
        sender.send_block(&data(100), 0).unwrap();
        assert_eq!(
            sender.send_block(&data(100), 0),
            Err(BlockError::WindowFull(2))
        );
    }

    #[test]
    fn unacked_fragments_are_retransmitted() {
        let mut sender = BlockSender::new(256, 4, 5, 100).unwrap();
        let (_seq, packets) = sender.send_block(&data(2000), 0).unwrap();
        assert!(sender.poll_retransmits(4).packets.is_empty());
        let rt = sender.poll_retransmits(5);
        assert_eq!(rt.packets.len(), packets.len());
    }

    #[test]
    fn retry_budget_fails_block() {
        let mut sender = BlockSender::new(256, 4, 5, 2).unwrap();
        let (seq, _) = sender.send_block(&data(2000), 0).unwrap();
        let mut failed = Vec::new();
        for tick in 1..100 {
            failed.extend(sender.poll_retransmits(tick * 5).failed);
        }
        assert_eq!(failed, vec![seq]);
        assert_eq!(sender.in_flight(), 0);
    }

    #[test]
    fn ack_for_unknown_block_is_ignored() {
        let mut sender = BlockSender::new(256, 4, 5, 100).unwrap();
        let ack = build_ack(999, 3, &[true, true, true]);
        assert_eq!(sender.on_ack(&ack).unwrap(), None);
    }

    #[test]
    fn malformed_acks_rejected() {
        let mut sender = BlockSender::new(256, 4, 5, 100).unwrap();
        let (seq, _) = sender.send_block(&data(2000), 0).unwrap();
        assert!(matches!(
            sender.on_ack(&[0xFF, 0, 0, 0, 0]),
            Err(BlockError::UnknownMessage(0xFF))
        ));
        assert!(matches!(
            sender.on_ack(&[MSG_BLOCK_ACK, 0, 0]),
            Err(BlockError::TruncatedAck { .. })
        ));
        // Right sequence, wrong bitfield length.
        let mut bad = vec![MSG_BLOCK_ACK];
        bad.extend_from_slice(&seq.to_le_bytes());
        bad.push(255);
        bad.extend_from_slice(&[0xFF]);
        assert!(matches!(
            sender.on_ack(&bad),
            Err(BlockError::MalformedAck { .. })
        ));
    }

    #[test]
    fn receiver_rejects_non_fragment_packets() {
        let mut receiver = BlockReceiver::new(16, 1000);
        assert!(matches!(
            receiver.insert(&[MSG_BLOCK_ACK, 0, 0, 0, 0, 0], 0),
            Err(BlockError::UnknownMessage(MSG_BLOCK_ACK))
        ));
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        /// Sender + receiver with no loss always agree on the block bytes.
        #[test]
        fn lossless_transfer_round_trip(
            block in proptest::collection::vec(any::<u8>(), 0..20_000),
            mtu in 128usize..1200,
        ) {
            let mut sender = BlockSender::new(mtu, 1, 5, 1000).unwrap();
            let mut receiver = BlockReceiver::new(16, 10_000);
            let (seq, packets) = sender.send_block(&block, 0).unwrap();
            let mut result = None;
            for p in &packets {
                match receiver.insert(p, 0).unwrap() {
                    BlockEvent::Ack(ack) => {
                        let _ = sender.on_ack(&ack);
                    }
                    BlockEvent::Complete { data, ack } => {
                        result = Some(data);
                        let _ = sender.on_ack(&ack);
                    }
                }
            }
            prop_assert_eq!(result, Some(block));
            prop_assert_eq!(sender.in_flight(), 0);
            prop_assert!(sender.poll_retransmits(1_000_000).packets.is_empty() || sender.in_flight() > 0);
            let _ = seq;
        }
    }
}
