//! Serialization strategies.
//!
//! Two layers live here:
//!
//! 1. The [`Serialize`] trait — typed values to and from the byte-level
//!    [`PacketWriter`]/[`PacketReader`] from chapter 1. This is the
//!    correctness baseline: every field is fixed-width, no compression.
//! 2. [`Quantizer`] — fixed-point float packing for the bit-level writer
//!    from this chapter, where a float in a known range costs exactly
//!    `bits` bits instead of 32.
//!
//! A third strategy, `bitcode`, is available behind the `bitcode` feature
//! flag as an external baseline for benchmarks.

use crate::packet::{PacketError, PacketReader, PacketWriter};

/// A value that can write itself to a packet and read itself back.
///
/// Implementations must be symmetric: for any `v`, writing `v` then reading
/// from the resulting bytes yields a value equal to `v`.
pub trait Serialize: Sized {
    /// Appends `self` to `w` in wire format.
    fn write(&self, w: &mut PacketWriter) -> Result<(), PacketError>;

    /// Reads a value from `r`. On error the reader position is undefined
    /// for composite types; treat the whole packet as poisoned.
    fn read(r: &mut PacketReader<'_>) -> Result<Self, PacketError>;
}

macro_rules! impl_serialize_int {
    ($ty:ty, $write:ident, $read:ident) => {
        impl Serialize for $ty {
            fn write(&self, w: &mut PacketWriter) -> Result<(), PacketError> {
                w.$write(*self);
                Ok(())
            }
            fn read(r: &mut PacketReader<'_>) -> Result<Self, PacketError> {
                r.$read()
            }
        }
    };
}

impl_serialize_int!(u8, write_u8, read_u8);
impl_serialize_int!(u16, write_u16, read_u16);
impl_serialize_int!(u32, write_u32, read_u32);
impl_serialize_int!(u64, write_u64, read_u64);
impl_serialize_int!(i32, write_i32, read_i32);
impl_serialize_int!(f32, write_f32, read_f32);

impl Serialize for bool {
    fn write(&self, w: &mut PacketWriter) -> Result<(), PacketError> {
        w.write_bool(*self);
        Ok(())
    }
    fn read(r: &mut PacketReader<'_>) -> Result<Self, PacketError> {
        r.read_bool()
    }
}

impl Serialize for String {
    fn write(&self, w: &mut PacketWriter) -> Result<(), PacketError> {
        w.write_str(self)
    }
    fn read(r: &mut PacketReader<'_>) -> Result<Self, PacketError> {
        Ok(r.read_str()?.to_owned())
    }
}

/// Sequences are a u16 element count followed by each element.
/// `Vec<u8>` therefore encodes identically to a raw length-prefixed blob.
impl<T: Serialize> Serialize for Vec<T> {
    fn write(&self, w: &mut PacketWriter) -> Result<(), PacketError> {
        let count = u16::try_from(self.len()).map_err(|_| PacketError::LengthOverflow {
            len: self.len(),
            max: u16::MAX as usize,
        })?;
        w.write_u16(count);
        for item in self {
            item.write(w)?;
        }
        Ok(())
    }
    fn read(r: &mut PacketReader<'_>) -> Result<Self, PacketError> {
        let count = r.read_u16()? as usize;
        let mut out = Vec::with_capacity(count.min(4096));
        for _ in 0..count {
            out.push(T::read(r)?);
        }
        Ok(out)
    }
}

/// Options are a presence bit followed by the value when present.
impl<T: Serialize> Serialize for Option<T> {
    fn write(&self, w: &mut PacketWriter) -> Result<(), PacketError> {
        match self {
            Some(v) => {
                w.write_bool(true);
                v.write(w)
            }
            None => {
                w.write_bool(false);
                Ok(())
            }
        }
    }
    fn read(r: &mut PacketReader<'_>) -> Result<Self, PacketError> {
        if r.read_bool()? {
            Ok(Some(T::read(r)?))
        } else {
            Ok(None)
        }
    }
}

/// Fixed-point float packing for bit-level streams.
///
/// Maps `[min, max]` onto `0..=2^bits - 1`. Reconstruction error is at most
/// half a step, `(max - min) / 2^bits`. Values outside the range clamp.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Quantizer {
    pub min: f32,
    pub max: f32,
    pub bits: u32,
}

impl Quantizer {
    /// Creates a quantizer. `bits` must be in `1..=32` and `max > min`.
    pub fn new(min: f32, max: f32, bits: u32) -> Result<Self, QuantizeError> {
        if !(1..=32).contains(&bits) {
            return Err(QuantizeError::InvalidBitCount(bits));
        }
        if !min.is_finite() || !max.is_finite() || max <= min {
            return Err(QuantizeError::InvalidRange { min, max });
        }
        Ok(Self { min, max, bits })
    }

    /// Worst-case reconstruction error: half a quantization step.
    pub fn max_error(&self) -> f32 {
        (self.max - self.min) / ((1u64 << self.bits) as f32)
    }

