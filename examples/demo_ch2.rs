//! Chapter 2 demo: one entity encoded byte-level vs bit-level.

use rusnet::bits::{BitReader, BitWriter};
use rusnet::packet::PacketWriter;
use rusnet::serialize::Quantizer;

fn main() {
    // entity: id=7, pos=(12.5, -3.25, 100.0), health=87, alive
    let mut bytes = PacketWriter::new();
    bytes.write_u32(7);
    bytes.write_f32(12.5);
    bytes.write_f32(-3.25);
    bytes.write_f32(100.0);
    bytes.write_u32(87);
    bytes.write_bool(true);
    println!("byte-level: {} bytes", bytes.len());

    let pos_q = Quantizer::new(-2048.0, 2048.0, 16).unwrap();
    let mut bits = BitWriter::new();
    bits.write_bits(7, 16); // id
    bits.write_bits(u64::from(pos_q.encode(12.5)), 16);
    bits.write_bits(u64::from(pos_q.encode(-3.25)), 16);
    bits.write_bits(u64::from(pos_q.encode(100.0)), 16);
    bits.write_bits(87, 7); // health
    bits.write_bool(true); // alive
    println!(
        "bit-level : {} bits ({} bytes)",
        bits.bit_len(),
        bits.byte_len()
    );

    let (packed, bit_len) = bits.into_bytes();
    let mut r = BitReader::new(&packed, bit_len).unwrap();
    println!(
        "decoded   : id={} pos=({:.2}, {:.2}, {:.2}) health={} alive={}",
        r.read_bits(16).unwrap(),
        pos_q.decode(r.read_bits(16).unwrap() as u32),
        pos_q.decode(r.read_bits(16).unwrap() as u32),
        pos_q.decode(r.read_bits(16).unwrap() as u32),
        r.read_bits(7).unwrap(),
        r.read_bool().unwrap(),
    );
}
