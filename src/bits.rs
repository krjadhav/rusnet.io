//! Bit-level packing: write integers in exactly the number of bits they need.
//!
//! Bits are appended least-significant-bit first: the first bit written lands
//! in bit 0 of byte 0, the ninth bit lands in bit 0 of byte 1, and so on.
//! Readers must know how many bits each field occupies — nothing on the wire
//! describes the layout, so writer and reader must agree out of band.

use thiserror::Error;

/// Errors produced by bit-level reads.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum BitsError {
    /// A read asked for more bits than the buffer holds.
    #[error("bit overrun: needed {needed} bits, only {remaining} remaining")]
    Overrun { needed: u32, remaining: u32 },

    /// Field widths must be in `1..=64`.
    #[error("invalid bit count {0}; must be in 1..=64")]
    InvalidBitCount(u32),
}

/// Packs values into a byte buffer at bit granularity.
///
/// Writes go through a 64-bit scratch accumulator: each field is merged
/// into the scratch with one shift/or, and whole bytes are flushed to the
/// buffer one at a time as they fill. Invariants between calls:
/// `scratch_bits < 8`, `scratch` holds exactly those pending bits, and
/// `buf` holds `ceil(bit_len / 8)` bytes whose last byte (when
/// `scratch_bits > 0`) is the pending partial byte, so
/// [`BitWriter::as_bytes`] is always current. The total bit length is
/// derived from `buf` and `scratch_bits` rather than tracked per write.
#[derive(Debug, Default, Clone)]
pub struct BitWriter {
    buf: Vec<u8>,
    scratch: u64,
    scratch_bits: u32,
}

impl BitWriter {
    /// Creates an empty bit writer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an empty bit writer with room for `capacity` bytes.
    ///
    /// Callers that know the packed size up front (e.g. a fixed-layout
    /// snapshot of `n` entities at 120 bits each) can pass
    /// `(n * 120).div_ceil(8)` to avoid the buffer reallocating and
    /// copying as it grows. Writing past `capacity` still works; the
    /// buffer simply grows as with [`BitWriter::new`].
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buf: Vec::with_capacity(capacity),
            ..Self::default()
        }
    }

    /// Total bits written.
    #[inline(always)]
    pub fn bit_len(&self) -> usize {
        // `buf` includes the pending partial byte when `scratch_bits > 0`.
        let full_bytes = self.buf.len() - usize::from(self.scratch_bits > 0);
        full_bytes * 8 + self.scratch_bits as usize
    }

    /// Total bytes occupied (partial trailing byte counts).
    #[inline(always)]
    pub fn byte_len(&self) -> usize {
        self.buf.len()
    }

    /// The packed bytes. The trailing byte is zero-padded past `bit_len`.
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf
    }

    /// Clears the writer, keeping the allocation for reuse.
    ///
    /// Mirrors [`PacketWriter::clear`](crate::packet::PacketWriter::clear):
    /// a caller encoding one small message per tick (e.g. a voice/agent
    /// control message of at most 64 bytes) can keep a single writer and
    /// pay no allocation per message after the first, instead of a fresh
    /// [`BitWriter::new`] (which reallocates as the buffer grows) or
    /// [`BitWriter::with_capacity`] (one allocation per message).
    #[inline]
    pub fn clear(&mut self) {
        self.buf.clear();
        self.scratch = 0;
        self.scratch_bits = 0;
    }

    /// Consumes the writer, returning bytes and the exact bit length.
    pub fn into_bytes(self) -> (Vec<u8>, usize) {
        let bit_len = self.bit_len();
        (self.buf, bit_len)
    }

    /// Writes the low `num_bits` of `value`. Values that do not fit are
    /// truncated to `num_bits` (callers should range-check beforehand).
    ///
    /// # Panics
    /// Debug builds panic if `num_bits` is outside `1..=64`.
    #[inline]
    pub fn write_bits(&mut self, value: u64, num_bits: u32) {
        debug_assert!((1..=64).contains(&num_bits), "bit count out of range");
        // Branchless mask: `u64::MAX >> (64 - num_bits)` is exact for the
        // whole documented range, including `num_bits == 64` (shift by 0).
        let value = value & (u64::MAX >> (64 - num_bits));
        // The pending partial byte lives in both `scratch` and `buf`'s last
        // slot; drop the slot so flushed bytes append at the right place.
        if self.scratch_bits > 0 {
            self.buf.pop();
        }
        if self.scratch_bits + num_bits <= 64 {
            self.scratch |= value << self.scratch_bits;
            self.scratch_bits += num_bits;
            // Flush whole bytes, shifting the scratch down as we go so
            // the remainder is already in place for the next field.
            while self.scratch_bits >= 8 {
                self.buf.push(self.scratch as u8);
                self.scratch >>= 8;
                self.scratch_bits -= 8;
            }
        } else {
            // The field straddles the scratch boundary: fill the scratch,
            // flush all eight bytes, and keep the remainder (< 8 bits,
            // since `scratch_bits < 8` on entry) as the new partial byte.
            let fill = 64 - self.scratch_bits;
            self.scratch |= value << self.scratch_bits;
            self.buf.extend_from_slice(&self.scratch.to_le_bytes());
            self.scratch = value >> fill;
            self.scratch_bits = num_bits - fill;
        }
        if self.scratch_bits > 0 {
            self.buf.push(self.scratch as u8);
        }
    }

    /// Writes a bool as a single bit.
    #[inline]
    pub fn write_bool(&mut self, value: bool) {
        self.write_bits(u64::from(value), 1);
    }

    /// Pads with zero bits to the next byte boundary.
    #[inline]
    pub fn align(&mut self) {
        // `scratch_bits == bit_len % 8` between calls.
        let rem = self.scratch_bits;
        if rem != 0 {
            self.write_bits(0, 8 - rem);
        }
    }
}