    /// Encodes `value` as an unsigned integer in `0..=2^bits - 1`.
    pub fn encode(&self, value: f32) -> u32 {
        let clamped = value.clamp(self.min, self.max);
        // f64 intermediate: for bits > 20 the product t * levels exceeds
        // f32's 24-bit mantissa and the rounding error eats the half-step
        // bound.
        let t = (clamped - self.min) as f64 / (self.max - self.min) as f64;
        let levels = (1u64 << self.bits) - 1;
        (t * levels as f64).round() as u32
    }

    /// Decodes an integer produced by [`Quantizer::encode`].
    pub fn decode(&self, raw: u32) -> f32 {
        let levels = (1u64 << self.bits) - 1;
        let t = raw.min(levels as u32) as f32 / levels as f32;
        self.min + t * (self.max - self.min)
    }
}

/// Errors from [`Quantizer`] construction.
#[derive(Debug, thiserror::Error, Clone, PartialEq)]
pub enum QuantizeError {
    /// Bit counts must be in `1..=32`.
    #[error("invalid quantization bit count {0}; must be in 1..=32")]
    InvalidBitCount(u32),

    /// Range must be finite with `max > min`.
    #[error("invalid quantization range [{min}, {max}]")]
    InvalidRange { min: f32, max: f32 },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vec_u8_encodes_as_length_prefixed_blob() {
        let v = vec![1u8, 2, 3];
        let mut w = PacketWriter::new();
        v.write(&mut w).unwrap();
        assert_eq!(w.as_bytes(), &[3, 0, 1, 2, 3]);
    }

    #[test]
    fn option_round_trip() {
        for v in [None, Some(7u32)] {
            let mut w = PacketWriter::new();
            v.write(&mut w).unwrap();
            let out = Option::<u32>::read(&mut PacketReader::new(w.as_bytes())).unwrap();
            assert_eq!(out, v);
        }
    }

    #[test]
    fn nested_vec_round_trip() {
        let v = vec![vec![1u32, 2], vec![], vec![3]];
        let mut w = PacketWriter::new();
        v.write(&mut w).unwrap();
        let out = Vec::<Vec<u32>>::read(&mut PacketReader::new(w.as_bytes())).unwrap();
        assert_eq!(out, v);
    }

    #[test]
    fn quantizer_error_bound() {
        let q = Quantizer::new(-1000.0, 1000.0, 16).unwrap();
        for v in [-1000.0, -999.9, -0.001, 0.0, 0.5, 123.456, 999.9, 1000.0] {
            let err = (q.decode(q.encode(v)) - v).abs();
            assert!(err <= q.max_error() + 1e-3, "v={v} err={err}");
        }
    }

    #[test]
    fn quantizer_clamps_out_of_range() {
        let q = Quantizer::new(0.0, 1.0, 8).unwrap();
        assert_eq!(q.encode(-5.0), 0);
        assert_eq!(q.encode(5.0), 255);
        assert_eq!(q.decode(q.encode(-5.0)), 0.0);
        assert_eq!(q.decode(q.encode(5.0)), 1.0);
    }

    #[test]
    fn quantizer_rejects_bad_config() {
        assert!(Quantizer::new(0.0, 1.0, 0).is_err());
        assert!(Quantizer::new(0.0, 1.0, 33).is_err());
        assert!(Quantizer::new(1.0, 1.0, 8).is_err());
        assert!(Quantizer::new(f32::NAN, 1.0, 8).is_err());
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    fn round_trip<T: Serialize + PartialEq + std::fmt::Debug>(v: &T) {
        let mut w = PacketWriter::new();
        v.write(&mut w).unwrap();
        let out = T::read(&mut PacketReader::new(w.as_bytes())).unwrap();
        assert_eq!(&out, v);
    }

    proptest! {
        #[test]
        fn primitives(v in any::<(u8, u16, u32, u64, i32, bool)>()) {
            round_trip(&v.0);
            round_trip(&v.1);
            round_trip(&v.2);
            round_trip(&v.3);
            round_trip(&v.4);
            round_trip(&v.5);
        }

        #[test]
        fn f32_bits(v in any::<f32>()) {
            let mut w = PacketWriter::new();
            v.write(&mut w).unwrap();
            let out = f32::read(&mut PacketReader::new(w.as_bytes())).unwrap();
            assert_eq!(out.to_bits(), v.to_bits());
        }

        #[test]
        fn strings(v in ".*") {
            round_trip(&v);
        }

        #[test]
        fn vecs(v in proptest::collection::vec(any::<u32>(), 0..512)) {
            round_trip(&v);
        }

        #[test]
        fn options(v in proptest::option::of(any::<u64>())) {
            round_trip(&v);
        }

        /// Quantized floats stay within the advertised error bound.
        #[test]
        fn quantizer_bound(
            min in -10000.0f32..0.0,
            span in 0.1f32..20000.0,
            bits in 4u32..=32,
            t in 0.0f32..=1.0,
        ) {
            let max = min + span;
            let q = Quantizer::new(min, max, bits).unwrap();
            let v = min + t * span;
            let err = (q.decode(q.encode(v)) - v).abs();
            // Budget: half a quantization step, plus one ulp of f32 at the
            // magnitude of the output (the decode result is an f32).
            let ulp = f32::EPSILON * min.abs().max(max.abs());
            prop_assert!(err <= q.max_error() * 1.01 + ulp, "err={err} bound={}", q.max_error());
        }
    }
}
