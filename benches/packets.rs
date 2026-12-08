use criterion::{Criterion, black_box, criterion_group, criterion_main};
use rusnet::packet::{PacketReader, PacketWriter};

/// One entity update: id, position, velocity, flags, name.
fn write_update(w: &mut PacketWriter, i: u32) {
    w.write_u32(i);
    w.write_f32(i as f32 * 1.5);
    w.write_f32(-(i as f32));
    w.write_f32(0.25);
    w.write_f32(10.0);
    w.write_f32(0.0);
    w.write_f32(-4.0);
    w.write_u8(0b1010_0101);
    w.write_bool(i % 2 == 0);
    w.write_str("entity").unwrap();
}

fn build_packet(entities: u32) -> Vec<u8> {
    let mut w = PacketWriter::with_capacity(entities as usize * 32);
    w.write_u32(entities);
    for i in 0..entities {
        write_update(&mut w, i);
    }
    w.into_bytes()
}

fn parse_packet(bytes: &[u8]) -> u32 {
    let mut r = PacketReader::new(bytes);
    let count = r.read_u32().unwrap();
    for _ in 0..count {
        black_box(r.read_u32().unwrap());
        black_box(r.read_f32().unwrap());
        black_box(r.read_f32().unwrap());
        black_box(r.read_f32().unwrap());
        black_box(r.read_f32().unwrap());
        black_box(r.read_f32().unwrap());
        black_box(r.read_f32().unwrap());
        black_box(r.read_u8().unwrap());
        black_box(r.read_bool().unwrap());
        black_box(r.read_str().unwrap());
    }
    count
}

fn bench_packets(c: &mut Criterion) {
    let mut group = c.benchmark_group("packets/64_entities");
    let packet = build_packet(64);
    group.bench_function("write", |b| b.iter(|| build_packet(black_box(64))));
    group.bench_function("read", |b| b.iter(|| parse_packet(black_box(&packet))));
    group.bench_function("round_trip", |b| {
        b.iter(|| parse_packet(black_box(&build_packet(black_box(64)))))
    });
    group.finish();
}

criterion_group!(benches, bench_packets);
criterion_main!(benches);
