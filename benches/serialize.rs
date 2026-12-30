//! Compare snapshot encodings for the same 64 entities.

use criterion::{Criterion, black_box, criterion_group, criterion_main};
use rusnet::bits::{BitReader, BitWriter};
use rusnet::packet::{PacketReader, PacketWriter};
use rusnet::serialize::{Quantizer, Serialize};

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    feature = "rkyv",
    derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)
)]
struct Entity {
    id: u32,
    pos: [f32; 3],
    vel: [f32; 3],
    health: u32, // 0..=100
    alive: bool,
}

#[cfg(feature = "bitcode")]
#[derive(Debug, Clone, PartialEq, bitcode::Encode, bitcode::Decode)]
struct EntityBitcode {
    id: u32,
    pos: [f32; 3],
    vel: [f32; 3],
    health: u32,
    alive: bool,
}

fn sample_snapshot(n: u32) -> Vec<Entity> {
    (0..n)
        .map(|i| Entity {
            id: i,
            pos: [i as f32 * 3.25 - 100.0, 42.5, -(i as f32)],
            vel: [1.0, -2.0, 0.5 * i as f32 % 60.0 - 30.0],
            health: i % 101,
            alive: i % 2 == 0,
        })
        .collect()
}

// --- strategy 1: byte-level ---

fn encode_bytes(entities: &[Entity]) -> Vec<u8> {
    let mut w = PacketWriter::new();
    for e in entities {
        w.write_u32(e.id);
        for v in e.pos {
            w.write_f32(v);
        }
        for v in e.vel {
            w.write_f32(v);
        }
        w.write_u32(e.health);
        w.write_bool(e.alive);
    }
    w.into_bytes()
}

fn decode_bytes(bytes: &[u8], count: usize) -> Vec<Entity> {
    let mut r = PacketReader::new(bytes);
    (0..count)
        .map(|_| Entity {
            id: r.read_u32().unwrap(),
            pos: [
                r.read_f32().unwrap(),
                r.read_f32().unwrap(),
                r.read_f32().unwrap(),
            ],
            vel: [
                r.read_f32().unwrap(),
                r.read_f32().unwrap(),
                r.read_f32().unwrap(),
            ],
            health: r.read_u32().unwrap(),
            alive: r.read_bool().unwrap(),
        })
        .collect()
}

// --- strategy 2: bit-level with quantized floats ---

fn pos_q() -> Quantizer {
    Quantizer::new(-2048.0, 2048.0, 16).unwrap()
}
fn vel_q() -> Quantizer {
    Quantizer::new(-64.0, 64.0, 16).unwrap()
}

fn encode_bits(entities: &[Entity]) -> (Vec<u8>, usize) {
    // Construct once per snapshot, as real callers do; per-field
    // construction would measure Quantizer::new, not encoding.
    let (pos_q, vel_q) = (pos_q(), vel_q());
    // 120 bits per entity (16 id + 6x16 quantized + 7 health + 1 alive);
    // the caller knows the packed size, so reserve it up front.
    let mut w = BitWriter::with_capacity((entities.len() * 120).div_ceil(8));
    for e in entities {
        w.write_bits(u64::from(e.id), 16);
        for v in e.pos {
            w.write_bits(u64::from(pos_q.encode(v)), 16);
        }
        for v in e.vel {
            w.write_bits(u64::from(vel_q.encode(v)), 16);
        }
        w.write_bits(u64::from(e.health), 7);
        w.write_bool(e.alive);
    }
    w.into_bytes()
}

fn decode_bits(bytes: &[u8], bit_len: usize, count: usize) -> Vec<Entity> {
    let (pos_q, vel_q) = (pos_q(), vel_q());
    let mut r = BitReader::new(bytes, bit_len).unwrap();
    (0..count)
        .map(|_| Entity {
            id: r.read_bits(16).unwrap() as u32,
            pos: [
                pos_q.decode(r.read_bits(16).unwrap() as u32),
                pos_q.decode(r.read_bits(16).unwrap() as u32),
                pos_q.decode(r.read_bits(16).unwrap() as u32),
            ],
            vel: [
                vel_q.decode(r.read_bits(16).unwrap() as u32),
                vel_q.decode(r.read_bits(16).unwrap() as u32),
                vel_q.decode(r.read_bits(16).unwrap() as u32),
            ],
            health: r.read_bits(7).unwrap() as u32,
            alive: r.read_bool().unwrap(),
        })
        .collect()
}

// --- strategy 3: bitcode (feature-gated) ---

#[cfg(feature = "bitcode")]
fn bench_bitcode(c: &mut Criterion, snapshot: &[Entity]) {
    let mirror: Vec<EntityBitcode> = snapshot
        .iter()
        .map(|e| EntityBitcode {
            id: e.id,
            pos: e.pos,
            vel: e.vel,
            health: e.health,
            alive: e.alive,
        })
        .collect();
    let encoded = bitcode::encode(&mirror);
    let mut group = c.benchmark_group("serialize/64_entities");
    group.bench_function("bitcode_encode", |b| {
        b.iter(|| bitcode::encode(black_box(&mirror)))
    });
    group.bench_function("bitcode_decode", |b| {
        b.iter(|| bitcode::decode::<Vec<EntityBitcode>>(black_box(&encoded)).unwrap())
    });
    group.finish();
}

