//! Chapter 5 bench: reliable ordered message throughput.

use criterion::{Criterion, black_box, criterion_group, criterion_main};
use rusnet::chaos::{ChaosChannel, ChaosConfig};
use rusnet::reliable::ReliableEndpoint;

fn bench_reliable(c: &mut Criterion) {
    let msgs: Vec<Vec<u8>> = (0..1000)
        .map(|i| format!("state-update-{i}").into_bytes())
        .collect();

    let mut group = c.benchmark_group("reliable/1000_msgs");
    for (label, loss) in [("lossless", 0.0), ("loss10", 0.10)] {
        group.bench_function(label, |b| {
            b.iter(|| {
                let cfg = ChaosConfig {
                    seed: 1,
                    loss,
                    duplicate: 0.05,
                    max_delay: 4,
                    mtu: 1500,
                    mtu_jitter: 0,
                };
                let mut a = ReliableEndpoint::new(8, 100_000);
                let mut b = ReliableEndpoint::new(8, 100_000);
                let mut ab = ChaosChannel::new(cfg);
                let mut ba = ChaosChannel::new(ChaosConfig {
                    seed: cfg.seed ^ 0x5EED,
                    ..cfg
                });
                let mut outgoing = msgs.iter();
                let mut delivered = 0usize;
                for tick in 0..1_000_000u64 {
                    if let Some(m) = a.within_ack_horizon().then(|| outgoing.next()).flatten() {
                        ab.send(&a.send(black_box(m), tick).unwrap(), tick);
                    }
                    for p in ab.poll(tick) {
                        delivered += b.on_packet(&p, tick).unwrap().len();
                    }
                    for p in ba.poll(tick) {
                        let _ = a.on_packet(&p, tick);
                    }
                    if ba.pending() == 0 && tick % 16 == 0 {
                        let ack = b.make_ack();
                        ba.send(&ack, tick);
                    }
                    for p in a.poll_resends(tick).packets {
                        ab.send(&p, tick);
                    }
                    if delivered == msgs.len() && a.unacked_count() == 0 {
                        break;
                    }
                }
                assert_eq!(delivered, msgs.len());
                assert_eq!(a.unacked_count(), 0);
                black_box(delivered)
            })
        });
    }
    group.finish();
}

criterion_group!(benches, bench_reliable);
criterion_main!(benches);
