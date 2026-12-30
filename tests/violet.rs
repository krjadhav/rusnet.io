//! One drained queue per tick. Model loopback and Radio independently.
use rusnet::{
    chaos::{ChaosChannel, ChaosConfig},
    connection::{Client, Config, Error, Server, State},
};

#[derive(Debug, Default)]
struct Stats {
    drops: usize,
    rounds: usize,
    /// Client datagrams emitted while connected (first sends + resends).
    sent: usize,
    /// Forward datagrams dropped by the correlated burst, if any.
    burst_dropped: usize,
}

fn transfer(cfg: Config, size: usize, fixed: bool, chaos: ChaosConfig) -> Stats {
    transfer_burst(cfg, size, fixed, chaos, 0)
}

/// Like [`transfer`], but once half the messages are delivered, every
/// forward datagram is dropped for `burst` consecutive ticks: a correlated
/// loss burst (Wi-Fi/cellular handoff) rather than iid loss. Queue drops
/// (datagrams that never fit the modelled VioletOS socket/Radio budget)
/// are still counted separately from burst drops.
fn transfer_burst(cfg: Config, size: usize, fixed: bool, chaos: ChaosConfig, burst: u64) -> Stats {
    let mut client = Client::new(cfg);
    let mut server = Server::new(Config::new(8, 100).unwrap(), 1);
    let id = ([127, 0, 0, 1], 5555).into();
    let mut link = ChaosChannel::new(chaos);
    let mut stats = Stats::default();
    let mut queued = 0u32;
    let mut delivered = 0u32;
    let mut burst_left = 0u64;
    let mut burst_done = burst == 0;
    client.connect(0);
    for tick in 0..5000 {
        if !burst_done && delivered >= 500 {
            burst_left = burst;
            burst_done = true;
        }
        let connected = client.state() == State::Connected;
        if connected {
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
            if connected {
                stats.sent += 1;
            }
            if full {
                stats.drops += 1;
            } else if burst_left > 0 {
                bytes += cost;
                stats.burst_dropped += 1;
            } else {
                bytes += cost;
                link.send(&packet, tick);
            }
        }
        burst_left = burst_left.saturating_sub(1);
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
        println!("{size} bytes: iid lossy {lossy:?}");
    }
}

#[test]
fn violet_pacing_survives_loss_bursts() {
    // Correlated loss: mid-transfer, every forward datagram is dropped
    // for K consecutive ticks (handoff / interference), K in {8, 16, 32}.
    // Retries fire every 8 ticks, so K >= 8 forces at least one full
    // window of simultaneous retries to land in a single burst. The
    // pacing profile counts the whole unretired prefix, so that retry
    // burst should still fit the socket/Radio budget: zero queue drops.
    let violet = Config::violet(8, 100).unwrap();
    for size in [4, 1173] {
        let clean = transfer(violet, size, false, ChaosConfig::default());
        let iid = transfer(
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
        println!("{size} bytes: clean {clean:?}, iid {iid:?}");
        assert_eq!(clean.drops, 0);
        assert_eq!(iid.drops, 0);
        for burst in [8, 16, 32] {
            let stats = transfer_burst(violet, size, false, ChaosConfig::default(), burst);
            println!("{size} bytes: burst K={burst} {stats:?}");
            assert!(stats.burst_dropped > 0, "burst never bit: {stats:?}");
            assert_eq!(stats.drops, 0, "queue drops under burst K={burst}");
            // Ordered delivery of all 1,000 is asserted inside transfer.
            // Exact structural cost: the burst adds precisely K rounds,
            // and every burst-dropped datagram is resent exactly once.
            assert_eq!(stats.rounds, clean.rounds + burst as usize);
            assert_eq!(stats.sent, 1000 + stats.burst_dropped);
            // Controls under the identical burst: unpaced default and
            // fixed five-per-tick feeding.
            let default = transfer_burst(
                Config::new(8, 100).unwrap(),
                size,
                false,
                ChaosConfig::default(),
                burst,
            );
            let fixed = transfer_burst(
                Config::new(8, 100).unwrap(),
                size,
                true,
                ChaosConfig::default(),
                burst,
            );
            println!("{size} bytes: burst K={burst} default {default:?}, fixed {fixed:?}");
            assert!(default.drops > 0);
            // Fixed-rate feeding is clean without loss but breaks here:
            // it keeps adding new messages while retries pile up behind
            // the burst, so a later tick overflows the same budget.
            assert!(fixed.drops > 0, "fixed five survived burst K={burst}");
        }
    }
}
