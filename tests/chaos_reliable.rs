//! Chapter 5 chaos integration test: reliable ordered delivery between two
//! endpoints over lossy, duplicating, reordering channels — both directions.

use rusnet::chaos::{ChaosChannel, ChaosConfig};
use rusnet::reliable::ReliableEndpoint;

struct Sim {
    a: ReliableEndpoint,
    b: ReliableEndpoint,
    a_to_b: ChaosChannel,
    b_to_a: ChaosChannel,
    delivered_at_b: Vec<Vec<u8>>,
    delivered_at_a: Vec<Vec<u8>>,
}

impl Sim {
    fn new(seed: u64, loss: f64) -> Self {
        let cfg = ChaosConfig {
            seed,
            loss,
            duplicate: 0.1,
            max_delay: 5,
            mtu: 1500,
            mtu_jitter: 0,
        };
        Self {
            a: ReliableEndpoint::new(8, 100_000),
            b: ReliableEndpoint::new(8, 100_000),
            a_to_b: ChaosChannel::new(cfg),
            b_to_a: ChaosChannel::new(ChaosConfig {
                seed: seed ^ 0x5EED,
                ..cfg
            }),
            delivered_at_b: Vec::new(),
            delivered_at_a: Vec::new(),
        }
    }

    fn run(&mut self, messages: &[Vec<u8>], max_ticks: u64) {
        let mut messages_to_send = messages.iter();
        for tick in 0..max_ticks {
            if let Some(m) = self
                .a
                .within_ack_horizon()
                .then(|| messages_to_send.next())
                .flatten()
            {
                self.a_to_b.send(&self.a.send(m, tick).unwrap(), tick);
            }
            // A -> B
            for p in self.a_to_b.poll(tick) {
                self.delivered_at_b
                    .extend(self.b.on_packet(&p, tick).unwrap());
            }
            // B -> A (acks + ack-only heartbeats)
            for p in self.b_to_a.poll(tick) {
                self.delivered_at_a
                    .extend(self.a.on_packet(&p, tick).unwrap());
            }
            if self.b_to_a.pending() == 0 && tick % 16 == 0 {
                let ack = self.b.make_ack();
                self.b_to_a.send(&ack, tick);
            }
            for p in self.a.poll_resends(tick).packets {
                self.a_to_b.send(&p, tick);
            }
            if self.delivered_at_b.len() == messages.len() && self.a.unacked_count() == 0 {
                return;
            }
        }
        panic!(
            "simulation stalled: {} of {} delivered, {} unacked",
            self.delivered_at_b.len(),
            messages.len(),
            self.a.unacked_count()
        );
    }
}

fn messages(n: u32) -> Vec<Vec<u8>> {
    (0..n)
        .map(|i| format!("message-{i}-{:04x}", i.wrapping_mul(2654435761)).into_bytes())
        .collect()
}

#[test]
fn chaos_reliable_ordered_exactly_once_under_ten_percent_loss() {
    let msgs = messages(500);
    let mut sim = Sim::new(1, 0.10);
    sim.run(&msgs, 500_000);
    assert_eq!(sim.delivered_at_b, msgs, "order or content mismatch");
}

#[test]
fn ordered_exactly_once_under_thirty_percent_loss() {
    let msgs = messages(200);
    let mut sim = Sim::new(77, 0.30);
    sim.run(&msgs, 500_000);
    assert_eq!(sim.delivered_at_b, msgs);
}

#[test]
fn bidirectional_streams_stay_independent() {
    let from_a = messages(150);
    let from_b: Vec<Vec<u8>> = messages(120)
        .iter()
        .map(|m| m.iter().rev().copied().collect())
        .collect();
    let mut sim = Sim::new(9, 0.15);
    let mut outgoing_a = from_a.iter();
    let mut outgoing_b = from_b.iter();
    for tick in 0..500_000u64 {
        for (ep, link, messages) in [
            (&mut sim.a, &mut sim.a_to_b, &mut outgoing_a),
            (&mut sim.b, &mut sim.b_to_a, &mut outgoing_b),
        ] {
            if let Some(m) = ep.within_ack_horizon().then(|| messages.next()).flatten() {
                link.send(&ep.send(m, tick).unwrap(), tick);
            }
            if tick % 8 == 0 {
                link.send(&ep.make_ack(), tick);
            }
        }
        for p in sim.a_to_b.poll(tick) {
            sim.delivered_at_b
                .extend(sim.b.on_packet(&p, tick).unwrap());
        }
        for p in sim.b_to_a.poll(tick) {
            sim.delivered_at_a
                .extend(sim.a.on_packet(&p, tick).unwrap());
        }
        for p in sim.a.poll_resends(tick).packets {
            sim.a_to_b.send(&p, tick);
        }
        for p in sim.b.poll_resends(tick).packets {
            sim.b_to_a.send(&p, tick);
        }
        if sim.delivered_at_b.len() == from_a.len()
            && sim.delivered_at_a.len() == from_b.len()
            && sim.a.unacked_count() == 0
            && sim.b.unacked_count() == 0
        {
            break;
        }
        assert!(tick < 499_999, "bidirectional sim stalled");
    }
    assert_eq!(sim.delivered_at_b, from_a);
    assert_eq!(sim.delivered_at_a, from_b);
}

#[test]
fn resends_carry_fresh_ack_state() {
    // B's ack-only packets are lost; A resends its messages. The resent
    // packets must carry A's CURRENT ack of B's messages, not stale state.
    let mut sim = Sim::new(3, 0.0);
    let m_a = messages(3);
    let m_b = [b"from-b".to_vec()];
    // A sends 3, B receives all.
    for (i, m) in m_a.iter().enumerate() {
        let p = sim.a.send(m, i as u64).unwrap();
        for q in sim.b.on_packet(&p, 0).unwrap() {
            sim.delivered_at_b.push(q);
        }
    }
    // B replies; A receives it (so A's ack state covers B's seq 0).
    let reply = sim.b.send(&m_b[0], 10).unwrap();
    sim.delivered_at_a
        .extend(sim.a.on_packet(&reply, 10).unwrap());
    // A loses a new packet after receiving B's reply.
    sim.a.send(b"another", 11).unwrap();
    let rt = sim.a.poll_resends(100);
    assert!(!rt.packets.is_empty());
    // The resent packet's ack field must acknowledge B's seq 0.
    let p = &rt.packets[0];
    assert_eq!(p[0], rusnet::reliable::MSG_RELIABLE);
    let ack = u16::from_le_bytes([p[3], p[4]]);
    let flags = p[9];
    assert_eq!(ack, 0, "should ack B's message 0");
    assert_ne!(flags & 1, 0, "ack-valid flag must be set");
}
