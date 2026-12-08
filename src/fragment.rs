//! Packet fragmentation and reassembly.
//!
//! Payloads larger than the path MTU are split into fragments, each carrying
//! a small header:
//!
//! ```text
//! | sequence: u32 LE | fragment id: u8 | fragment count: u8 | payload ... |
//! ```
//!
//! The receiver buffers fragments per sequence number and yields the original
//! payload once every fragment has arrived. Time is passed in explicitly as
//! an abstract tick so tests and the chaos harness stay deterministic — no
//! wall clock is consulted anywhere in this module.

use std::collections::{HashMap, VecDeque};

use thiserror::Error;

/// Bytes of header prepended to every fragment.
pub const FRAGMENT_HEADER_LEN: usize = 6;

/// How many recently completed sequences are remembered to reject replays.
const COMPLETED_CAP: usize = 1024;

/// Splits payloads into MTU-sized fragments.
#[derive(Debug, Clone)]
pub struct Fragmenter {
    mtu: usize,
}

/// Errors from fragmentation and reassembly.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum FragmentError {
    /// MTU leaves no room for payload past the header.
    #[error("mtu {mtu} too small; must exceed {header} header bytes", header = FRAGMENT_HEADER_LEN)]
    MtuTooSmall { mtu: usize },

    /// Payload would need more fragments than the u8 count can express.
    #[error("payload needs {needed} fragments; maximum is {max}")]
    TooManyFragments { needed: usize, max: usize },

    /// Packet shorter than the fragment header.
    #[error("fragment packet truncated: {len} bytes, header needs {FRAGMENT_HEADER_LEN}")]
    Truncated { len: usize },

    /// Fragment id out of range for the declared count.
    #[error("fragment id {id} out of range for count {count}")]
    InvalidFragmentId { id: u8, count: u8 },

    /// Fragment count of zero is meaningless.
    #[error("fragment count is zero")]
    ZeroFragmentCount,

    /// A sequence already in flight declared a different fragment count.
    #[error("sequence {sequence} changed fragment count mid-flight")]
    Inconsistent { sequence: u32 },

    /// A fragment body was empty (only legal for the final fragment).
    #[error("non-final fragment {id} of {count} has empty payload")]
    EmptyFragment { id: u8, count: u8 },
}

impl Fragmenter {
    /// Creates a fragmenter for the given path MTU (bytes, including the
    /// fragment header).
    pub fn new(mtu: usize) -> Result<Self, FragmentError> {
        if mtu <= FRAGMENT_HEADER_LEN {
            return Err(FragmentError::MtuTooSmall { mtu });
        }
        Ok(Self { mtu })
    }

    /// Largest payload fragmentable in one call.
    pub fn max_payload(&self) -> usize {
        (self.mtu - FRAGMENT_HEADER_LEN) * u8::MAX as usize
    }

    /// Splits `payload` into fragments, each at most `mtu` bytes including
    /// the header. Every fragment is stamped with `sequence`.
    pub fn fragment(&self, sequence: u32, payload: &[u8]) -> Result<Vec<Vec<u8>>, FragmentError> {
        let chunk = self.mtu - FRAGMENT_HEADER_LEN;
        let count = payload.len().div_ceil(chunk).max(1);
        if count > u8::MAX as usize {
            return Err(FragmentError::TooManyFragments {
                needed: count,
                max: u8::MAX as usize,
            });
        }
        let count_u8 = count as u8;
        let mut out = Vec::with_capacity(count);
        for id in 0..count {
            let start = id * chunk;
            let end = (start + chunk).min(payload.len());
            let mut frag = Vec::with_capacity(FRAGMENT_HEADER_LEN + (end - start));
            frag.extend_from_slice(&sequence.to_le_bytes());
            frag.push(id as u8);
            frag.push(count_u8);
            frag.extend_from_slice(&payload[start..end]);
            out.push(frag);
        }
        Ok(out)
    }
}

/// Buffers fragments until a full payload can be reassembled.
#[derive(Debug)]
pub struct Reassembler {
    in_flight: HashMap<u32, InFlight>,
    completed: VecDeque<u32>,
    max_in_flight: usize,
    timeout: u64,
}

#[derive(Debug)]
struct InFlight {
    fragments: Vec<Option<Vec<u8>>>,
    received: usize,
    last_tick: u64,
}

/// Result of feeding one fragment packet to the reassembler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reassembly {
    /// More fragments needed before the payload is complete.
    Pending,
    /// Fragment was a duplicate; nothing changed.
    Duplicate,
    /// The payload is complete.
    Complete(Vec<u8>),
}

