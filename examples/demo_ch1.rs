//! Chapter 1 demo: write a packet, print its wire bytes, read it back.

use rusnet::packet::{PacketReader, PacketWriter};

fn main() {
    let mut w = PacketWriter::with_capacity(64);
    w.write_u32(42); // entity id
    w.write_f32(1.5); // position x
    w.write_f32(-2.25); // position y
    w.write_bool(true); // alive
    w.write_str("player-one").unwrap(); // name

    let bytes = w.as_bytes();
    println!("wrote {} bytes:", bytes.len());
    for (i, b) in bytes.iter().enumerate() {
        print!("{b:02x} ");
        if (i + 1) % 16 == 0 {
            println!();
        }
    }
    println!();

    let mut r = PacketReader::new(bytes);
    println!("entity id : {}", r.read_u32().unwrap());
    println!("pos x     : {}", r.read_f32().unwrap());
    println!("pos y     : {}", r.read_f32().unwrap());
    println!("alive     : {}", r.read_bool().unwrap());
    println!("name      : {}", r.read_str().unwrap());
    println!("remaining : {} bytes", r.remaining());
}
