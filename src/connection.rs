//! Tick-driven UDP sessions. Pass the UDP source address to the server and
//! use a connected UDP socket (or filter the source address) on the client.
//! The challenge proves return reachability. Session tokens travel in clear.
//! Ordered delivery is scoped to an epoch. A reconnect replays unconfirmed
//! messages in both directions; applications needing cross-epoch
//! deduplication should carry IDs. A client that restarts or loses its BYE
//! may reconnect from the same address before the server's session expires:
//! the new epoch is challenged as usual and replaces the old session only
//! once the proof returns, so an unproven request cannot kill a live
//! session. Reliable/block state is rebuilt per epoch; only the unretired
//! reliable outboxes carry over. If the server session has already expired
//! (or the address changed), the server's unconfirmed messages are gone.
use crate::{
    block::{
        BlockError, BlockEvent, BlockReceiver, BlockSender, MSG_BLOCK_ACK, MSG_BLOCK_FRAGMENT,
    },
    fragment::FragmentError,
    reliable::{MSG_RELIABLE, RELIABLE_HEADER_LEN, ReliableEndpoint, ReliableError},
};
use std::{
    collections::{HashMap, VecDeque},
    net::SocketAddr,
};
use thiserror::Error;

pub type ClientId = SocketAddr;
pub type Datagram = Vec<u8>;
const REQUEST: u8 = 0x10;
const CHALLENGE: u8 = 0x11;
const PROOF: u8 = 0x12;
const HEARTBEAT: u8 = 0x13;
const BYE: u8 = 0x14;
const DATA: u8 = 0x15;
const HEADER: usize = 17;
const MTU: usize = 1200;
const QUEUE_LIMIT: usize = 4096;
/// Violet queue bound: one ack window (ack sequence + 32-bit bitfield).
/// Pacing already bounds in-flight messages; without this the outbox
/// alone could retain QUEUE_LIMIT maximum-size payloads (~4.8 MB),
/// dwarfing the 5,120-byte session rings. Apps refill on Error::Full
/// as acknowledgements retire the prefix.
const VIOLET_QUEUE_LIMIT: usize = 33;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Disconnected,
    Connecting,
    Connected,
    Timeout,
}
#[derive(Debug, Clone, Copy)]
pub struct Config {
    keepalive: u64,
    timeout: u64,
    violet: bool,
}
impl Config {
    pub fn new(keepalive: u64, timeout: u64) -> Result<Self, Error> {
        if keepalive == 0 || keepalive >= timeout {
            return Err(Error::Timing);
        }
        Ok(Self {
            keepalive,
            timeout,
            violet: false,
        })
    }

