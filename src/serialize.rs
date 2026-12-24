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
/// [`Quantizer::max_error`]: half a quantization step plus the rounding of
/// the decoded `f32`. Values outside the range clamp.
///
/// The scale factors are precomputed at construction, so encoding and
/// decoding are a multiply each instead of a division per float. Construct
/// once and reuse: constructing per field would put the divisions back on
/// the hot path. Fields are private so the cached factors cannot go stale
/// through mutation; read them back with [`Quantizer::min`],
/// [`Quantizer::max`] and [`Quantizer::bits`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Quantizer {
    min: f32,
    max: f32,
    /// Largest raw value, `2^bits - 1` (so `bits` is recoverable from
    /// it and needs no field of its own).
    levels: u32,
    /// f32 decode step for the fast path in [`Quantizer::decode`], or
    /// 0.0 when that path is not usable (bit width over 20, a span
    /// whose step is not a normal f32, or no nearby f32 step that
    /// reproduces `max` exactly at `levels`).
    decode_step32: f32,
    /// `levels / (max - min)`, for encode.
    encode_scale: f64,
    /// `(max - min) / levels`, for decode.
    decode_step: f64,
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
        let levels = ((1u64 << bits) - 1) as u32;
        // Exact span in f64, not `max - min` in f32: the f32 subtraction
        // rounds the span by up to half an ulp, which shifts the whole
        // quantization grid off `[min, max]` (by up to 2^8 levels at
        // bits = 32) and breaks the error bound below.
        let span = max as f64 - min as f64;
        let decode_step = span / levels as f64;
        Ok(Self {
            min,
            max,
            levels,
            decode_step32: Self::fast_decode_step(min, max, bits, levels, span, decode_step),
            // Encode in f64: for bits > 20 the scaled value exceeds
            // f32's 24-bit mantissa, and f32 arithmetic each rounds by
            // up to half an ulp at the magnitude of the *range* — at
            // high bit widths that is many quantization steps, far past
            // the half-step bound. Decode keeps an f64 path for those
            // widths; see `fast_decode_step` for when f32 is safe.
            encode_scale: levels as f64 / span,
            decode_step,
        })
    }

    /// Lower bound of the quantized range.
    pub fn min(&self) -> f32 {
        self.min
    }

    /// Upper bound of the quantized range.
    pub fn max(&self) -> f32 {
        self.max
    }

    /// Bit width of the encoded values.
    pub fn bits(&self) -> u32 {
        32 - self.levels.leading_zeros()
    }

    /// Picks the f32 step for the fast decode path, or 0.0 to disable
    /// it. f32 decode (`min + raw as f32 * step`) vectorizes where the
    /// f64 path is scalar, but each f32 rounding is up to half an ulp
    /// at the magnitude of the range: past ~20 bits that is a large
    /// fraction of a step, so wider quantizers stay on f64. The step
    /// must also be a normal f32 and the span must fit comfortably in
    /// f32, or the product `raw * step` could overflow/underflow
    /// where the f64 path is exact. Finally the step (within one ulp
    /// of the exact step, searched here at construction) must
    /// reproduce `max` exactly at `raw == levels`, so endpoints stay
    /// exact and, by monotonicity, no decoded value leaves
    /// `[min, max]`; ranges where no nearby step does that (about 2%
    /// of random ranges) fall back to f64.
    fn fast_decode_step(
        min: f32,
        max: f32,
        bits: u32,
        levels: u32,
        span: f64,
        decode_step: f64,
    ) -> f32 {
        if bits > 20 || span > f32::MAX as f64 * 0.5 {
            return 0.0;
        }
        let base = decode_step as f32;
        if !base.is_normal() {
            return 0.0;
        }
        for offset in [0, 1, -1] {
            let candidate = f32::from_bits(base.to_bits().wrapping_add(offset as u32));
            if min + levels as f32 * candidate == max {
                return candidate;
            }
        }
        0.0
    }

    /// Worst-case reconstruction error for values inside `[min, max]`.
    ///
    /// Two terms: half a quantization step, `(max - min) / (2 * levels)`,
    /// from rounding to the nearest level on encode; plus half an ulp of
    /// `f32` at the magnitude of the larger endpoint, from rounding the
    /// decoded value to `f32`. (The second term dominates once the step
    /// is finer than `f32` can represent near the endpoints — at high
    /// bit widths the decoded `f32`, not the quantization, is the
    /// limit.) When the f32 fast decode path is active there is a
    /// third term, computed from this quantizer's actual step: the
    /// step's deviation from the exact step scaled by `levels`, plus
    /// the rounding of the f32 product. It is at most about
    /// `span * 2^-22` in the worst case (typically half that) —
    /// a few percent of the half-step at 16 bits, up to about half
    /// of it at 20 bits. The f64 intermediates contribute a relative
    /// error under 2^-50, covered by the small slack factor; the
    /// result is rounded up to the next `f32` so the returned value
    /// never understates the bound.
    pub fn max_error(&self) -> f32 {
        let span = self.max as f64 - self.min as f64;
        let half_step = span / (2.0 * self.levels as f64);
        let output_rounding = 0.5 * f32::EPSILON as f64 * self.min.abs().max(self.max.abs()) as f64;
        let fast_path = if self.decode_step32 != 0.0 {
            let step_deviation =
                self.levels as f64 * (self.decode_step32 as f64 - self.decode_step).abs();
            step_deviation + (span + step_deviation) * 2f64.powi(-24)
        } else {
            0.0
        };
        let bound = (half_step + output_rounding + fast_path) * (1.0 + 1e-6);
        let rounded = bound as f32;
        if (rounded as f64) < bound {
            f32::from_bits(rounded.to_bits() + 1)
        } else {
            rounded
        }
    }

    /// Encodes `value` as an unsigned integer in `0..=2^bits - 1`.
    ///
    /// Non-finite values clamp like finite ones (`+inf` to `max`, `-inf`
    /// to `min`); `NaN` encodes as 0.
    #[inline]
    pub fn encode(&self, value: f32) -> u32 {
        let clamped = value.clamp(self.min, self.max);
        // The scaled value is non-negative (clamped >= min, scale >= 0),
        // so `+ 0.5` then truncating cast is round-half-away-from-zero
        // without the software `f64::round` sequence the baseline target
        // (no SSE4.1 `roundsd`) emits. Identical to `.round() as u32` for
        // every non-negative scaled value except the single f64 just
        // below 0.5, where the addition rounds up to 1.0 and the result
        // is one level high — under 2^-53 of a step past the half-step
        // error bound. NaN propagates through clamp and the addition,
        // and `NaN as u32` is 0, exactly as with `.round()`.
        // Subtract in f64 too: `(clamped - min)` in f32 rounds by up to
        // half an ulp at the magnitude of the span, which at high bit
        // widths is many steps and on its own nearly exhausts the
        // `max_error` budget.
        (((clamped as f64 - self.min as f64) * self.encode_scale) + 0.5) as u32
    }

    /// Decodes an integer produced by [`Quantizer::encode`].
    ///
    /// Values above `levels` clamp to `max`. At bit widths up to 20
    /// (where the f32 roundings are a small, accounted fraction of a
    /// step; see [`Quantizer::max_error`]) this takes an f32 fast
    /// path when construction found an endpoint-exact f32 step, and
    /// the exact f64 path otherwise.
    #[inline]
    pub fn decode(&self, raw: u32) -> f32 {
        if self.decode_step32 != 0.0 {
            self.min + raw.min(self.levels) as f32 * self.decode_step32
        } else {
            (self.min as f64 + raw.min(self.levels) as f64 * self.decode_step) as f32
        }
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
    fn quantizer_accessors_and_endpoints() {
        // Endpoints must survive the precomputed scale/step exactly, and
        // the accessors must report the construction parameters.
        for bits in [1, 8, 16, 24, 32] {
            let q = Quantizer::new(-2048.0, 2048.0, bits).unwrap();
            assert_eq!((q.min(), q.max(), q.bits()), (-2048.0, 2048.0, bits));
            assert_eq!(q.encode(-2048.0), 0);
            assert_eq!(q.encode(2048.0), ((1u64 << bits) - 1) as u32);
            assert_eq!(q.decode(0), -2048.0);
            assert_eq!(q.decode(u32::MAX), 2048.0);
            // Midpoint round-trips within the advertised bound even at
            // widths where the scaled value needs the f64 intermediate.
            let err = (q.decode(q.encode(0.0)) - 0.0).abs();
            assert!(err <= q.max_error() + 1e-3, "bits={bits} err={err}");
        }
    }

    #[test]
    fn quantizer_encode_half_cases_and_nonfinite() {
        // Range 0..=255 at 8 bits has encode_scale exactly 1, so the
        // scaled value is the input itself and half cases are exact.
        let q = Quantizer::new(0.0, 255.0, 8).unwrap();
        for k in 0..=254u32 {
            // Exact halves round away from zero (up, here).
            assert_eq!(q.encode(k as f32 + 0.5), k + 1, "k={k}");
            assert_eq!(q.encode(k as f32), k, "k={k}");
        }
        assert_eq!(q.encode(255.0), 255);
        // One f32 ulp either side of a half.
        let below_half = f32::from_bits(0.5f32.to_bits() - 1);
        let above_half = f32::from_bits(0.5f32.to_bits() + 1);
        assert_eq!(q.encode(below_half), 0);
        assert_eq!(q.encode(above_half), 1);
        let below_one_half = f32::from_bits(1.5f32.to_bits() - 1);
        assert_eq!(q.encode(below_one_half), 1);
        // Non-finite inputs: infinities clamp to the endpoints, NaN is 0
        // (the pre-existing `.round() as u32` behaviour, preserved).
        assert_eq!(q.encode(f32::INFINITY), 255);
        assert_eq!(q.encode(f32::NEG_INFINITY), 0);
        assert_eq!(q.encode(f32::NAN), 0);
        // Same at full width, where the scaled value nears 2^32.
        let wide = Quantizer::new(-2048.0, 2048.0, 32).unwrap();
        assert_eq!(wide.encode(f32::INFINITY), u32::MAX);
        assert_eq!(wide.encode(f32::NEG_INFINITY), 0);
        assert_eq!(wide.encode(f32::NAN), 0);
        assert_eq!(wide.encode(2048.0), u32::MAX);
        assert_eq!(wide.encode(-2048.0), 0);
    }

    #[test]
    fn quantizer_high_bits_error_bound_regression() {
        // Proptest found this case on 2026-12-22: with f32 decode
        // arithmetic the reconstruction error was 0.000977, past the
        // advertised bound, because each f32 rounding in decode is up
        // to half an ulp at the magnitude of the range (~0.0005 here),
        // many 26-bit steps. The f64 intermediates must keep the error
        // within `max_error` with no extra ulp budget.
        let (min, span, bits, t) = (-4119.417f32, 10689.619f32, 26u32, 0.89538616f32);
        let q = Quantizer::new(min, min + span, bits).unwrap();
        let v = min + t * span;
        let err = (q.decode(q.encode(v)) - v).abs();
        assert!(err <= q.max_error(), "err={err} bound={}", q.max_error());

        // Endpoints are exact even for ranges whose span is not
        // representable in f32, at every width.
        for (min, max) in [(-4119.417f32, 6570.202f32), (0.1, 0.3), (-1.0e6, 3.7e5)] {
            for bits in [1, 8, 16, 24, 26, 32] {
                let q = Quantizer::new(min, max, bits).unwrap();
                let levels = ((1u64 << bits) - 1) as u32;
                assert_eq!(q.encode(min), 0, "min={min} bits={bits}");
                assert_eq!(q.encode(max), levels, "max={max} bits={bits}");
                assert_eq!(q.decode(0), min, "min={min} bits={bits}");
                assert_eq!(q.decode(levels), max, "max={max} bits={bits}");
            }
        }
    }

    #[test]
    fn quantizer_fast_decode_endpoints_and_fallbacks() {
        // The f32 fast decode path (bits <= 20) must keep endpoints
        // exact, stay inside [min, max], and stay within max_error,
        // including ranges where it must fall back to f64: a span too
        // large for f32 products, and a subnormal span whose step is
        // not a normal f32.
        for (min, max) in [
            (-2048.0f32, 2048.0f32),
            (-0.001, 0.002),
            (0.1, 0.3),
            (-4119.417, 6570.202),
            (-3.0e38, 3.0e38),
            (0.0, 1.0e-42),
            (1000.0, 1001.0),
        ] {
            for bits in [1, 8, 12, 16, 20, 21] {
                let q = Quantizer::new(min, max, bits).unwrap();
                let levels = ((1u64 << bits) - 1) as u32;
                assert_eq!(q.decode(0), min, "min={min} max={max} bits={bits}");
                assert_eq!(q.decode(levels), max, "min={min} max={max} bits={bits}");
                assert_eq!(q.decode(u32::MAX), max, "min={min} max={max} bits={bits}");
                for i in 0..=64u32 {
                    let raw = (levels as u64 * i as u64 / 64) as u32;
                    let v = q.decode(raw);
                    assert!(
                        (min..=max).contains(&v),
                        "decode({raw})={v} outside [{min}, {max}] bits={bits}"
                    );
                    let err = (q.decode(q.encode(v)) - v).abs();
                    assert!(err <= q.max_error(), "err={err} bound={}", q.max_error());
                }
            }
        }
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
            // `max_error` already includes the f32 output rounding, so
            // the bound must hold exactly, with no extra ulp budget.
            prop_assert!(err <= q.max_error(), "err={err} bound={}", q.max_error());
        }

        /// Encode matches the reference `round()` formula, including
        /// values outside the range (which clamp). The one permitted
        /// deviation is the documented f64 edge: a scaled value within
        /// half an ulp below 0.5 rounds up to level 1 instead of 0.
        #[test]
        fn quantizer_encode_matches_round_reference(
            min in -10000.0f32..0.0,
            span in 0.1f32..20000.0,
            bits in 1u32..=32,
            t in -0.1f32..=1.1,
        ) {
            let max = min + span;
            let q = Quantizer::new(min, max, bits).unwrap();
            let v = min + t * span;
            let levels = ((1u64 << bits) - 1) as u32;
            let scaled = (v.clamp(min, max) as f64 - min as f64)
                * (levels as f64 / (max as f64 - min as f64));
            let reference = scaled.round() as u32;
            let got = q.encode(v);
            prop_assert!(
                got == reference || (scaled < 0.5 && got == reference + 1),
                "v={v} scaled={scaled} got={got} reference={reference}"
            );
        }
    }
}
