//! Drive the handshake and a reliable message through two real UDP sockets.
//! Pass --violet to check a burst of 1,000 ordered messages on one app’s loopback.
use rusnet::connection::{Client, Config, Server};
use std::{error::Error, net::UdpSocket, time::Duration};
fn main() -> Result<(), Box<dyn Error>> {
    let violet = std::env::args_os().any(|arg| arg == "--violet");
    let cfg = if violet {
        Config::violet(10, 60)?
    } else {
        Config::new(10, 60)?
    };
    let mut client = Client::new(cfg);
    let mut server = Server::new(cfg, 4);
    let a = UdpSocket::bind("127.0.0.1:0")?;
    let b = UdpSocket::bind("127.0.0.1:0")?;
    a.connect(b.local_addr()?)?;
    b.set_nonblocking(true)?;
    a.set_nonblocking(true)?;
    client.connect(0);
    let mut delivered = 0u32;
    let mut peak = 0;
    let mut queued = 0u32;
    if !violet {
        client.queue(b"hello over UDP")?;
    }
    // One extra byte keeps oversized datagrams invalid after truncation.
    let mut buf = [0; 1201];
    for tick in 0..500 {
        // Violet queue holds one ack window; refill as messages retire.
        while violet && queued < 1000 && client.queue(&queued.to_le_bytes()).is_ok() {
            queued += 1;
        }
        let packets = client.tick(tick)?;
        peak = peak.max(packets.len());
        for p in packets {
            a.send(&p)?;
        }
        for (id, p) in server.tick(tick)? {
            b.send_to(&p, id)?;
        }
        loop {
            let (n, id) = match b.recv_from(&mut buf) {
                Ok(pair) => pair,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            };
            let ev = server.receive(id, &buf[..n], tick)?;
            for p in ev.packets {
                b.send_to(&p, id)?;
            }
            for msg in ev.messages {
                if violet {
                    if msg != delivered.to_le_bytes() {
                        return Err("unexpected message sequence".into());
                    }
                    delivered += 1;
                    if delivered == 1000 {
                        println!(
                            "tick {tick}, {delivered} ordered messages, peak {peak} datagrams per tick"
                        );
                        return Ok(());
                    }
                    continue;
                }
                println!(
                    "tick {tick}, {:?}: {}",
                    client.state(),
                    String::from_utf8(msg)?
                );
                return Ok(());
            }
        }
        loop {
            let n = match a.recv(&mut buf) {
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            };
            for p in client.receive(&buf[..n], tick)?.packets {
                a.send(&p)?;
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    Err("UDP demo timed out".into())
}
