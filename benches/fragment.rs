//! Chapter 3 bench: fragmenting and reassembling a 16 KiB payload.

use criterion::{Criterion, black_box, criterion_group, criterion_main};
use rusnet::fragment::{Fragmenter, Reassembler, Reassembly};

fn bench_fragment(c: &mut Criterion) {
    let payload: Vec<u8> = (0..16384).map(|i| (i % 251) as u8).collect();
    let fragmenter = Fragmenter::new(1200).unwrap();
    let frags = fragmenter.fragment(1, &payload).unwrap();

    let mut group = c.benchmark_group("fragment/16KiB_mtu1200");
    group.bench_function("fragment", |b| {
        b.iter(|| {
            fragmenter
                .fragment(black_box(7), black_box(&payload))
                .unwrap()
        })
    });
    group.bench_function("reassemble", |b| {
        b.iter(|| {
            let mut r = Reassembler::new(16, 1000);
            let mut out = None;
            for f in black_box(&frags) {
                if let Reassembly::Complete(d) = r.insert(f, 0).unwrap() {
                    out = Some(d);
                }
            }
            out.unwrap()
        })
    });
    group.finish();
}

criterion_group!(benches, bench_fragment);
criterion_main!(benches);
