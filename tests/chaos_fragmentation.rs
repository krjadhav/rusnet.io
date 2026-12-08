//! Chapter 3 chaos integration test: fragmented payloads through a seeded
//! lossy/reordering/duplicating channel.

use rusnet::chaos::{ChaosChannel, ChaosConfig};
use rusnet::fragment::{Fragmenter, Reassembler, Reassembly};

fn test_payload(seq: u32, len: usize) -> Vec<u8> {
    // Content depends on seq so cross-sequence corruption is detectable.
    (0..len).map(|i| (seq as usize ^ (i * 31)) as u8).collect()
}

/// Run `n` payloads of varying size through the channel; return the set of
/// completely reassembled payloads.
fn run(cfg: ChaosConfig, n: u32, payload_len: impl Fn(u32) -> usize) -> Vec<Vec<u8>> {
    let mtu = cfg.mtu;
    let fragmenter = Fragmenter::new(mtu).unwrap();
    let mut channel = ChaosChannel::new(cfg);
    let mut reassembler = Reassembler::new(1024, 100);

    for seq in 0..n {
        let data = test_payload(seq, payload_len(seq));
        for frag in fragmenter.fragment(seq, &data).unwrap() {
            channel.send(&frag, u64::from(seq));
        }
    }

    let mut complete = Vec::new();
    for tick in 0..1000 {
        for packet in channel.poll(tick) {
            if let Reassembly::Complete(data) = reassembler.insert(&packet, tick).unwrap() {
                complete.push(data);
            }
        }
        reassembler.evict_stale(tick);
    }
    complete
}

#[test]
fn lossy_channel_delivers_only_intact_payloads() {
    let cfg = ChaosConfig {
        seed: 1234,
        loss: 0.05,
        duplicate: 0.05,
        max_delay: 3,
        mtu: 256,
        mtu_jitter: 0,
    };
    let n = 200;
    let complete = run(cfg, n, |seq| 100 + (seq as usize * 37) % 2000);

    // Every completed payload must match its source exactly — corruption,
    // not loss, is the failure mode we care about.
    let originals: std::collections::HashSet<Vec<u8>> = (0..n)
        .map(|s| test_payload(s, 100 + (s as usize * 37) % 2000))
        .collect();
    for data in &complete {
        assert!(
            originals.contains(data),
            "reassembled garbage: {} bytes",
            data.len()
        );
    }
    // With 5% loss and up to 8 fragments per payload, most but not all
    // payloads should make it.
    assert!(!complete.is_empty());
    assert!(complete.len() < n as usize);
}

#[test]
fn reorder_and_duplication_without_loss_delivers_everything_once() {
    let cfg = ChaosConfig {
        seed: 99,
        loss: 0.0,
        duplicate: 0.3,
        max_delay: 20,
        mtu: 128,
        // No MTU jitter here: this test fragments at `mtu`, so jitter would
        // blackhole full-size fragments and "no loss" would be a lie.
        mtu_jitter: 0,
    };
    let n = 100;
    let complete = run(cfg, n, |seq| 500 + (seq as usize * 13) % 800);
    assert_eq!(
        complete.len(),
        n as usize,
        "expected every payload exactly once"
    );
    let originals: std::collections::HashSet<Vec<u8>> = (0..n)
        .map(|s| test_payload(s, 500 + (s as usize * 13) % 800))
        .collect();
    assert_eq!(
        complete
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len(),
        n as usize
    );
    for data in &complete {
        assert!(originals.contains(data));
    }
}

#[test]
fn mtu_blackhole_kills_oversize_fragments_but_small_ones_survive() {
    // Payloads small enough to fit one fragment survive; multi-fragment
    // payloads die when any fragment exceeds the jittered MTU.
    let cfg = ChaosConfig {
        seed: 5,
        mtu: 64,
        mtu_jitter: 32, // effective MTU in 32..=64
        ..Default::default()
    };
    let small = run(cfg, 50, |_| 20); // 26-byte fragments: always fit
    assert_eq!(small.len(), 50);
    let large = run(cfg, 50, |_| 400); // 58-byte fragments: sometimes blackholed
    assert!(large.len() < 50);
}