#[cfg(feature = "rkyv")]
fn bench_rkyv(c: &mut Criterion, snapshot: &Vec<Entity>) {
    use rkyv::{Archived, access, from_bytes, rancor::Error, to_bytes};

    let encoded = to_bytes::<Error>(snapshot).unwrap();
    eprintln!("  rkyv       : {} bytes", encoded.len());
    assert_eq!(
        from_bytes::<Vec<Entity>, Error>(&encoded).unwrap(),
        *snapshot
    );

    let mut group = c.benchmark_group("serialize/64_entities");
    group.bench_function("rkyv_encode", |b| {
        b.iter(|| to_bytes::<Error>(black_box(snapshot)).unwrap())
    });
    group.bench_function("rkyv_decode", |b| {
        b.iter(|| from_bytes::<Vec<Entity>, Error>(black_box(&encoded)).unwrap())
    });
    group.bench_function("rkyv_access", |b| {
        b.iter(|| access::<Archived<Vec<Entity>>, Error>(black_box(&encoded)).unwrap())
    });
    group.finish();
}

fn print_sizes(snapshot: &[Entity]) {
    let byte_len = encode_bytes(snapshot).len();
    let (bit_bytes, bit_len) = encode_bits(snapshot);
    eprintln!("encoded sizes for {} entities:", snapshot.len());
    eprintln!("  byte-level : {byte_len} bytes");
    eprintln!("  bit-level  : {} bytes ({bit_len} bits)", bit_bytes.len());
    #[cfg(feature = "bitcode")]
    {
        let mirror: Vec<EntityBitcode> = snapshot
            .iter()
            .map(|e| EntityBitcode {
                id: e.id,
                pos: e.pos,
                vel: e.vel,
                health: e.health,
                alive: e.alive,
            })
            .collect();
        eprintln!("  bitcode    : {} bytes", bitcode::encode(&mirror).len());
    }
}

fn bench_serialize(c: &mut Criterion) {
    let snapshot = sample_snapshot(64);
    print_sizes(&snapshot);

    let byte_encoded = encode_bytes(&snapshot);
    let (bit_encoded, bit_len) = encode_bits(&snapshot);

    let mut group = c.benchmark_group("serialize/64_entities");
    group.bench_function("byte_encode", |b| {
        b.iter(|| encode_bytes(black_box(&snapshot)))
    });
    group.bench_function("byte_decode", |b| {
        b.iter(|| decode_bytes(black_box(&byte_encoded), black_box(64)))
    });
    group.bench_function("bit_encode", |b| {
        b.iter(|| encode_bits(black_box(&snapshot)))
    });
    group.bench_function("bit_decode", |b| {
        b.iter(|| decode_bits(black_box(&bit_encoded), black_box(bit_len), black_box(64)))
    });
    group.finish();

    #[cfg(feature = "bitcode")]
    bench_bitcode(c, &snapshot);

    #[cfg(feature = "rkyv")]
    bench_rkyv(c, &snapshot);

    // Sanity: bit-level decode of the bench payload stays near the source.
    let decoded = decode_bits(&bit_encoded, bit_len, 64);
    for (src, out) in snapshot.iter().zip(decoded.iter()) {
        assert_eq!(src.id, out.id);
        assert!((src.pos[0] - out.pos[0]).abs() <= pos_q().max_error() * 2.0);
        assert!((src.vel[1] - out.vel[1]).abs() <= vel_q().max_error() * 2.0);
        assert_eq!(src.health, out.health);
        assert_eq!(src.alive, out.alive);
    }
    let _ = Serialize::write(&0u8, &mut PacketWriter::new());
}

// --- small control message (Violet voice/agent shape) ---
//
// One 27-byte bit-packed message per tick: kind4 seq16 tick12 flags8,
// 8x10b levels, 4x16b params, crc32 = 216 bits. At this size the
// allocation strategy, not the packing, dominates encode cost, so the
// group compares a fresh writer, a fresh reserved writer, and a reused
// writer (clear() between messages) against the allocation-free decode.

fn encode_control(w: &mut BitWriter, i: u64) {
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
}

fn decode_control(bytes: &[u8], bit_len: usize) -> u64 {
    let mut r = BitReader::new(bytes, bit_len).unwrap();
    let mut acc = r.read_bits(4).unwrap() ^ r.read_bits(16).unwrap();
    acc ^= r.read_bits(12).unwrap() ^ r.read_bits(8).unwrap();
    for _ in 0..8 {
        acc ^= r.read_bits(10).unwrap();
    }
    for _ in 0..4 {
        acc ^= r.read_bits(16).unwrap();
    }
    acc ^ r.read_bits(32).unwrap()
}

fn bench_small_control(c: &mut Criterion) {
    let mut group = c.benchmark_group("serialize/small_control_27b");
    group.bench_function("encode_fresh_new", |b| {
        b.iter(|| {
            let mut w = BitWriter::new();
            encode_control(&mut w, black_box(42));
            black_box(w.as_bytes().len())
        })
    });
    group.bench_function("encode_fresh_cap64", |b| {
        b.iter(|| {
            let mut w = BitWriter::with_capacity(64);
            encode_control(&mut w, black_box(42));
            black_box(w.as_bytes().len())
        })
    });
    let mut reused = BitWriter::with_capacity(64);
    group.bench_function("encode_reused_clear", |b| {
        b.iter(|| {
            reused.clear();
            encode_control(&mut reused, black_box(42));
            black_box(reused.as_bytes().len())
        })
    });
    let mut w = BitWriter::new();
    encode_control(&mut w, 42);
    let (bytes, bit_len) = w.into_bytes();
    assert_eq!(bytes.len(), 27);
    group.bench_function("decode", |b| {
        b.iter(|| decode_control(black_box(&bytes), black_box(bit_len)))
    });
    group.finish();
}

criterion_group!(benches, bench_serialize, bench_small_control);
criterion_main!(benches);
