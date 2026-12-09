//! Loopback application-completion latencies. Both paths use the same
//! selective acknowledgements and the same seeded application datagram loss.
use quinn::{ClientConfig, Connection, Endpoint, ServerConfig};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rusnet::{
    block::{BlockEvent, BlockReceiver, BlockSender},
    connection::{Client, Config, Server},
    reliable::ReliableEndpoint,
};
use rustls::{RootCertStore, pki_types::PrivatePkcs8KeyDer};
use std::{
    error::Error,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::net::UdpSocket;
type Result<T> = std::result::Result<T, Box<dyn Error>>;

enum Link {
    Udp(UdpSocket, UdpSocket),
    Datagram(Connection, Connection),
}
impl Link {
    async fn cross(&self, data: Vec<u8>, reverse: bool) -> Result<Vec<u8>> {
        match self {
            Self::Udp(a, b) => {
                let (tx, rx) = if reverse { (b, a) } else { (a, b) };
                tx.send(&data).await?;
                let mut buf = [0; 2048];
                let n = rx.recv(&mut buf).await?;
                Ok(buf[..n].to_vec())
            }
            Self::Datagram(a, b) => {
                let (tx, rx) = if reverse { (b, a) } else { (a, b) };
                tx.send_datagram_wait(data.into()).await?;
                Ok(rx.read_datagram().await?.to_vec())
            }
        }
    }
}

async fn raw() -> Result<(Link, u128)> {
    let a = UdpSocket::bind("127.0.0.1:0").await?;
    let b = UdpSocket::bind("127.0.0.1:0").await?;
    let id = a.local_addr()?;
    a.connect(b.local_addr()?).await?;
    b.connect(id).await?;
    let link = Link::Udp(a, b);
    let cfg = Config::new(10, 60)?;
    let (mut client, mut server) = (Client::new(cfg), Server::new(cfg, 1));
    let start = Instant::now();
    client.connect(0);
    client.queue(b"x")?;
    let mut outbound = client.tick(0)?;
    for tick in 0..3 {
        for packet in std::mem::take(&mut outbound) {
            let events = server.receive(id, &link.cross(packet, false).await?, tick * 2 + 1)?;
            if events.messages == [b"x"] {
                return Ok((link, start.elapsed().as_nanos()));
            }
            for reply in events.packets {
                outbound.extend(
                    client
                        .receive(&link.cross(reply, true).await?, tick * 2 + 2)?
                        .packets,
                );
            }
        }
        outbound.extend(client.tick(tick * 2 + 2)?);
    }
    Err("first byte missing".into())
}

fn endpoints() -> Result<(Endpoint, Endpoint)> {
    let identity = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
    let cert = identity.cert.der().clone();
    let mut roots = RootCertStore::empty();
    roots.add(cert.clone())?;
    let server = Endpoint::server(
        ServerConfig::with_single_cert(
            vec![cert],
            PrivatePkcs8KeyDer::from(identity.key_pair.serialize_der()).into(),
        )?,
        ([127, 0, 0, 1], 0).into(),
    )?;
    let mut client = Endpoint::client(([127, 0, 0, 1], 0).into())?;
    client.set_default_client_config(ClientConfig::with_root_certificates(Arc::new(roots))?);
    Ok((client, server))
}

async fn quic(client: &Endpoint, server: &Endpoint) -> Result<(Link, u128)> {
    let start = Instant::now();
    let outgoing = client.connect(server.local_addr()?, "localhost")?;
    let incoming = async { Ok::<_, Box<dyn Error>>(server.accept().await.ok_or("closed")?.await?) };
    let send = async {
        let conn = outgoing.await?;
        conn.send_datagram(vec![b'x'].into())?;
        Ok::<_, Box<dyn Error>>(conn)
    };
    let (a, b) = tokio::try_join!(send, incoming)?;
    assert_eq!(&b.read_datagram().await?[..], b"x");
    Ok((Link::Datagram(a, b), start.elapsed().as_nanos()))
}

async fn workloads(link: &Link) -> Result<[u128; 2]> {
    let start = Instant::now();
    let mut tx = ReliableEndpoint::new(8, 100);
    let mut rx = ReliableEndpoint::new(8, 100);
    for i in 0..1000u64 {
        let packet = link.cross(tx.send(&i.to_le_bytes(), i)?, false).await?;
        assert_eq!(rx.on_packet(&packet, i)?, [i.to_le_bytes()]);
        tx.on_packet(&link.cross(rx.make_ack(), true).await?, i)?;
    }
    let messages = start.elapsed().as_nanos();
    let data = vec![42; 256 * 1024];
    let mut rng = ChaCha8Rng::seed_from_u64(42);
    let mut sender = BlockSender::new(1100, 1, 8, 100)?;
    let mut receiver = BlockReceiver::new(1, 1000);
    let start = Instant::now();
    let (_, mut packets) = sender.send_block(&data, 0)?;
    let mut delivered = false;
    for tick in 0..10000 {
        for p in packets {
            if rng.random_bool(0.1) {
                continue;
            }
            let ack = match receiver.insert(&link.cross(p, false).await?, tick)? {
                BlockEvent::Ack(a) => a,
                BlockEvent::Complete { data: bytes, ack } => {
                    assert_eq!(data, bytes);
                    delivered = true;
                    ack
                }
            };
            if !rng.random_bool(0.1) {
                sender.on_ack(&link.cross(ack, true).await?)?;
            }
        }
        if sender.in_flight() == 0 && delivered {
            return Ok([messages, start.elapsed().as_nanos()]);
        }
        packets = sender.poll_retransmits(tick + 1).packets;
    }
    Err("block did not finish".into())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut samples = [
        [Vec::new(), Vec::new(), Vec::new()],
        [Vec::new(), Vec::new(), Vec::new()],
    ];
    for trial in 0..11 {
        for idx in [trial % 2, 1 - trial % 2] {
            let (client, server) = endpoints()?;
            let (link, first) = tokio::time::timeout(Duration::from_secs(5), async {
                if idx == 0 {
                    raw().await
                } else {
                    quic(&client, &server).await
                }
            })
            .await??;
            let [messages, block] =
                tokio::time::timeout(Duration::from_secs(30), workloads(&link)).await??;
            for (values, value) in samples[idx].iter_mut().zip([first, messages, block]) {
                values.push(value);
            }
        }
    }
    for (name, group) in ["udp", "quic"].into_iter().zip(samples) {
        let medians = group.map(|mut s| {
            s.sort_unstable();
            s[s.len() / 2]
        });
        println!(
            "{name} median_ns first_byte={} messages={} block={}",
            medians[0], medians[1], medians[2]
        );
    }
    Ok(())
}
