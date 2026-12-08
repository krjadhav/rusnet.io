//! Chapter 4 chaos integration test: a 256 KiB block through a lossy,
//! duplicating, reordering channel must arrive intact.

use rusnet::block::{BlockEvent, BlockReceiver, BlockSender};
use rusnet::chaos::{ChaosChannel, ChaosConfig};

fn block_data(len: usize) -> Vec<u8> {
    (0..len).map(|i| ((i * 7) ^ (i >> 8)) as u8).collect()
}

/// Drives a full reliable transfer through the chaos channel.
/// Returns (received block, ticks elapsed, fragments retransmitted).
fn reliable_transfer(cfg: ChaosConfig, block: &[u8]) -> (Vec<u8>, u64, u64) {
    let mtu = cfg.mtu;
    let mut sender = BlockSender::new(mtu, 1, 8, 10_000).unwrap();
    let mut receiver = BlockReceiver::new(64, 500);
    let mut forward = ChaosChannel::new(cfg);
    let mut backward = ChaosChannel::new(ChaosConfig {
        seed: cfg.seed ^ 0xFFFF,
        ..cfg
    });

    let (_seq, packets) = sender.send_block(block, 0).unwrap();
    let mut retransmitted = 0u64;
    for p in packets {
        forward.send(&p, 0);
    }

    for tick in 1..200_000u64 {
        for p in forward.poll(tick) {
            match receiver.insert(&p, tick).unwrap() {
                BlockEvent::Ack(ack) => backward.send(&ack, tick),
                BlockEvent::Complete { data, ack } => {
                    backward.send(&ack, tick);
                    // Keep pumping acks back so the sender finishes cleanly.
                    for a in backward.poll(tick + 1) {
                        let _ = sender.on_ack(&a);
                    }
                    // The block is delivered; report at completion time.
                    return (data, tick, retransmitted);
                }
            }
        }
        for a in backward.poll(tick) {
            let _ = sender.on_ack(&a);
        }
        let rt = sender.poll_retransmits(tick);
        assert!(rt.failed.is_empty(), "block gave up: {:?}", rt.failed);
        retransmitted += rt.packets.len() as u64;
        for p in rt.packets {
            forward.send(&p, tick);
        }
        receiver.evict_stale(tick);
        // Reassembler timeout is 500 ticks and resend interval is 8, so a
        // live transfer never goes stale; but don't evict the block we're
        // actively reassembling mid-transfer.
    }
    panic!("transfer did not complete");
}

#[test]
fn large_block_survives_ten_percent_loss() {
    let block = block_data(256 * 1024);
    let cfg = ChaosConfig {
        seed: 42,
        loss: 0.10,
        duplicate: 0.05,
        max_delay: 3,
        mtu: 1200,
        mtu_jitter: 0,
    };
    let (got, ticks, retransmitted) = reliable_transfer(cfg, &block);
    assert_eq!(got, block);
    assert!(retransmitted > 0, "expected retransmits under 10% loss");
    // ~219 fragments at 10% loss: a handful of resend rounds should do it.
    assert!(ticks < 100_000, "took {ticks} ticks");
    eprintln!("256KiB @ 10% loss: completed in {ticks} ticks, {retransmitted} resends");
}

#[test]
fn block_survives_brutal_thirty_percent_loss() {
    let block = block_data(64 * 1024);
    let cfg = ChaosConfig {
        seed: 7,
        loss: 0.30,
        duplicate: 0.10,
        max_delay: 5,
        mtu: 512,
        mtu_jitter: 0,
    };
    let (got, ticks, retransmitted) = reliable_transfer(cfg, &block);
    assert_eq!(got, block);
    assert!(retransmitted > 0);
    eprintln!("64KiB @ 30% loss: completed in {ticks} ticks, {retransmitted} resends");
}

#[test]
fn lossless_channel_needs_no_retransmits() {
    let block = block_data(100 * 1024);
    let cfg = ChaosConfig {
        seed: 1,
        loss: 0.0,
        duplicate: 0.0,
        max_delay: 2,
        mtu: 1200,
        mtu_jitter: 0,
    };
    let (got, _ticks, retransmitted) = reliable_transfer(cfg, &block);
    assert_eq!(got, block);
    assert_eq!(retransmitted, 0, "lossless channel should need no resends");
}
