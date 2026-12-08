//! Chapter 3 demo: fragment a payload, push it through a chaotic channel,
//! reassemble what survives.

use rusnet::chaos::{ChaosChannel, ChaosConfig};
use rusnet::fragment::{Fragmenter, Reassembler, Reassembly};

fn main() {
    let payload: Vec<u8> = (0..1000).map(|i| (i % 251) as u8).collect();
    let fragmenter = Fragmenter::new(128).unwrap();
    let frags = fragmenter.fragment(42, &payload).unwrap();
    println!(
        "payload {} bytes -> {} fragments (mtu 128)",
        payload.len(),
        frags.len()
    );

    let mut channel = ChaosChannel::new(ChaosConfig {
        seed: 7,
        loss: 0.0,
        duplicate: 0.25,
        max_delay: 4,
        mtu: 128,
        mtu_jitter: 0,
    });
    for (i, f) in frags.iter().enumerate() {
        channel.send(f, i as u64);
    }

    let mut reassembler = Reassembler::new(16, 100);
    let mut duplicates = 0;
    let mut result = None;
    for tick in 0..64 {
        for packet in channel.poll(tick) {
            match reassembler.insert(&packet, tick).unwrap() {
                Reassembly::Complete(data) => result = Some(data),
                Reassembly::Duplicate => duplicates += 1,
                Reassembly::Pending => {}
            }
        }
    }
    let stats = channel.stats();
    println!(
        "channel: sent={} duplicated={} delivered={}",
        stats.sent, stats.duplicated, stats.delivered
    );
    println!("duplicates absorbed by reassembler: {duplicates}");
    match result {
        Some(data) if data == payload => println!("reassembled: OK (1000 bytes intact)"),
        Some(data) => println!("reassembled: CORRUPT ({} bytes)", data.len()),
        None => println!("reassembled: INCOMPLETE"),
    }
}