impl Reassembler {
    /// Creates a reassembler that tracks at most `max_in_flight` sequences
    /// and expires partial payloads `timeout` ticks after their last
    /// fragment arrived.
    pub fn new(max_in_flight: usize, timeout: u64) -> Self {
        Self {
            in_flight: HashMap::new(),
            completed: VecDeque::with_capacity(COMPLETED_CAP),
            max_in_flight: max_in_flight.max(1),
            timeout,
        }
    }

    /// Number of payloads currently being reassembled.
    pub fn in_flight(&self) -> usize {
        self.in_flight.len()
    }

    /// For a sequence in flight, returns `(fragment count, received flags)`.
    /// Returns `None` for unknown or already-completed sequences.
    pub fn received_ids(&self, sequence: u32) -> Option<(u8, Vec<bool>)> {
        self.in_flight.get(&sequence).map(|e| {
            (
                e.fragments.len() as u8,
                e.fragments.iter().map(Option::is_some).collect(),
            )
        })
    }

    /// Feeds one fragment packet. `tick` is an abstract timestamp; it only
    /// needs to be monotonically non-decreasing.
    pub fn insert(&mut self, packet: &[u8], tick: u64) -> Result<Reassembly, FragmentError> {
        if packet.len() < FRAGMENT_HEADER_LEN {
            return Err(FragmentError::Truncated { len: packet.len() });
        }
        let sequence = u32::from_le_bytes([packet[0], packet[1], packet[2], packet[3]]);
        let id = packet[4];
        let count = packet[5];
        let body = &packet[FRAGMENT_HEADER_LEN..];

        if count == 0 {
            return Err(FragmentError::ZeroFragmentCount);
        }
        if id >= count {
            return Err(FragmentError::InvalidFragmentId { id, count });
        }
        if body.is_empty() && id + 1 != count {
            return Err(FragmentError::EmptyFragment { id, count });
        }

        // Fragments of an already-completed sequence are replays: the entry
        // was removed on completion, so without this check a late duplicate
        // would silently start a fresh reassembly (and for single-fragment
        // payloads, complete a second time).
        if self.completed.contains(&sequence) {
            return Ok(Reassembly::Duplicate);
        }

        if !self.in_flight.contains_key(&sequence) {
            if self.in_flight.len() >= self.max_in_flight {
                self.evict_oldest();
            }
            self.in_flight.insert(
                sequence,
                InFlight {
                    fragments: vec![None; count as usize],
                    received: 0,
                    last_tick: tick,
                },
            );
        }

        let entry = self
            .in_flight
            .get_mut(&sequence)
            .expect("entry inserted above");
        if entry.fragments.len() != count as usize {
            self.in_flight.remove(&sequence);
            return Err(FragmentError::Inconsistent { sequence });
        }
        entry.last_tick = tick;

        if entry.fragments[id as usize].is_some() {
            return Ok(Reassembly::Duplicate);
        }
        entry.fragments[id as usize] = Some(body.to_vec());
        entry.received += 1;

        if entry.received == count as usize {
            let entry = self
                .in_flight
                .remove(&sequence)
                .expect("entry exists while completing");
            if self.completed.len() == COMPLETED_CAP {
                self.completed.pop_front();
            }
            self.completed.push_back(sequence);
            let total: usize = entry.fragments.iter().flatten().map(Vec::len).sum();
            let mut payload = Vec::with_capacity(total);
            for frag in entry.fragments.into_iter().flatten() {
                payload.extend_from_slice(&frag);
            }
            Ok(Reassembly::Complete(payload))
        } else {
            Ok(Reassembly::Pending)
        }
    }

    /// Drops partial payloads idle for more than `timeout` ticks. Returns
    /// the number of sequences evicted.
    pub fn evict_stale(&mut self, now: u64) -> usize {
        let timeout = self.timeout;
        let before = self.in_flight.len();
        self.in_flight
            .retain(|_, e| now.saturating_sub(e.last_tick) <= timeout);
        before - self.in_flight.len()
    }

