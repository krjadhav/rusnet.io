//! Deterministic chaos channel: seeded loss, duplication, delay jitter, and
//! MTU blackholing for reproducible network tests.
//!
//! Every random decision draws from one seeded ChaCha stream, so a failing
//! scenario replays exactly from its seed. Time is an abstract tick supplied
//! by the caller; the channel never reads a clock.

use std::collections::VecDeque;

use rand::Rng;
use rand_chacha::ChaCha8Rng;
use rand_chacha::rand_core::SeedableRng;

/// Tunables for a chaos channel. All probabilities are in `0.0..=1.0`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChaosConfig {
    /// Seed for the decision stream. Same seed, same chaos.
    pub seed: u64,
    /// Probability a packet is dropped.
    pub loss: f64,
    /// Probability a packet is delivered twice (second copy re-rolls delay).
    pub duplicate: f64,
    /// Maximum extra ticks of delay; delivery tick is `now + rand(0..=max_delay)`.
    /// Reordering emerges when a later packet draws a shorter delay.
    pub max_delay: u64,
    /// Packets larger than the effective MTU are dropped (PMTU blackhole).
    pub mtu: usize,
    /// Per-packet MTU reduction drawn from `0..=mtu_jitter`, simulating a
    /// path whose real MTU fluctuates below the configured value.
    pub mtu_jitter: usize,
}

impl Default for ChaosConfig {
    fn default() -> Self {
        Self {
            seed: 1,
            loss: 0.0,
            duplicate: 0.0,
            max_delay: 0,
            mtu: 1500,
            mtu_jitter: 0,
        }
    }
}

/// Counters describing what the channel has done so far.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ChaosStats {
    /// Packets handed to [`ChaosChannel::send`].
    pub sent: u64,
    /// Packets dropped by loss or MTU blackhole.
    pub dropped: u64,
    /// Extra copies injected by duplication.
    pub duplicated: u64,
    /// Packets returned by [`ChaosChannel::poll`].
    pub delivered: u64,
}

/// A one-directional unreliable channel with seeded misbehavior.
#[derive(Debug)]
pub struct ChaosChannel {
    cfg: ChaosConfig,
    rng: ChaCha8Rng,
    /// Due packets, kept sorted by delivery tick.
    queue: VecDeque<(u64, Vec<u8>)>,
    stats: ChaosStats,
}

impl ChaosChannel {
    /// Creates a channel from `cfg`.
    pub fn new(cfg: ChaosConfig) -> Self {
        Self {
            cfg,
            rng: ChaCha8Rng::seed_from_u64(cfg.seed),
            queue: VecDeque::new(),
            stats: ChaosStats::default(),
        }
    }

    /// What the channel has done so far.
    pub fn stats(&self) -> ChaosStats {
        self.stats
    }

    /// Packets currently buffered for future delivery.
    pub fn pending(&self) -> usize {
        self.queue.len()
    }

    /// Offers one packet to the channel at tick `now`. The packet may be
    /// dropped, delayed, duplicated, or blackholed.
    pub fn send(&mut self, packet: &[u8], now: u64) {
        self.stats.sent += 1;

        let effective_mtu = self.cfg.mtu - self.rng.random_range(0..=self.cfg.mtu_jitter);
        if packet.len() > effective_mtu {
            self.stats.dropped += 1;
            return;
        }
        if self.rng.random::<f64>() < self.cfg.loss {
            self.stats.dropped += 1;
            return;
        }

        let copies = if self.rng.random::<f64>() < self.cfg.duplicate {
            self.stats.duplicated += 1;
            2
        } else {
            1
        };
        for _ in 0..copies {
            let delay = self.rng.random_range(0..=self.cfg.max_delay);
            self.enqueue(now + delay, packet.to_vec());
        }
    }

    /// Returns every packet due at or before `now`, in delivery order.
    pub fn poll(&mut self, now: u64) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while let Some((due, _)) = self.queue.front() {
            if *due > now {
                break;
            }
            let (_, packet) = self.queue.pop_front().expect("front checked");
            self.stats.delivered += 1;
            out.push(packet);
        }
        out
    }

    /// Inserts keeping the queue sorted by due tick (stable for equal ticks).
    fn enqueue(&mut self, due: u64, packet: Vec<u8>) {
        let pos = self.queue.iter().position(|(d, _)| *d > due);
        match pos {
            Some(i) => self.queue.insert(i, (due, packet)),
            None => self.queue.push_back((due, packet)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flood(cfg: ChaosConfig, n: u64) -> (ChaosStats, Vec<Vec<u8>>) {
        let mut ch = ChaosChannel::new(cfg);
        for i in 0..n {
            ch.send(&[i as u8], 0);
        }
        let mut delivered = Vec::new();
        for now in 0..=cfg.max_delay {
            delivered.extend(ch.poll(now));
        }
        (ch.stats(), delivered)
    }

    #[test]
    fn perfect_channel_delivers_in_order() {
        let cfg = ChaosConfig::default();
        let (stats, delivered) = flood(cfg, 100);
        assert_eq!(stats.dropped, 0);
        assert_eq!(delivered.len(), 100);
        for (i, p) in delivered.iter().enumerate() {
            assert_eq!(p, &[i as u8]);
        }
    }

    #[test]
    fn same_seed_same_chaos() {
        let cfg = ChaosConfig {
            seed: 42,
            loss: 0.3,
            duplicate: 0.2,
            max_delay: 5,
            ..Default::default()
        };
        let (_, a) = flood(cfg, 500);
        let (_, b) = flood(cfg, 500);
        assert_eq!(a, b);
    }

    #[test]
    fn different_seeds_diverge() {
        let base = ChaosConfig {
            loss: 0.5,
            max_delay: 3,
            ..Default::default()
        };
        let (_, a) = flood(ChaosConfig { seed: 1, ..base }, 500);
        let (_, b) = flood(ChaosConfig { seed: 2, ..base }, 500);
        assert_ne!(a, b);
    }

    #[test]
    fn loss_rate_in_expected_band() {
        let cfg = ChaosConfig {
            seed: 7,
            loss: 0.25,
            ..Default::default()
        };
        let (stats, _) = flood(cfg, 10_000);
        let rate = stats.dropped as f64 / stats.sent as f64;
        assert!((0.22..=0.28).contains(&rate), "loss rate {rate}");
    }

    #[test]
    fn mtu_blackhole_drops_oversize() {
        let cfg = ChaosConfig {
            mtu: 100,
            mtu_jitter: 20,
            ..Default::default()
        };
        let mut ch = ChaosChannel::new(cfg);
        ch.send(&[0u8; 80], 0); // always fits (worst case 100-20=80)
        ch.send(&[0u8; 101], 0); // never fits
        let delivered = ch.poll(0);
        assert_eq!(delivered.len(), 1);
        assert_eq!(ch.stats().dropped, 1);
    }

    #[test]
    fn delay_reorders() {
        // With max_delay > 0 and many packets, some later packet overtakes
        // an earlier one for any reasonable seed.
        let cfg = ChaosConfig {
            seed: 3,
            max_delay: 10,
            ..Default::default()
        };
        let (_, delivered) = flood(cfg, 200);
        let ids: Vec<u8> = delivered.iter().map(|p| p[0]).collect();
        assert!(ids.windows(2).any(|w| w[0] > w[1]), "no reordering seen");
    }
}
