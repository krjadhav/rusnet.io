//! Chapter 4 demo: reliable 256 KiB block over a 15%-loss channel.

use rusnet::block::{BlockEvent, BlockReceiver, BlockSender};
use rusnet::chaos::{ChaosChannel, ChaosConfig};

fn main() {
    let block: Vec<u8> = (0..256 * 1024).map(|i| (i * 31 % 256) as u8).collect();
    let cfg = ChaosConfig {
        seed: 2026,
        loss: 0.15,
        duplicate: 0.05,
        max_delay: 3,
        mtu: 1200,
        mtu_jitter: 0,
    };
    let mut sender = BlockSender::new(cfg.mtu, 1, 8, 10_000).unwrap();
    let mut receiver = BlockReceiver::new(64, 500);
    let mut forward = ChaosChannel::new(cfg);
    let mut backward = ChaosChannel::new(ChaosConfig {
        seed: cfg.seed ^ 0xFFFF,
        ..cfg
    });

    let (_seq, packets) = sender.send_block(&block, 0).unwrap();
    println!(
        "block: {} bytes in {} fragments",
        block.len(),
        packets.len()
    );
    for p in packets {
        forward.send(&p, 0);
    }

    let mut resends = 0u64;
    for tick in 1..1_000_000u64 {
        for p in forward.poll(tick) {
            match receiver.insert(&p, tick).unwrap() {
                BlockEvent::Ack(ack) => backward.send(&ack, tick),
                BlockEvent::Complete { data, .. } => {
                    let fs = forward.stats();
                    println!("complete at tick {tick}");
                    println!(
                        "forward channel: sent={} dropped={} ({}%)",
                        fs.sent,
                        fs.dropped,
                        fs.dropped * 100 / fs.sent
                    );
                    println!("retransmits: {resends}");
                    println!("intact: {}", data == block);
                    return;
                }
            }
        }
        for a in backward.poll(tick) {
            let _ = sender.on_ack(&a);
        }
        let rt = sender.poll_retransmits(tick);
        resends += rt.packets.len() as u64;
        for p in rt.packets {
            forward.send(&p, tick);
        }
        receiver.evict_stale(tick);
    }
    println!("did not complete");
}