    /// Pace reliable messages for one VioletOS Open app session per socket.
    /// Ticks have the same units as in [Self::new]. The peer needs no changes.
    /// The outgoing queue holds at most 33 messages (one ack window);
    /// `queue` returns [Error::Full] beyond that, so refill as
    /// acknowledgements retire messages instead of queueing a whole
    /// transfer up front.
    /// Block transfers, control packets and immediate replies are separate
    /// traffic and must be scheduled by the caller.
    pub fn violet(keepalive: u64, timeout: u64) -> Result<Self, Error> {
        Ok(Self {
            violet: true,
            ..Self::new(keepalive, timeout)?
        })
    }
    fn expired(self, now: u64, last: u64) -> bool {
        now.saturating_sub(last) >= self.timeout
    }
}
#[derive(Debug, Error)]
pub enum Error {
    #[error("keepalive must be positive and shorter than timeout")]
    Timing,
    #[error("malformed session datagram")]
    Malformed,
    #[error("outgoing message queue is full")]
    Full,
    #[error("message does not fit a datagram")]
    Size,
    #[error(transparent)]
    Reliable(#[from] ReliableError),
    #[error(transparent)]
    Block(#[from] BlockError),
    #[error(transparent)]
    Fragment(#[from] FragmentError),
}
#[derive(Default, Debug)]
pub struct Events {
    pub packets: Vec<Datagram>,
    pub messages: Vec<Vec<u8>>,
    pub blocks: Vec<Vec<u8>>,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Epoch {
    nonce: u64,
    token: u64,
}
impl Epoch {
    fn frame(self, kind: u8, body: &[u8]) -> Datagram {
        let mut p = Vec::with_capacity(HEADER + body.len());
        p.push(kind);
        p.extend(self.nonce.to_le_bytes());
        p.extend(self.token.to_le_bytes());
        p.extend(body);
        p
    }
}
fn parse(p: &[u8]) -> Result<(u8, Epoch, &[u8]), Error> {
    let [kind, nonce @ ..] = p else {
        return Err(Error::Malformed);
    };
    if p.len() < HEADER || p.len() > MTU {
        return Err(Error::Malformed);
    }
    let body = &p[HEADER..];
    match *kind {
        REQUEST | CHALLENGE | PROOF | HEARTBEAT | BYE if body.is_empty() => {}
        DATA if !body.is_empty() => {}
        _ => return Err(Error::Malformed),
    }
    let epoch = Epoch {
        nonce: u64::from_le_bytes(nonce[..8].try_into().map_err(|_| Error::Malformed)?),
        token: u64::from_le_bytes(nonce[8..16].try_into().map_err(|_| Error::Malformed)?),
    };
    if *kind == REQUEST && epoch.token != 0 {
        return Err(Error::Malformed);
    }
    Ok((*kind, epoch, body))
}

struct Outbox {
    items: VecDeque<Vec<u8>>,
    sent: VecDeque<u16>,
    limit: usize,
}
impl Default for Outbox {
    fn default() -> Self {
        Self::with_limit(QUEUE_LIMIT)
    }
}
impl Outbox {
    fn with_limit(limit: usize) -> Self {
        Self {
            items: VecDeque::new(),
            sent: VecDeque::new(),
            limit,
        }
    }
    fn for_config(cfg: Config) -> Self {
        Self::with_limit(if cfg.violet {
            VIOLET_QUEUE_LIMIT
        } else {
            QUEUE_LIMIT
        })
    }
}
impl Outbox {
    fn push(&mut self, m: &[u8]) -> Result<(), Error> {
        if m.is_empty() || m.len() > MTU - HEADER - RELIABLE_HEADER_LEN {
            return Err(Error::Size);
        }
        if self.items.len() >= self.limit {
            return Err(Error::Full);
        }
        self.items.push_back(m.to_vec());
        Ok(())
    }
    // Count the entire unretired prefix, including holes, so even a
    // simultaneous retry of every outstanding packet fits the same burst.
    fn violet_window(&self) -> usize {
        // VioletOS runtime/open/{sockets,net}.rs: loopback queue depth,
        // smaller Radio TX ring, framing and worst-case destination name.
        const LOOPBACK_DEPTH: usize = 16;
        const TX_BYTES: usize = 8192;
        const OVERHEAD: usize = 9 + 255 + HEADER + RELIABLE_HEADER_LEN;
        let mut bytes = 0;
        self.items
            .iter()
            .take(LOOPBACK_DEPTH)
            .take_while(|m| {
                bytes += OVERHEAD + m.len();
                bytes <= TX_BYTES
            })
            .count()
    }

    fn retire(&mut self, ep: &ReliableEndpoint) {
        while self.sent.front().is_some_and(|s| !ep.outstanding(*s)) {
            self.sent.pop_front();
            self.items.pop_front();
        }
    }
}

/// The block receiver owns the session's fragment reassembler.
pub struct Connection {
    epoch: Epoch,
    last_rx: u64,
    last_tx: u64,
    reliable: ReliableEndpoint,
    blocks: BlockSender,
    receiver: BlockReceiver,
    outbox: Outbox,
}
impl Connection {
    fn new(epoch: Epoch, now: u64, cfg: Config) -> Result<Self, Error> {
        Ok(Self {
            epoch,
            last_rx: now,
            last_tx: now,
            reliable: ReliableEndpoint::session(cfg.keepalive),
            blocks: BlockSender::new(MTU - HEADER, 8, cfg.keepalive, u32::MAX)?,
            receiver: BlockReceiver::new(8, cfg.timeout),
            outbox: Outbox::for_config(cfg),
        })
    }
    pub fn queue(&mut self, m: &[u8]) -> Result<(), Error> {
        self.outbox.push(m)
    }
    pub fn send_block(&mut self, data: &[u8], now: u64) -> Result<Vec<Datagram>, Error> {
        let (_, packets) = self.blocks.send_block(data, now)?;
        Ok(packets.iter().map(|p| self.epoch.frame(DATA, p)).collect())
    }
    fn receive(&mut self, kind: u8, body: &[u8], now: u64) -> Result<Events, Error> {
        let mut ev = Events::default();
        if kind == DATA {
            match body.first() {
                Some(&MSG_RELIABLE) => {
                    ev.messages = self.reliable.on_packet(body, now)?;
                    self.outbox.retire(&self.reliable);
                    if body.len() > RELIABLE_HEADER_LEN {
                        ev.packets
                            .push(self.epoch.frame(DATA, &self.reliable.make_ack()));
                    }
                }
                Some(&MSG_BLOCK_FRAGMENT) => {
                    let ack = match self.receiver.insert(body, now)? {
                        BlockEvent::Complete { data, ack } => {
                            ev.blocks.push(data);
                            ack
                        }
                        BlockEvent::Ack(p) => p,
                    };
                    ev.packets.push(self.epoch.frame(DATA, &ack));
                }
                Some(&MSG_BLOCK_ACK) => {
                    self.blocks.on_ack(body)?;
                }
                _ => return Err(Error::Malformed),
            }
        }
        self.last_rx = now;
        Ok(ev)
    }
    fn tick(&mut self, now: u64, cfg: Config) -> Result<Vec<Datagram>, Error> {
        let mut packets = Vec::new();
        self.receiver.evict_stale(now);
        let window = if cfg.violet {
            self.outbox.violet_window()
        } else {
            self.outbox.items.len()
        };
        while self.outbox.sent.len() < window {
            let m = &self.outbox.items[self.outbox.sent.len()];
            if !self.reliable.within_ack_horizon() {
                break;
            }
            let packet = self.reliable.send(m, now)?;
            self.outbox
                .sent
                .push_back(u16::from_le_bytes([packet[1], packet[2]]));
            packets.push(self.epoch.frame(DATA, &packet));
        }
        for packet in self
            .reliable
            .poll_resends(now)
            .packets
            .into_iter()
            .chain(self.blocks.poll_retransmits(now).packets)
        {
            packets.push(self.epoch.frame(DATA, &packet));
        }
        if packets.is_empty() && now.saturating_sub(self.last_tx) >= cfg.keepalive {
            packets.push(self.epoch.frame(HEARTBEAT, &[]));
        }
        if !packets.is_empty() {
            self.last_tx = now
        }
        Ok(packets)
    }
    fn burst(&self) -> Vec<Datagram> {
        vec![self.epoch.frame(BYE, &[]); 10]
    }
}

pub struct Client {
    cfg: Config,
    state: State,
    attempt: Epoch,
    challenged: bool,
    started: u64,
    last_try: Option<u64>,
    session: Option<Connection>,
    queued: Outbox,
}
impl Client {
    pub fn new(cfg: Config) -> Self {
        Self {
            cfg,
            state: State::Disconnected,
            attempt: Epoch { nonce: 0, token: 0 },
            challenged: false,
            started: 0,
            last_try: None,
            session: None,
            queued: Outbox::for_config(cfg),
        }
    }
    pub fn state(&self) -> State {
        self.state
    }
    pub fn connection(&mut self) -> Option<&mut Connection> {
        self.session.as_mut()
    }
    pub fn connect(&mut self, now: u64) {
        if self.session.is_some() {
            return;
        }
        self.attempt = Epoch {
            nonce: rand::random(),
            token: 0,
        };
        self.challenged = false;
        self.started = now;
        self.last_try = None;
        self.state = State::Connecting;
    }
    pub fn queue(&mut self, m: &[u8]) -> Result<(), Error> {
        match self.session.as_mut() {
            Some(c) => c.queue(m),
            None => self.queued.push(m),
        }
    }
    pub fn disconnect(&mut self) -> Vec<Datagram> {
        self.state = State::Disconnected;
        self.queued = Outbox::for_config(self.cfg);
        self.session.take().map_or_else(Vec::new, |c| c.burst())
    }
    pub fn tick(&mut self, now: u64) -> Result<Vec<Datagram>, Error> {
        if self.state == State::Timeout {
            self.connect(now)
        }
        if let Some(c) = self.session.as_mut() {
            if !self.cfg.expired(now, c.last_rx) {
                return c.tick(now, self.cfg);
            }
            self.queued = std::mem::take(&mut c.outbox);
            self.queued.sent.clear();
            self.session = None;
            self.state = State::Timeout;
        } else if self.state == State::Connecting {
            if self.cfg.expired(now, self.started) {
                self.state = State::Timeout
            } else if self
                .last_try
                .is_none_or(|t| now.saturating_sub(t) >= self.cfg.keepalive)
            {
                self.last_try = Some(now);
                return Ok(vec![
                    self.attempt
                        .frame(if self.challenged { PROOF } else { REQUEST }, &[]),
                ]);
            }
        }
        Ok(vec![])
    }
    pub fn receive(&mut self, p: &[u8], now: u64) -> Result<Events, Error> {
        let (kind, epoch, body) = parse(p)?;
        if self.state == State::Connecting && epoch.nonce == self.attempt.nonce {
            if kind == CHALLENGE {
                self.attempt = epoch;
                self.challenged = true;
                self.last_try = Some(now);
                return Ok(Events {
                    packets: vec![epoch.frame(PROOF, &[])],
                    ..Events::default()
                });
            }
            if kind == HEARTBEAT && self.challenged && epoch == self.attempt {
                let mut c = Connection::new(epoch, now, self.cfg)?;
                c.outbox = std::mem::take(&mut self.queued);
                self.session = Some(c);
                self.state = State::Connected;
            }
        }
        if let Some(c) = self.session.as_mut().filter(|c| c.epoch == epoch) {
            match kind {
                DATA | HEARTBEAT => return c.receive(kind, body, now),
                BYE => {
                    self.disconnect();
                }
                _ => {}
            }
        }
        Ok(Events::default())
    }
}

pub struct Server {
    cfg: Config,
    cap: usize,
    pending: HashMap<ClientId, (Epoch, u64)>,
    sessions: HashMap<ClientId, Connection>,
}
impl Server {
    pub fn new(cfg: Config, cap: usize) -> Self {
        Self {
            cfg,
            cap,
            pending: HashMap::new(),
            sessions: HashMap::new(),
        }
    }
    pub fn connection(&mut self, id: ClientId) -> Option<&mut Connection> {
        self.sessions.get_mut(&id)
    }
    pub fn state(&self, id: ClientId) -> State {
        if self.sessions.contains_key(&id) {
            State::Connected
        } else if self.pending.contains_key(&id) {
            State::Connecting
        } else {
            State::Disconnected
        }
    }
    pub fn disconnect(&mut self, id: ClientId) -> Vec<Datagram> {
        self.pending.remove(&id);
        self.sessions
            .remove(&id)
            .map_or_else(Vec::new, |c| c.burst())
    }
    pub fn receive(&mut self, id: ClientId, p: &[u8], now: u64) -> Result<Events, Error> {
        let (kind, epoch, body) = parse(p)?;
        let mut ev = Events::default();
        if let Some(c) = self.sessions.get_mut(&id) {
            if c.epoch == epoch {
                match kind {
                    DATA | HEARTBEAT => return c.receive(kind, body, now),
                    PROOF => ev.packets.push(epoch.frame(HEARTBEAT, &[])),
                    BYE => {
                        self.sessions.remove(&id);
                    }
                    _ => {}
                }
                return Ok(ev);
            }
            // A new epoch from the same address is a reconnect (client
            // restart, lost BYE, handoff back to the same socket). Let it
            // run the normal challenge below; the live session stays until
            // the proof returns. Anything else from a stale epoch is
            // ignored, as before.
            if kind != REQUEST && kind != PROOF {
                return Ok(ev);
            }
        }
        if kind == REQUEST {
            // A reconnecting address already occupies a slot; its pending
            // challenge must not be rejected by the cap it already counts
            // against (cap 1 is the Violet single-session profile).
            let occupied = self.sessions.len()
                + self
                    .pending
                    .keys()
                    .filter(|k| !self.sessions.contains_key(*k))
                    .count();
            if occupied >= self.cap
                && !self.pending.contains_key(&id)
                && !self.sessions.contains_key(&id)
            {
                return Ok(ev);
            }
            let (challenge, started) = self.pending.entry(id).or_insert_with(|| {
                (
                    Epoch {
                        nonce: epoch.nonce,
                        token: rand::random(),
                    },
                    now,
                )
            });
            if challenge.nonce != epoch.nonce {
                *challenge = Epoch {
                    nonce: epoch.nonce,
                    token: rand::random(),
                };
                *started = now;
            }
            if !self.cfg.expired(now, *started) {
                ev.packets.push(challenge.frame(CHALLENGE, &[]));
            }
        } else if kind == PROOF
            && self
                .pending
                .get(&id)
                .is_some_and(|(e, t)| *e == epoch && !self.cfg.expired(now, *t))
        {
            let mut conn = Connection::new(epoch, now, self.cfg)?;
            if let Some(old) = self.sessions.remove(&id) {
                // Same-address reconnect: replay the server's unretired
                // messages in the new epoch, mirroring what the client
                // does with its outbox after a timeout.
                conn.outbox = old.outbox;
                conn.outbox.sent.clear();
            }
            self.sessions.insert(id, conn);
            self.pending.remove(&id);
            ev.packets.push(epoch.frame(HEARTBEAT, &[]));
        }
        Ok(ev)
    }
    pub fn tick(&mut self, now: u64) -> Result<Vec<(ClientId, Datagram)>, Error> {
        self.pending.retain(|_, (_, t)| !self.cfg.expired(now, *t));
        self.sessions
            .retain(|_, c| !self.cfg.expired(now, c.last_rx));
        let mut out = vec![];
        for (id, c) in &mut self.sessions {
            out.extend(c.tick(now, self.cfg)?.into_iter().map(|p| (*id, p)))
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    fn open(c: &mut Client, s: &mut Server, id: ClientId) {
        c.connect(0);
        let request = c.tick(0).unwrap().remove(0);
        let challenge = s.receive(id, &request, 1).unwrap().packets.remove(0);
        assert_eq!(challenge.len(), request.len());
        let proof = c.receive(&challenge, 2).unwrap().packets.remove(0);
        let ack = s.receive(id, &proof, 3).unwrap().packets.remove(0);
        c.receive(&ack, 4).unwrap();
    }
    #[test]
    fn violet_window_reserves_space_for_retries() {
        assert!(matches!(Config::violet(0, 30), Err(Error::Timing)));
        let cfg = Config::violet(8, 40).unwrap();
        let mut client = Client::new(cfg);
        let mut server = Server::new(cfg, 1);
        let id = ([127, 0, 0, 1], 1).into();
        open(&mut client, &mut server, id);
        for _ in 0..6 {
            client.queue(&[0; 1173]).unwrap();
        }
        for _ in 0..20 {
            client.queue(&[1]).unwrap();
        }
        let batch = client.tick(5).unwrap();
        assert_eq!(batch.len(), 5);
        for packet in &batch[1..] {
            let ev = server.receive(id, packet, 5).unwrap();
            client.receive(&ev.packets[0], 5).unwrap();
        }
        assert!(client.tick(6).unwrap().is_empty());
        assert_eq!(client.tick(13).unwrap(), batch[..1]);
        let ev = server.receive(id, &batch[0], 13).unwrap();
        assert_eq!(ev.messages.len(), 5);
        client.receive(&ev.packets[0], 13).unwrap();
        assert_eq!(client.tick(14).unwrap().len(), 16);
    }

    #[test]
    fn violet_queue_is_bounded_by_one_ack_window() {
        // Exact structural bound, uniform payload size s: queued payload
        // <= 33s, unacked duplicate <= window(s)*s, receive pending
        // <= 32s (session peer), plus 5,120 ring bytes on 64-bit hosts.
        // At s = 1,173 (maximum): 38,709 + 5,865 + 37,536 + 5,120
        // = 87,230 bytes, vs 4,853,129 with the default 4,096 queue.
        let cfg = Config::violet(8, 100).unwrap();
        let mut client = Client::new(cfg);
        for _ in 0..33 {
            client.queue(&[0; 1173]).unwrap();
        }
        assert!(matches!(client.queue(&[0; 1173]), Err(Error::Full)));
        assert_eq!(
            client.queued.items.iter().map(Vec::len).sum::<usize>(),
            33 * 1173
        );
        // Default profile keeps the large queue.
        let mut plain = Client::new(Config::new(8, 100).unwrap());
        for _ in 0..100 {
            plain.queue(&[0; 1173]).unwrap();
        }

        // Under a gap (first datagram lost, rest selectively acked)
        // nothing retires, so the queue stays full and no new message
        // is admitted or sent until the gap fills.
        let mut server = Server::new(cfg, 1);
        let id = ([127, 0, 0, 1], 1).into();
        open(&mut client, &mut server, id);
        let batch = client.tick(5).unwrap();
        assert_eq!(batch.len(), 5); // Radio window at maximum size
        for packet in &batch[1..] {
            let ev = server.receive(id, packet, 5).unwrap();
            client.receive(&ev.packets[0], 5).unwrap();
        }
        let session = client.session.as_ref().unwrap();
        assert_eq!(session.outbox.items.len(), 33);
        assert_eq!(session.outbox.sent.len(), 5);
        assert_eq!(session.reliable.unacked_count(), 1);
        assert!(matches!(client.queue(&[0; 1173]), Err(Error::Full)));
        assert!(client.tick(6).unwrap().is_empty());

        // Filling the gap retires the prefix and admits exactly that
        // many refills.
        let ev = server.receive(id, &batch[0], 7).unwrap();
        assert_eq!(ev.messages.len(), 5);
        client.receive(&ev.packets[0], 7).unwrap();
        for _ in 0..5 {
            client.queue(&[0; 1173]).unwrap();
        }
        assert!(matches!(client.queue(&[0; 1173]), Err(Error::Full)));
    }

    #[test]
    fn same_address_reconnect_replaces_session_and_replays_server_outbox() {
        // Violet profile, cap 1: a client that restarts (or whose BYE was
        // lost in a handoff) reconnects from the same address while the
        // server session is still live. Before this, the server ignored
        // the new-epoch REQUEST until its session expired (a full timeout
        // of retries) and then dropped its unconfirmed outbox.
        let cfg = Config::violet(100, 5_000).unwrap();
        let mut client = Client::new(cfg);
        let mut server = Server::new(cfg, 1);
        let id = ([127, 0, 0, 1], 1).into();
        open(&mut client, &mut server, id);
        server.connection(id).unwrap().queue(b"server-msg").unwrap();
        assert_eq!(server.tick(5).unwrap().len(), 1); // sent, then lost
        drop(client); // restart: client-side queued state is gone

        let mut client = Client::new(cfg);
        client.connect(100);
        let request = client.tick(100).unwrap().remove(0);
        let challenge = server.receive(id, &request, 100).unwrap().packets;
        assert_eq!(challenge.len(), 1);
        assert_eq!(challenge[0].len(), HEADER);
        let proof = client
            .receive(&challenge[0], 100)
            .unwrap()
            .packets
            .remove(0);
        let ack = server.receive(id, &proof, 100).unwrap().packets.remove(0);
        client.receive(&ack, 100).unwrap();
        // Connected immediately (one round trip), not at the 5,000 timeout.
        assert_eq!(client.state(), State::Connected);
        assert_eq!(server.state(id), State::Connected);
        // The server's unconfirmed message replays in the new epoch.
        let replay = server.tick(101).unwrap();
        assert_eq!(replay.len(), 1);
        let ev = client.receive(&replay[0].1, 101).unwrap();
        assert_eq!(ev.messages, [b"server-msg".to_vec()]);
        // And the new epoch carries fresh traffic both ways.
        client.queue(b"client-msg").unwrap();
        let batch = client.tick(102).unwrap();
        let ev = server.receive(id, &batch[0], 102).unwrap();
        assert_eq!(ev.messages, [b"client-msg".to_vec()]);
    }

    #[test]
    fn unproven_reconnect_request_keeps_live_session() {
        // A spoofed REQUEST (or a proof with the wrong token) from the
        // session's address must not displace the live session: only a
        // proof echoing the challenge token does.
        let cfg = Config::violet(100, 5_000).unwrap();
        let mut client = Client::new(cfg);
        let mut server = Server::new(cfg, 1);
        let id = ([127, 0, 0, 1], 1).into();
        open(&mut client, &mut server, id);
        let request = Epoch { nonce: 9, token: 0 }.frame(REQUEST, &[]);
        let challenge = server.receive(id, &request, 10).unwrap().packets;
        assert_eq!(challenge.len(), 1);
        let wrong = Epoch { nonce: 9, token: 1 }.frame(PROOF, &[]);
        assert!(server.receive(id, &wrong, 11).unwrap().packets.is_empty());
        assert_eq!(server.state(id), State::Connected);
        // Old-epoch traffic still flows.
        client.queue(b"still-here").unwrap();
        let batch = client.tick(12).unwrap();
        let ev = server.receive(id, &batch[0], 12).unwrap();
        assert_eq!(ev.messages, [b"still-here".to_vec()]);
        // A stale-epoch DATA packet is still ignored, not delivered.
        let stale = Epoch { nonce: 9, token: 1 }.frame(DATA, &[MSG_RELIABLE]);
        assert!(server.receive(id, &stale, 13).unwrap().messages.is_empty());
    }

    #[test]
    fn multiplex_blocks_and_close() {
        let cfg = Config::new(8, 40).unwrap();
        let mut a = Client::new(cfg);
        let mut b = Client::new(cfg);
        let mut s = Server::new(cfg, 2);
        let id = ([127, 0, 0, 1], 1).into();
        let other = ([127, 0, 0, 1], 2).into();
        open(&mut a, &mut s, id);
        open(&mut b, &mut s, other);
        let bytes = vec![5; 5000];
        let mut blocks = vec![];
        for p in a.connection().unwrap().send_block(&bytes, 5).unwrap() {
            assert!(p.len() <= MTU);
            assert!(s.receive(other, &p, 5).unwrap().packets.is_empty());
            let ev = s.receive(id, &p, 5).unwrap();
            blocks.extend(ev.blocks);
            for ack in ev.packets {
                a.receive(&ack, 6).unwrap();
            }
        }
        assert_eq!(blocks, [bytes]);
        for p in s.disconnect(id) {
            a.receive(&p, 7).unwrap();
        }
        assert_eq!(a.state(), State::Disconnected);
        let burst = b.disconnect();
        assert_eq!(burst.len(), 10);
        for p in burst {
            s.receive(other, &p, 8).unwrap();
        }
        assert_eq!(s.state(other), State::Disconnected);
    }
    #[test]
    fn half_open_cap_expires_even_with_retries() {
        assert!(Config::new(10, 10).is_err());
        let cfg = Config::new(2, 10).unwrap();
        let mut s = Server::new(cfg, 1);
        let id = ([127, 0, 0, 1], 1).into();
        let other = ([127, 0, 0, 1], 2).into();
        let r = Epoch { nonce: 7, token: 0 }.frame(REQUEST, &[]);
        let challenge = s.receive(id, &r, 0).unwrap().packets.remove(0);
        let (_, e, _) = parse(&challenge).unwrap();
        let proof = e.frame(PROOF, &[]);
        assert!(s.receive(other, &proof, 1).unwrap().packets.is_empty());
        assert!(s.receive(other, &r, 1).unwrap().packets.is_empty());
        s.receive(id, &r, 9).unwrap();
        assert!(s.receive(id, &proof, 10).unwrap().packets.is_empty());
        s.tick(10).unwrap();
        assert_eq!(s.state(id), State::Disconnected);
        assert_eq!(s.receive(other, &r, 11).unwrap().packets.len(), 1);
    }
    #[test]
    fn new_attempt_displaces_stale_pending_entry() {
        let cfg = Config::new(2, 10).unwrap();
        let mut s = Server::new(cfg, 4);
        let id: ClientId = ([127, 0, 0, 1], 1).into();
        let stale = Epoch { nonce: 1, token: 0 }.frame(REQUEST, &[]);
        let fresh = Epoch { nonce: 2, token: 0 }.frame(REQUEST, &[]);
        s.receive(id, &stale, 0).unwrap();
        let challenge = s.receive(id, &fresh, 1).unwrap().packets.remove(0);
        let (_, e, _) = parse(&challenge).unwrap();
        assert_eq!(e.nonce, 2);
        let proof = e.frame(PROOF, &[]);
        assert_eq!(s.receive(id, &proof, 2).unwrap().packets.len(), 1);
        assert_eq!(s.state(id), State::Connected);
    }
    proptest! {
        #[test]
        fn frame_round_trip(nonce in any::<u64>(),token in any::<u64>(), body in proptest::collection::vec(any::<u8>(),1..1184)){
            let epoch=Epoch{nonce,token};let packet=epoch.frame(DATA,&body);
            prop_assert_eq!(parse(&packet).unwrap(),(DATA,epoch,body.as_slice()));
        }
    }
}
