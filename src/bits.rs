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
#[derive(Debug, Default, Clone)]
pub struct BitWriter {
    buf: Vec<u8>,
    bit_len: usize,
}

impl BitWriter {
    /// Creates an empty bit writer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Total bits written.
    #[inline(always)]
    pub fn bit_len(&self) -> usize {
        self.bit_len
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

    /// Consumes the writer, returning bytes and the exact bit length.
    pub fn into_bytes(self) -> (Vec<u8>, usize) {
        (self.buf, self.bit_len)
    }

    /// Writes the low `num_bits` of `value`. Values that do not fit are
    /// truncated to `num_bits` (callers should range-check beforehand).
    ///
    /// # Panics
    /// Debug builds panic if `num_bits` is outside `1..=64`.
    #[inline]
    pub fn write_bits(&mut self, value: u64, num_bits: u32) {
        debug_assert!((1..=64).contains(&num_bits), "bit count out of range");
        let mut value = if num_bits == 64 {
            value
        } else {
            value & ((1u64 << num_bits) - 1)
        };
        let mut remaining = num_bits as usize;
        while remaining > 0 {
            let byte_idx = self.bit_len / 8;
            let bit_off = self.bit_len % 8;
            if bit_off == 0 {
                self.buf.push(0);
            }
            let space = 8 - bit_off;
            let chunk = space.min(remaining);
            let mask = byte_mask(chunk);
            self.buf[byte_idx] |= ((value as u8) & mask) << bit_off;
            value >>= chunk;
            self.bit_len += chunk;
            remaining -= chunk;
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
        let rem = self.bit_len % 8;
        if rem != 0 {
            self.write_bits(0, (8 - rem) as u32);
        }
    }
}

/// Mask for the low `chunk` bits of a byte; `chunk` may be 8, where a
/// literal `1u8 << 8` would overflow.
fn byte_mask(chunk: usize) -> u8 {
    if chunk >= 8 { 0xFF } else { (1u8 << chunk) - 1 }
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
        if !(1..=64).contains(&num_bits) {
            return Err(invalid_bit_count(num_bits));
        }
        if self.remaining() < num_bits as usize {
            return Err(overrun(num_bits, self.remaining() as u32));
        }
        let mut value = 0u64;
        let mut written = 0usize;
        let mut remaining = num_bits as usize;
        while remaining > 0 {
            let byte_idx = self.bit_pos / 8;
            let bit_off = self.bit_pos % 8;
            let space = 8 - bit_off;
            let chunk = space.min(remaining);
            let mask = byte_mask(chunk);
            let bits = (self.buf[byte_idx] >> bit_off) & mask;
            value |= u64::from(bits) << written;
            written += chunk;
            self.bit_pos += chunk;
            remaining -= chunk;
        }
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
