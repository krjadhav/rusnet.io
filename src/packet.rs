//! Byte-level packet reading and writing.
//!
//! The wire format is little-endian throughout: game traffic almost always
//! flows between machines of the same endianness, and little-endian matches
//! every mainstream desktop/console/embedded target, so we skip the byte-swap
//! branch on the hot path. All multi-byte integers and floats are written in
//! little-endian order; the reader reverses the same order.

use thiserror::Error;

/// Errors produced by packet reads and writes.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PacketError {
    /// A read ran past the end of the buffer.
    #[error("buffer underflow: needed {needed} bytes, only {remaining} remaining")]
    Underflow { needed: usize, remaining: usize },

    /// A length-prefixed field exceeded what the prefix can encode.
    #[error("length {len} exceeds maximum encodable length {max}")]
    LengthOverflow { len: usize, max: usize },

    /// A bool was encoded as something other than 0 or 1.
    #[error("invalid bool byte: {0}")]
    InvalidBool(u8),

    /// A string field held bytes that are not valid UTF-8.
    #[error("string field is not valid utf-8")]
    InvalidUtf8,
}

/// Maximum payload of a length-prefixed field (u16 length prefix).
pub const MAX_FIELD_LEN: usize = u16::MAX as usize;

/// Appends values to a packet buffer in wire format.
#[derive(Debug, Default, Clone)]
pub struct PacketWriter {
    buf: Vec<u8>,
}

impl PacketWriter {
    /// Creates an empty writer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an empty writer with room for `capacity` bytes.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buf: Vec::with_capacity(capacity),
        }
    }

    /// Bytes written so far.
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf
    }

    /// Number of bytes written so far.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// True when nothing has been written.
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Consumes the writer and returns the packet bytes.
    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    /// Clears the buffer, keeping the allocation for reuse.
    pub fn clear(&mut self) {
        self.buf.clear();
    }

    pub fn write_u8(&mut self, value: u8) {
        self.buf.push(value);
    }

    pub fn write_u16(&mut self, value: u16) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    pub fn write_u32(&mut self, value: u32) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    pub fn write_u64(&mut self, value: u64) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    pub fn write_i32(&mut self, value: i32) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    pub fn write_f32(&mut self, value: f32) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// Writes a bool as a single byte: 0 or 1.
    pub fn write_bool(&mut self, value: bool) {
        self.buf.push(u8::from(value));
    }

    /// Appends raw bytes with no length prefix.
    pub fn write_raw(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    /// Writes a u16 length prefix followed by the bytes.
    pub fn write_bytes(&mut self, data: &[u8]) -> Result<(), PacketError> {
        let len = checked_len(data.len())?;
        self.write_u16(len);
        self.write_raw(data);
        Ok(())
    }

    /// Writes a string as a u16 length prefix plus UTF-8 bytes.
    pub fn write_str(&mut self, value: &str) -> Result<(), PacketError> {
        self.write_bytes(value.as_bytes())
    }
}

/// Reads values from a packet buffer in wire format.
#[derive(Debug, Clone)]
pub struct PacketReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> PacketReader<'a> {
    /// Creates a reader over `buf`.
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    /// Bytes not yet consumed.
    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    /// True when every byte has been consumed.
    pub fn is_empty(&self) -> bool {
        self.remaining() == 0
    }

    /// The unread tail of the buffer.
    pub fn rest(&self) -> &'a [u8] {
        &self.buf[self.pos..]
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], PacketError> {
        if self.remaining() < n {
            return Err(PacketError::Underflow {
                needed: n,
                remaining: self.remaining(),
            });
        }
        let out = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(out)
    }

    pub fn read_u8(&mut self) -> Result<u8, PacketError> {
        Ok(self.take(1)?[0])
    }

    pub fn read_u16(&mut self) -> Result<u16, PacketError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    pub fn read_u32(&mut self) -> Result<u32, PacketError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn read_u64(&mut self) -> Result<u64, PacketError> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    pub fn read_i32(&mut self) -> Result<i32, PacketError> {
        let b = self.take(4)?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn read_f32(&mut self) -> Result<f32, PacketError> {
        let b = self.take(4)?;
        Ok(f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// Reads a bool; any byte other than 0 or 1 is a protocol error.
    pub fn read_bool(&mut self) -> Result<bool, PacketError> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(PacketError::InvalidBool(other)),
        }
    }

    /// Reads exactly `n` raw bytes.
    pub fn read_raw(&mut self, n: usize) -> Result<&'a [u8], PacketError> {
        self.take(n)
    }

    /// Reads a u16 length prefix, then that many bytes.
    pub fn read_bytes(&mut self) -> Result<&'a [u8], PacketError> {
        let len = self.read_u16()? as usize;
        self.take(len)
    }

    /// Reads a length-prefixed UTF-8 string.
    pub fn read_str(&mut self) -> Result<&'a str, PacketError> {
        let bytes = self.read_bytes()?;
        core::str::from_utf8(bytes).map_err(|_| PacketError::InvalidUtf8)
    }
}

