use rusnet::{
    chaos::{ChaosChannel, ChaosConfig},
    connection::{Client, Config, Server, State},
};
#[test]
fn chaos_ch6_link_flap() {
    let cfg = Config::new(10, 61).unwrap();
    let id = "127.0.0.1:4321".parse().unwrap();
    let mut client = Client::new(cfg);
    let mut server = Server::new(cfg, 4);
    let mut ab = ChaosChannel::new(ChaosConfig {
        max_delay: 2,
        ..Default::default()
    });
    let mut ba = ChaosChannel::new(ChaosConfig {
        seed: 7,
        max_delay: 2,
        ..Default::default()
    });
    let mut received = vec![];
    let mut expected = vec![];
    let mut state = State::Disconnected;
    let mut timed_out = false;
    let mut recovered = false;
    client.connect(0);
    for tick in 0..3000u64 {
        let down = (500..800).contains(&tick);
        if [300, 500, 540, 650, 799, 1000].contains(&tick) {
            let msg = tick.to_le_bytes().to_vec();
            client.queue(&msg).unwrap();
            expected.push(msg);
        }
        for p in client.tick(tick).unwrap() {
            if !down {
                ab.send(&p, tick)
            }
        }
        for (_, p) in server.tick(tick).unwrap() {
            if !down {
                ba.send(&p, tick)
            }
        }
        for p in ab.poll(tick) {
            if !down {
                let ev = server.receive(id, &p, tick).unwrap();
                received.extend(ev.messages);
                for r in ev.packets {
                    ba.send(&r, tick)
                }
            }
        }
        for p in ba.poll(tick) {
            if !down {
                for r in client.receive(&p, tick).unwrap().packets {
                    ab.send(&r, tick)
                }
            }
        }
        if client.state() != state {
            state = client.state();
            println!("tick {tick}: {state:?}");
            timed_out |= down && state == State::Timeout;
            recovered |= tick >= 800 && state == State::Connected;
            if tick >= 800 && state == State::Connected {
                assert!(tick < 800 + 2 * 61, "reconnect took {tick} ticks");
            }
        }
        if tick == 499 {
            assert_eq!(state, State::Connected);
        }
    }
    assert!(timed_out && recovered);
    assert_eq!(received, expected);
    println!(
        "Delivered all {} messages in submission order",
        received.len()
    );
}
