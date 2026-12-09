use criterion::{Criterion, criterion_group, criterion_main};
use rusnet::connection::{Client, ClientId, Config, Server, State};
fn handshake() -> (Client, Server, ClientId, u64) {
    let cfg = Config::new(8, 64).unwrap();
    let mut a = Client::new(cfg);
    let mut b = Server::new(cfg, 4);
    let id = ([127, 0, 0, 1], 42).into();
    a.connect(0);
    let request = a.tick(0).unwrap().remove(0);
    let challenge = b.receive(id, &request, 1).unwrap().packets.remove(0);
    let proof = a.receive(&challenge, 2).unwrap().packets.remove(0);
    let confirmed = b.receive(id, &proof, 3).unwrap().packets.remove(0);
    assert_eq!(b.state(id), State::Connected);
    a.receive(&confirmed, 4).unwrap();
    assert_eq!(a.state(), State::Connected);
    (a, b, id, 4)
}
fn bench(c: &mut Criterion) {
    c.bench_function("connection/handshake_4_one_way_ticks", |b| {
        b.iter(handshake)
    });
    c.bench_function("connection/steady_1000", |b| {
        b.iter_batched(
            handshake,
            |(mut a, mut s, id, start)| {
                for i in 0..1000u32 {
                    a.queue(&i.to_le_bytes()).unwrap();
                }
                let mut delivered = 0u32;
                for tick in start..start + 1000 {
                    for p in a.tick(tick).unwrap() {
                        let ev = s.receive(id, &p, tick).unwrap();
                        for m in ev.messages {
                            assert_eq!(m, delivered.to_le_bytes());
                            delivered += 1;
                        }
                        for ack in ev.packets {
                            a.receive(&ack, tick).unwrap();
                        }
                    }
                    if delivered == 1000 {
                        break;
                    }
                }
                assert_eq!(delivered, 1000);
            },
            criterion::BatchSize::SmallInput,
        )
    });
}
criterion_group!(benches, bench);
criterion_main!(benches);
