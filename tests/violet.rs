//! One drained queue per tick. Model loopback and Radio independently.
use rusnet::{
    chaos::{ChaosChannel, ChaosConfig},
    connection::{Client, Config, Error, Server, State},
};

#[derive(Debug, Default)]
struct Stats {
    drops: usize,
    rounds: usize,
}

fn transfer(cfg: Config, size: usize, fixed: bool, chaos: ChaosConfig) -> Stats {
    let mut client = Client::new(cfg);
    let mut server = Server::new(Config::new(8, 100).unwrap(), 1);
    let id = ([127, 0, 0, 1], 5555).into();
    let mut link = ChaosChannel::new(chaos);
    let mut stats = Stats::default();
    let mut queued = 0u32;
    let mut delivered = 0u32;
    client.connect(0);
    for tick in 0..5000 {
        if client.state() == State::Connected {
            stats.rounds += 1;
            let limit = if fixed { (queued + 5).min(1000) } else { 1000 };
            while queued < limit {
                let mut msg = vec![0; size];
                msg[..4].copy_from_slice(&queued.to_le_bytes());
                match client.queue(&msg) {
                    Ok(()) => queued += 1,
                    // Violet queue holds one ack window; refill next tick.
                    Err(Error::Full) => break,
                    Err(e) => panic!("queue: {e}"),
                }
            }
        }
        let mut bytes = 0;
        for (i, packet) in client.tick(tick).unwrap().into_iter().enumerate() {
            assert!(packet.len() <= 1472);
            let cost = 9 + 255 + packet.len();
            let full = if size == 4 {
                i >= 16
            } else {
                bytes + cost > 8192
            };
            if full {
                stats.drops += 1;
            } else {
                bytes += cost;
                link.send(&packet, tick);
            }
        }
        for packet in link.poll(tick) {
            let events = server.receive(id, &packet, tick).unwrap();
            for msg in events.messages {
                assert_eq!(msg.len(), size);
                assert_eq!(msg[..4], delivered.to_le_bytes());
                delivered += 1;
            }
            for reply in events.packets {
                for proof in client.receive(&reply, tick).unwrap().packets {
                    link.send(&proof, tick);
                }
            }
        }
        if delivered == 1000 {
            return stats;
        }
    }
    panic!("only {delivered} messages arrived");
}

#[test]
fn violet_queue_pressure() {
    let violet = Config::violet(8, 100).unwrap();
    for size in [4, 1173] {
        let baseline = transfer(
            Config::new(8, 100).unwrap(),
            size,
            false,
            ChaosConfig::default(),
        );
        let fixed = transfer(
            Config::new(8, 100).unwrap(),
            size,
            true,
            ChaosConfig::default(),
        );
        let paced = transfer(violet, size, false, ChaosConfig::default());
        println!("{size} bytes: default {baseline:?}, fixed five {fixed:?}, violet {paced:?}");
        assert!(baseline.drops > 0);
        assert_eq!(paced.drops, 0);
        assert_eq!(paced.rounds, if size == 4 { 63 } else { 200 });
        assert!(paced.rounds <= fixed.rounds);
        let lossy = transfer(
            violet,
            size,
            false,
            ChaosConfig {
                loss: 0.1,
                duplicate: 0.05,
                max_delay: 3,
                ..ChaosConfig::default()
            },
        );
        assert_eq!(lossy.drops, 0);
    }
}