    fn evict_oldest(&mut self) {
        if let Some(oldest) = self
            .in_flight
            .iter()
            .max_by_key(|(_, e)| u64::MAX - e.last_tick)
            .map(|(k, _)| *k)
        {
            self.in_flight.remove(&oldest);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    fn reassemble_all(frags: &[Vec<u8>]) -> Reassembly {
        let mut r = Reassembler::new(64, 1000);
        let mut last = Reassembly::Pending;
        for f in frags {
            last = r.insert(f, 0).unwrap();
        }
        last
    }

    #[test]
    fn empty_payload_is_one_fragment() {
        let f = Fragmenter::new(100).unwrap();
        let frags = f.fragment(1, &[]).unwrap();
        assert_eq!(frags.len(), 1);
        assert_eq!(frags[0].len(), FRAGMENT_HEADER_LEN);
        assert_eq!(reassemble_all(&frags), Reassembly::Complete(vec![]));
    }

    #[test]
    fn boundary_sizes_round_trip() {
        let f = Fragmenter::new(100).unwrap();
        let chunk = 100 - FRAGMENT_HEADER_LEN;
        for len in [1, chunk - 1, chunk, chunk + 1, 2 * chunk, 2 * chunk + 1] {
            let data = payload(len);
            let frags = f.fragment(7, &data).unwrap();
            assert!(frags.iter().all(|p| p.len() <= 100));
            assert_eq!(
                reassemble_all(&frags),
                Reassembly::Complete(data.clone()),
                "len={len}"
            );
        }
    }

    #[test]
    fn reversed_order_reassembles() {
        let f = Fragmenter::new(64).unwrap();
        let data = payload(1000);
        let mut frags = f.fragment(9, &data).unwrap();
        frags.reverse();
        assert_eq!(reassemble_all(&frags), Reassembly::Complete(data));
    }

    #[test]
    fn duplicate_fragments_are_ignored() {
        let f = Fragmenter::new(64).unwrap();
        let data = payload(500);
        let frags = f.fragment(3, &data).unwrap();
        let mut r = Reassembler::new(64, 1000);
        assert_eq!(r.insert(&frags[0], 0).unwrap(), Reassembly::Pending);
        assert_eq!(r.insert(&frags[0], 1).unwrap(), Reassembly::Duplicate);
        let mut last = Reassembly::Pending;
        for frag in &frags[1..] {
            last = r.insert(frag, 2).unwrap();
        }
        assert_eq!(last, Reassembly::Complete(data));
    }

    #[test]
    fn missing_fragment_never_completes() {
        let f = Fragmenter::new(64).unwrap();
        let frags = f.fragment(4, &payload(500)).unwrap();
        let mut r = Reassembler::new(64, 1000);
        let mut completed = false;
        for (i, frag) in frags.iter().enumerate() {
            if i == frags.len() / 2 {
                continue; // simulate loss
            }
            if let Reassembly::Complete(_) = r.insert(frag, 0).unwrap() {
                completed = true;
            }
        }
        assert!(!completed);
        assert_eq!(r.in_flight(), 1);
    }

    #[test]
    fn stale_entries_evicted() {
        let f = Fragmenter::new(64).unwrap();
        let frags = f.fragment(5, &payload(500)).unwrap();
        let mut r = Reassembler::new(64, 10);
        r.insert(&frags[0], 100).unwrap();
        assert_eq!(r.in_flight(), 1);
        assert_eq!(r.evict_stale(105), 0);
        assert_eq!(r.evict_stale(111), 1);
        assert_eq!(r.in_flight(), 0);
    }

    #[test]
    fn interleaved_sequences_do_not_mix() {
        let f = Fragmenter::new(64).unwrap();
        let a = payload(300);
        let b = payload(400);
        let fa = f.fragment(1, &a).unwrap();
        let fb = f.fragment(2, &b).unwrap();
        let mut r = Reassembler::new(64, 1000);
        let mut done = Vec::new();
        for i in 0..fa.len().max(fb.len()) {
            if let Some(p) = fa.get(i) {
                if let Reassembly::Complete(d) = r.insert(p, 0).unwrap() {
                    done.push(d);
                }
            }
            if let Some(p) = fb.get(i) {
                if let Reassembly::Complete(d) = r.insert(p, 0).unwrap() {
                    done.push(d);
                }
            }
        }
        assert_eq!(done, vec![a, b]);
    }

    #[test]
    fn malformed_packets_rejected() {
        let mut r = Reassembler::new(64, 1000);
        assert_eq!(
            r.insert(&[1, 2, 3], 0),
            Err(FragmentError::Truncated { len: 3 })
        );
        // count == 0
        assert_eq!(
            r.insert(&[0, 0, 0, 0, 0, 0, 9], 0),
            Err(FragmentError::ZeroFragmentCount)
        );
        // id >= count
        assert_eq!(
            r.insert(&[0, 0, 0, 0, 3, 2, 9], 0),
            Err(FragmentError::InvalidFragmentId { id: 3, count: 2 })
        );
        // empty body on a non-final fragment
        assert_eq!(
            r.insert(&[0, 0, 0, 0, 0, 2], 0),
            Err(FragmentError::EmptyFragment { id: 0, count: 2 })
        );
    }

    #[test]
    fn inconsistent_count_resets_sequence() {
        let f = Fragmenter::new(64).unwrap();
        let frags = f.fragment(6, &payload(500)).unwrap();
        let mut r = Reassembler::new(64, 1000);
        r.insert(&frags[0], 0).unwrap();
        // Same sequence, different declared count.
        let other = f.fragment(6, &payload(100)).unwrap();
        assert_eq!(
            r.insert(&other[0], 1),
            Err(FragmentError::Inconsistent { sequence: 6 })
        );
        assert_eq!(r.in_flight(), 0);
    }

    #[test]
    fn in_flight_cap_evicts_oldest() {
        let f = Fragmenter::new(64).unwrap();
        let mut r = Reassembler::new(2, 1000);
        for seq in 1..=3u32 {
            let frags = f.fragment(seq, &payload(500)).unwrap();
            r.insert(&frags[0], seq as u64).unwrap();
        }
        assert_eq!(r.in_flight(), 2);
    }

    #[test]
    fn late_duplicate_of_completed_sequence_is_rejected() {
        let f = Fragmenter::new(64).unwrap();
        // Single-fragment payload: worst case for replay.
        let frags = f.fragment(11, &payload(20)).unwrap();
        assert_eq!(frags.len(), 1);
        let mut r = Reassembler::new(64, 1000);
        assert_eq!(
            r.insert(&frags[0], 0).unwrap(),
            Reassembly::Complete(payload(20))
        );
        assert_eq!(r.insert(&frags[0], 1).unwrap(), Reassembly::Duplicate);
        assert_eq!(r.in_flight(), 0);
    }

    #[test]
    fn mtu_bounds_checked() {
        assert!(Fragmenter::new(FRAGMENT_HEADER_LEN).is_err());
        assert!(Fragmenter::new(FRAGMENT_HEADER_LEN + 1).is_ok());
        let f = Fragmenter::new(FRAGMENT_HEADER_LEN + 1).unwrap();
        let too_big = vec![0u8; f.max_payload() + 1];
        assert!(matches!(
            f.fragment(1, &too_big),
            Err(FragmentError::TooManyFragments { .. })
        ));
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        /// For any payload and MTU: fragments fit the MTU, and reassembly
        /// in any permutation yields the original bytes.
        #[test]
        fn fragment_reassemble_round_trip(
            data in proptest::collection::vec(any::<u8>(), 0..8192),
            mtu in 64usize..1500,
            seed in any::<u64>(),
        ) {
            let f = Fragmenter::new(mtu).unwrap();
            let frags = f.fragment(42, &data).unwrap();
            for p in &frags {
                prop_assert!(p.len() <= mtu);
            }
            // Deterministic shuffle from the seed.
            let mut order: Vec<usize> = (0..frags.len()).collect();
            let mut rng_state = seed;
            for i in (1..order.len()).rev() {
                rng_state = rng_state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let j = (rng_state >> 33) as usize % (i + 1);
                order.swap(i, j);
            }
            let mut r = Reassembler::new(16, 10_000);
            let mut out = None;
            for i in order {
                if let Reassembly::Complete(d) = r.insert(&frags[i], 0).unwrap() {
                    out = Some(d);
                }
            }
            prop_assert_eq!(out, Some(data));
        }

        /// Duplicating arbitrary fragments must not corrupt or double-complete.
        #[test]
        fn duplicates_never_corrupt(
            data in proptest::collection::vec(any::<u8>(), 1..4096),
            mtu in 64usize..512,
            dup_mask in any::<u64>(),
        ) {
            let f = Fragmenter::new(mtu).unwrap();
            let frags = f.fragment(7, &data).unwrap();
            let mut r = Reassembler::new(16, 10_000);
            let mut completions = 0;
            let mut out = None;
            for (i, p) in frags.iter().enumerate() {
                // i can exceed 63; wrap the mask instead of shifting out.
                for pass in 0..=((dup_mask >> (i % 64)) & 1) {
                    match r.insert(p, pass).unwrap() {
                        Reassembly::Complete(d) => {
                            completions += 1;
                            out = Some(d);
                        }
                        Reassembly::Pending | Reassembly::Duplicate => {}
                    }
                }
            }
            prop_assert_eq!(completions, 1);
            prop_assert_eq!(out, Some(data));
        }
    }
}