#[cold]
fn invalid_bit_count(num_bits: u32) -> BitsError {
    BitsError::InvalidBitCount(num_bits)
}

#[cold]
fn overrun(needed: u32, remaining: u32) -> BitsError {
    BitsError::Overrun { needed, remaining }
}

/// Unpacks values from a bit stream produced by [`BitWriter`].
#[derive(Debug, Clone)]
pub struct BitReader<'a> {
    buf: &'a [u8],
    bit_pos: usize,
    bit_len: usize,
}

impl<'a> BitReader<'a> {
    /// Creates a reader over `buf` holding exactly `bit_len` meaningful bits.
    /// `bit_len` must not exceed `buf.len() * 8`.
    pub fn new(buf: &'a [u8], bit_len: usize) -> Result<Self, BitsError> {
        if bit_len > buf.len() * 8 {
            return Err(BitsError::Overrun {
                needed: bit_len as u32,
                remaining: (buf.len() * 8) as u32,
            });
        }
        Ok(Self {
            buf,
            bit_pos: 0,
            bit_len,
        })
    }

    /// Bits not yet consumed.
    pub fn remaining(&self) -> usize {
        self.bit_len - self.bit_pos
    }

    /// Reads `num_bits` bits, least-significant bit first.
    #[inline]
    pub fn read_bits(&mut self, num_bits: u32) -> Result<u64, BitsError> {
        // One unsigned compare covers the whole `1..=64` range: 0 wraps
        // to `u32::MAX`, and anything above 64 stays above 63.
        if num_bits.wrapping_sub(1) >= 64 {
            return Err(invalid_bit_count(num_bits));
        }
        let remaining = self.bit_len - self.bit_pos;
        if remaining < num_bits as usize {
            return Err(overrun(num_bits, remaining as u32));
        }
        // Load an 8-byte little-endian window at the current byte and
        // shift the field out of it. Only a field that starts unaligned
        // and is wider than `64 - bit_off` needs bits from a ninth byte;
        // the overrun check above guarantees that byte exists.
        let byte_idx = self.bit_pos >> 3;
        let bit_off = (self.bit_pos & 7) as u32;
        let rest = &self.buf[byte_idx..];
        let window = match rest.first_chunk::<8>() {
            Some(chunk) => u64::from_le_bytes(*chunk),
            None => {
                // Fewer than 8 bytes left in the buffer: zero-pad. The
                // overrun check guarantees the field itself is present.
                let mut tmp = [0u8; 8];
                tmp[..rest.len()].copy_from_slice(rest);
                u64::from_le_bytes(tmp)
            }
        };
        let mut value = window >> bit_off;
        if num_bits > 64 - bit_off {
            value |= u64::from(self.buf[byte_idx + 8]) << (64 - bit_off);
        }
        // Branchless mask, exact for `1..=64` (`num_bits == 64` shifts
        // by 0); mirrors the writer's mask in `write_bits`.
        value &= u64::MAX >> (64 - num_bits);
        self.bit_pos += num_bits as usize;
        Ok(value)
    }

