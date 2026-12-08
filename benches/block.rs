//! Chapter 4 bench: reliable 256 KiB block transfer under simulated loss.

use criterion::{Criterion, black_box, criterion_group, criterion_main};
use rusnet::block::{BlockEvent, BlockReceiver, BlockSender};
use rusnet::chaos::{ChaosChannel, ChaosConfig};

fn bench_block(c: &mut Criterion) {
    let block: Vec<u8> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();

    c.bench_function("block/256KiB_10pct_loss", |b| {
        b.iter(|| {
            let cfg = ChaosConfig {
                seed: 42,
                loss: 0.10,
                duplicate: 0.05,
                max_delay: 3,
                mtu: 1200,
                mtu_jitter: 0,
            };
            let mut sender = BlockSender::new(1200, 1, 8, 10_000).unwrap();
            let mut receiver = BlockReceiver::new(64, 500);
            let mut forward = ChaosChannel::new(cfg);
            let mut backward = ChaosChannel::new(ChaosConfig {
                seed: cfg.seed ^ 0xFFFF,
                ..cfg
            });

            let (_seq, packets) = sender.send_block(black_box(&block), 0).unwrap();
            for p in packets {
                forward.send(&p, 0);
            }
            let mut result = None;
            for tick in 1..200_000u64 {
                for p in forward.poll(tick) {
                    match receiver.insert(&p, tick).unwrap() {
                        BlockEvent::Ack(ack) => backward.send(&ack, tick),
                        BlockEvent::Complete { data, ack } => {
                            backward.send(&ack, tick);
                            result = Some(data);
                            break;
                        }
                    }
                }
                if result.is_some() {
                    break;
                }
                for a in backward.poll(tick) {
                    let _ = sender.on_ack(&a);
                }
                for p in sender.poll_retransmits(tick).packets {
                    forward.send(&p, tick);
                }
                receiver.evict_stale(tick);
            }
            result.unwrap()
        })
    });
}

criterion_group!(benches, bench_block);
criterion_main!(benches);