fn checked_len(len: usize) -> Result<u16, PacketError> {
    u16::try_from(len).map_err(|_| PacketError::LengthOverflow {
        len,
        max: MAX_FIELD_LEN,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primitive_round_trip() {
        let mut w = PacketWriter::new();
        w.write_u8(0xAB);
        w.write_u16(0xBEEF);
        w.write_u32(0xDEAD_BEEF);
        w.write_u64(0x0123_4567_89AB_CDEF);
        w.write_i32(-123_456);
        w.write_f32(3.5);
        w.write_bool(true);
        w.write_bool(false);

        let mut r = PacketReader::new(w.as_bytes());
        assert_eq!(r.read_u8().unwrap(), 0xAB);
        assert_eq!(r.read_u16().unwrap(), 0xBEEF);
        assert_eq!(r.read_u32().unwrap(), 0xDEAD_BEEF);
        assert_eq!(r.read_u64().unwrap(), 0x0123_4567_89AB_CDEF);
        assert_eq!(r.read_i32().unwrap(), -123_456);
        assert_eq!(r.read_f32().unwrap(), 3.5);
        assert!(r.read_bool().unwrap());
        assert!(!r.read_bool().unwrap());
        assert!(r.is_empty());
    }

    #[test]
    fn wire_format_is_little_endian() {
        let mut w = PacketWriter::new();
        w.write_u32(0x0102_0304);
        assert_eq!(w.as_bytes(), &[0x04, 0x03, 0x02, 0x01]);
    }

    #[test]
    fn bytes_and_str_round_trip() {
        let mut w = PacketWriter::new();
        w.write_bytes(&[1, 2, 3]).unwrap();
        w.write_str("hello, rusnet").unwrap();

        let mut r = PacketReader::new(w.as_bytes());
        assert_eq!(r.read_bytes().unwrap(), &[1, 2, 3]);
        assert_eq!(r.read_str().unwrap(), "hello, rusnet");
        assert!(r.is_empty());
    }

    #[test]
    fn underflow_is_typed_error() {
        let mut r = PacketReader::new(&[0x01]);
        assert_eq!(
            r.read_u32(),
            Err(PacketError::Underflow {
                needed: 4,
                remaining: 1
            })
        );
        // The failed read must not consume anything.
        assert_eq!(r.remaining(), 1);
        assert_eq!(r.read_u8().unwrap(), 0x01);
    }

    #[test]
    fn length_prefix_beyond_buffer_is_underflow() {
        // Prefix claims 100 bytes, buffer holds 2.
        let mut r = PacketReader::new(&[100, 0, 0xAA, 0xBB]);
        assert_eq!(
            r.read_bytes(),
            Err(PacketError::Underflow {
                needed: 100,
                remaining: 2
            })
        );
    }

    #[test]
    fn oversized_field_rejected_on_write() {
        let mut w = PacketWriter::new();
        let big = vec![0u8; MAX_FIELD_LEN + 1];
        assert_eq!(
            w.write_bytes(&big),
            Err(PacketError::LengthOverflow {
                len: MAX_FIELD_LEN + 1,
                max: MAX_FIELD_LEN
            })
        );
        assert!(w.is_empty());
    }

    #[test]
    fn invalid_bool_rejected() {
        let mut r = PacketReader::new(&[2]);
        assert_eq!(r.read_bool(), Err(PacketError::InvalidBool(2)));
    }

    #[test]
    fn invalid_utf8_rejected() {
        // Length 2, bytes 0xFF 0xFE — not valid UTF-8.
        let mut r = PacketReader::new(&[2, 0, 0xFF, 0xFE]);
        assert_eq!(r.read_str(), Err(PacketError::InvalidUtf8));
    }

    #[test]
    fn writer_reuse_via_clear() {
        let mut w = PacketWriter::with_capacity(64);
        w.write_u32(1);
        w.clear();
        w.write_u16(7);
        assert_eq!(w.as_bytes(), &[7, 0]);
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn u8_round_trip(v in any::<u8>()) {
            let mut w = PacketWriter::new();
            w.write_u8(v);
            assert_eq!(PacketReader::new(w.as_bytes()).read_u8().unwrap(), v);
        }

        #[test]
        fn u16_round_trip(v in any::<u16>()) {
            let mut w = PacketWriter::new();
            w.write_u16(v);
            assert_eq!(PacketReader::new(w.as_bytes()).read_u16().unwrap(), v);
        }

        #[test]
        fn u32_round_trip(v in any::<u32>()) {
            let mut w = PacketWriter::new();
            w.write_u32(v);
            assert_eq!(PacketReader::new(w.as_bytes()).read_u32().unwrap(), v);
        }

        #[test]
        fn u64_round_trip(v in any::<u64>()) {
            let mut w = PacketWriter::new();
            w.write_u64(v);
            assert_eq!(PacketReader::new(w.as_bytes()).read_u64().unwrap(), v);
        }

        #[test]
        fn i32_round_trip(v in any::<i32>()) {
            let mut w = PacketWriter::new();
            w.write_i32(v);
            assert_eq!(PacketReader::new(w.as_bytes()).read_i32().unwrap(), v);
        }

        #[test]
        fn f32_round_trip_bits(v in any::<f32>()) {
            // Compare bit patterns so NaN payloads survive the trip.
            let mut w = PacketWriter::new();
            w.write_f32(v);
            let out = PacketReader::new(w.as_bytes()).read_f32().unwrap();
            assert_eq!(out.to_bits(), v.to_bits());
        }

        #[test]
        fn bool_round_trip(v in any::<bool>()) {
            let mut w = PacketWriter::new();
            w.write_bool(v);
            assert_eq!(PacketReader::new(w.as_bytes()).read_bool().unwrap(), v);
        }

        #[test]
        fn bytes_round_trip(v in proptest::collection::vec(any::<u8>(), 0..1024)) {
            let mut w = PacketWriter::new();
            w.write_bytes(&v).unwrap();
            assert_eq!(PacketReader::new(w.as_bytes()).read_bytes().unwrap(), v.as_slice());
        }

        #[test]
        fn string_round_trip(v in ".*") {
            let mut w = PacketWriter::new();
            w.write_str(&v).unwrap();
            assert_eq!(PacketReader::new(w.as_bytes()).read_str().unwrap(), v.as_str());
        }

        #[test]
        fn sequence_round_trip(values in proptest::collection::vec(any::<u64>(), 0..256)) {
            let mut w = PacketWriter::new();
            for v in &values {
                w.write_u64(*v);
            }
            let mut r = PacketReader::new(w.as_bytes());
            for v in &values {
                assert_eq!(r.read_u64().unwrap(), *v);
            }
            assert!(r.is_empty());
        }

        /// Truncating a valid packet anywhere must produce an error, never a panic.
        #[test]
        fn truncation_never_panics(
            values in proptest::collection::vec(any::<u32>(), 1..64),
            cut in any::<usize>(),
        ) {
            let mut w = PacketWriter::new();
            for v in &values {
                w.write_u32(*v);
            }
            let bytes = w.into_bytes();
            let cut = cut % (bytes.len() + 1);
            let mut r = PacketReader::new(&bytes[..cut]);
            for _ in 0..values.len() {
                if r.read_u32().is_err() {
                    return Ok(());
                }
            }
            // Only reachable when cut == bytes.len().
            assert_eq!(cut, bytes.len());
        }
    }
}