    /// Reads a single bit as a bool.
    #[inline]
    pub fn read_bool(&mut self) -> Result<bool, BitsError> {
        Ok(self.read_bits(1)? != 0)
    }

    /// Skips to the next byte boundary.
    #[inline]
    pub fn align(&mut self) {
        let rem = self.bit_pos % 8;
        if rem != 0 {
            self.bit_pos = (self.bit_pos + (8 - rem)).min(self.bit_len);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_bits_across_byte_boundary() {
        let mut w = BitWriter::new();
        for i in 0..10 {
            w.write_bool(i % 3 == 0);
        }
        assert_eq!(w.bit_len(), 10);
        assert_eq!(w.byte_len(), 2);
        let (bytes, bit_len) = w.into_bytes();
        let mut r = BitReader::new(&bytes, bit_len).unwrap();
        for i in 0..10 {
            assert_eq!(r.read_bool().unwrap(), i % 3 == 0, "bit {i}");
        }
    }

    #[test]
    fn lsb_first_layout() {
        let mut w = BitWriter::new();
        w.write_bits(0b101, 3);
        w.write_bits(0b11, 2);
        // bits: 1,0,1,1,1 -> byte 0b0001_1101
        assert_eq!(w.as_bytes(), &[0b0001_1101]);
    }

    #[test]
    fn mixed_width_round_trip() {
        let mut w = BitWriter::new();
        w.write_bits(1, 1);
        w.write_bits(0xFF, 8);
        w.write_bits(0x1_FFFF, 17);
        w.write_bits(u64::MAX, 64);
        w.write_bits(5, 3);
        let (bytes, bit_len) = w.into_bytes();
        let mut r = BitReader::new(&bytes, bit_len).unwrap();
        assert_eq!(r.read_bits(1).unwrap(), 1);
        assert_eq!(r.read_bits(8).unwrap(), 0xFF);
        assert_eq!(r.read_bits(17).unwrap(), 0x1_FFFF);
        assert_eq!(r.read_bits(64).unwrap(), u64::MAX);
        assert_eq!(r.read_bits(3).unwrap(), 5);
        assert_eq!(r.remaining(), 0);
    }

    #[test]
    fn overrun_is_error_and_preserves_position() {
        let mut w = BitWriter::new();
        w.write_bits(0b1010, 4);
        let (bytes, bit_len) = w.into_bytes();
        let mut r = BitReader::new(&bytes, bit_len).unwrap();
        assert_eq!(
            r.read_bits(5),
            Err(BitsError::Overrun {
                needed: 5,
                remaining: 4
            })
        );
        assert_eq!(r.read_bits(4).unwrap(), 0b1010);
    }

    #[test]
    fn invalid_bit_count_rejected() {
        let mut w = BitWriter::new();
        w.write_bits(1, 1);
        let (bytes, bit_len) = w.into_bytes();
        let mut r = BitReader::new(&bytes, bit_len).unwrap();
        assert_eq!(r.read_bits(0), Err(BitsError::InvalidBitCount(0)));
        assert_eq!(r.read_bits(65), Err(BitsError::InvalidBitCount(65)));
    }

    #[test]
    fn align_pads_to_byte() {
        let mut w = BitWriter::new();
        w.write_bits(0b111, 3);
        w.align();
        assert_eq!(w.bit_len(), 8);
        w.write_bits(0xAB, 8);
        let (bytes, bit_len) = w.into_bytes();
        assert_eq!(bytes, &[0b0000_0111, 0xAB]);
        let mut r = BitReader::new(&bytes, bit_len).unwrap();
        assert_eq!(r.read_bits(3).unwrap(), 0b111);
        r.align();
        assert_eq!(r.read_bits(8).unwrap(), 0xAB);
    }

    #[test]
    fn unaligned_wide_fields_round_trip() {
        // Every starting offset 1..=7 with a 64-bit field exercises the
        // writer's scratch-straddle path and the reader's ninth byte.
        for offset in 1..8u32 {
            let mut w = BitWriter::new();
            w.write_bits(0x7F, offset);
            w.write_bits(0xDEAD_BEEF_CAFE_F00D, 64);
            w.write_bits(0b101, 3);
            assert_eq!(w.bit_len(), offset as usize + 67);
            assert_eq!(w.byte_len(), w.as_bytes().len());
            let (bytes, bit_len) = w.into_bytes();
            let mut r = BitReader::new(&bytes, bit_len).unwrap();
            assert_eq!(r.read_bits(offset).unwrap(), 0x7F & ((1u64 << offset) - 1));
            assert_eq!(r.read_bits(64).unwrap(), 0xDEAD_BEEF_CAFE_F00D);
            assert_eq!(r.read_bits(3).unwrap(), 0b101);
            assert_eq!(r.remaining(), 0);
        }
    }

    #[test]
    fn as_bytes_is_current_mid_stream() {
        let mut w = BitWriter::new();
        w.write_bits(0b101, 3);
        assert_eq!(w.as_bytes(), &[0b0000_0101]);
        assert_eq!(w.byte_len(), 1);
        w.write_bits(0xFF, 8);
        assert_eq!(w.as_bytes(), &[0b1111_1101, 0b0000_0111]);
        w.write_bits(1, 5);
        assert_eq!(w.bit_len(), 16);
        assert_eq!(w.as_bytes(), &[0b1111_1101, 0b0000_1111]);
        assert_eq!(w.byte_len(), 2);
    }

    #[test]
    fn with_capacity_matches_new_and_holds_reservation() {
        // 64 entities x 120 bits = 960 bytes, the serialize bench shape.
        let fields: Vec<(u64, u32)> = (0..64u64)
            .flat_map(|i| {
                [
                    (i, 16),
                    (i * 7, 16),
                    (i * 13, 16),
                    (i % 101, 7),
                    (i % 2, 1),
                    (i, 64),
                ]
            })
            .collect();
        let mut plain = BitWriter::new();
        let mut sized = BitWriter::with_capacity(960);
        for &(v, n) in &fields {
            plain.write_bits(v, n);
            sized.write_bits(v, n);
        }
        assert_eq!(sized.bit_len(), 64 * 120);
        assert_eq!(sized.as_bytes(), plain.as_bytes());
        let (bytes, bit_len) = sized.into_bytes();
        assert_eq!(bytes.len(), 960);
        assert_eq!(bit_len, 7680);
        // The reservation survives: no growth reallocation was needed.
        assert!(bytes.capacity() >= 960);
    }

    #[test]
    fn with_capacity_zero_and_overflow_behave_like_new() {
        for capacity in [0, 1, 4] {
            let mut w = BitWriter::with_capacity(capacity);
            // Write well past the reservation; must grow transparently.
            for i in 0..100u64 {
                w.write_bits(i * 0x9E37, 17);
            }
            let (bytes, bit_len) = w.into_bytes();
            assert_eq!(bit_len, 1700);
            let mut r = BitReader::new(&bytes, bit_len).unwrap();
            for i in 0..100u64 {
                assert_eq!(r.read_bits(17).unwrap(), (i * 0x9E37) & 0x1_FFFF);
            }
            assert_eq!(r.remaining(), 0);
        }
    }

    #[test]
    fn bit_len_and_as_bytes_current_after_every_write() {
        // Guards the derived bit_len: after each write (including 64-bit
        // straddles and align), bit_len/byte_len/as_bytes must agree with
        // the cumulative field widths.
        let fields: [(u64, u32); 8] = [
            (0b101, 3),
            (0xFF, 8),
            (u64::MAX, 64),
            (1, 1),
            (0x1_FFFF, 17),
            (0xDEAD_BEEF, 32),
            (0x7F, 7),
            (0, 64),
        ];
        let mut w = BitWriter::new();
        assert_eq!(w.bit_len(), 0);
        assert_eq!(w.byte_len(), 0);
        assert_eq!(w.as_bytes(), &[] as &[u8]);
        let mut total = 0usize;
        for &(v, n) in &fields {
            w.write_bits(v, n);
            total += n as usize;
            assert_eq!(w.bit_len(), total);
            assert_eq!(w.byte_len(), total.div_ceil(8));
            assert_eq!(w.as_bytes().len(), w.byte_len());
        }
        w.align();
        assert_eq!(w.bit_len() % 8, 0);
        assert_eq!(w.byte_len(), w.bit_len() / 8);
        let (bytes, bit_len) = w.into_bytes();
        assert_eq!(bit_len, total.div_ceil(8) * 8);
        assert_eq!(bytes.len(), bit_len / 8);
    }

    #[test]
    fn reads_ending_in_short_tail_match_writer() {
        // Fields that end within the last 8 bytes of the buffer take the
        // zero-padded window path; sweep offsets and widths so reads
        // land at every distance from the end, including exact-end
        // 64-bit fields (branchless mask shift-by-0 case).
        for offset in 0..8u32 {
            for width in [1u32, 7, 8, 16, 33, 63, 64] {
                let mut w = BitWriter::new();
                if offset > 0 {
                    w.write_bits(0x55, offset);
                }
                let value = 0xDEAD_BEEF_CAFE_F00Du64;
                w.write_bits(value, width);
                let (bytes, bit_len) = w.into_bytes();
                let mut r = BitReader::new(&bytes, bit_len).unwrap();
                if offset > 0 {
                    assert_eq!(r.read_bits(offset).unwrap(), 0x55 & ((1u64 << offset) - 1));
                }
                let expected = value & (u64::MAX >> (64 - width));
                assert_eq!(
                    r.read_bits(width).unwrap(),
                    expected,
                    "offset {offset} width {width}"
                );
                assert_eq!(r.remaining(), 0);
            }
        }
        // The wrapping-sub validation rejects the extremes too.
        let mut r = BitReader::new(&[0xFF; 8], 64).unwrap();
        assert_eq!(
            r.read_bits(u32::MAX),
            Err(BitsError::InvalidBitCount(u32::MAX))
        );
        assert_eq!(r.remaining(), 64);
    }

    #[test]
    fn clear_reuses_allocation_and_matches_fresh_writer() {
        // A 27-byte control-message shape: 216 bits across mixed widths,
        // ending byte-aligned. Re-encoding after clear() must produce
        // exactly the fresh writer's bytes, with the reservation kept.
        let encode = |w: &mut BitWriter, i: u64| {
            w.write_bits(3, 4);
            w.write_bits(i & 0xFFFF, 16);
            w.write_bits(i & 0xFFF, 12);
            w.write_bits(0xA5, 8);
            for k in 0..8u64 {
                w.write_bits((i >> (k % 8)) & 0x3FF, 10);
            }
            for k in 0..4u64 {
                w.write_bits(i.wrapping_mul(31 + k) & 0xFFFF, 16);
            }
            w.write_bits(i.wrapping_mul(0x9E37_79B1), 32);
        };
        let mut w = BitWriter::with_capacity(64);
        encode(&mut w, 42);
        assert_eq!(w.bit_len(), 216);
        assert_eq!(w.byte_len(), 27);
        let first = w.as_bytes().to_vec();

        w.clear();
        assert_eq!(w.bit_len(), 0);
        assert_eq!(w.byte_len(), 0);
        assert_eq!(w.as_bytes(), &[] as &[u8]);
        encode(&mut w, 42);
        assert_eq!(w.as_bytes(), first.as_slice());

        // Clear mid-partial-byte and after a scratch-straddling 64-bit
        // field: no pending bits may leak into the next message.
        w.clear();
        w.write_bits(0b101, 3);
        w.write_bits(u64::MAX, 64);
        w.clear();
        assert_eq!(w.bit_len(), 0);
        w.write_bits(0b101, 3);
        assert_eq!(w.as_bytes(), &[0b0000_0101]);

        // The allocation survives clear(): capacity is still reserved
        // after a full-size message, so steady-state reuse allocates
        // nothing (verified by the counting-allocator measurement in
        // the PR; here we pin the capacity contract it relies on).
        w.clear();
        encode(&mut w, 7);
        let (bytes, bit_len) = w.into_bytes();
        assert_eq!(bit_len, 216);
        assert!(bytes.capacity() >= 64);
    }

    #[test]
    fn clear_on_empty_writer_is_noop() {
        let mut w = BitWriter::new();
        w.clear();
        assert_eq!(w.bit_len(), 0);
        w.write_bits(0xFF, 8);
        assert_eq!(w.as_bytes(), &[0xFF]);
    }

    #[test]
    fn oversize_bit_len_rejected() {
        assert!(BitReader::new(&[0u8; 2], 17).is_err());
        assert!(BitReader::new(&[0u8; 2], 16).is_ok());
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn bits_round_trip(value in any::<u64>(), num_bits in 1u32..=64) {
            let mut w = BitWriter::new();
            w.write_bits(value, num_bits);
            let (bytes, bit_len) = w.into_bytes();
            let mut r = BitReader::new(&bytes, bit_len).unwrap();
            let expected = if num_bits == 64 { value } else { value & ((1u64 << num_bits) - 1) };
            assert_eq!(r.read_bits(num_bits).unwrap(), expected);
            assert_eq!(r.remaining(), 0);
        }

        #[test]
        fn field_sequence_round_trip(
            fields in proptest::collection::vec((any::<u64>(), 1u32..=64), 0..128)
        ) {
            let mut w = BitWriter::new();
            for (v, n) in &fields {
                w.write_bits(*v, *n);
            }
            let (bytes, bit_len) = w.into_bytes();
            let mut r = BitReader::new(&bytes, bit_len).unwrap();
            for (v, n) in &fields {
                let expected = if *n == 64 { *v } else { *v & ((1u64 << *n) - 1) };
                assert_eq!(r.read_bits(*n).unwrap(), expected);
            }
            assert_eq!(r.remaining(), 0);
        }

        /// Reading past the end always errors, never panics.
        #[test]
        fn overread_never_panics(
            fields in proptest::collection::vec((any::<u64>(), 1u32..=64), 1..64),
            extra in 1u32..=64,
        ) {
            let mut w = BitWriter::new();
            for (v, n) in &fields {
                w.write_bits(*v, *n);
            }
            let (bytes, bit_len) = w.into_bytes();
            let mut r = BitReader::new(&bytes, bit_len).unwrap();
            for (v, n) in &fields {
                let _ = r.read_bits(*n).unwrap();
                let _ = v;
            }
            let _ = r.read_bits(extra);
        }
    }
}
