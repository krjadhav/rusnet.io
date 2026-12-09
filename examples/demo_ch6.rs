//! Drive the handshake and a reliable message through two real UDP sockets.
use rusnet::connection::{Client, Config, Server};
use std::{error::Error, net::UdpSocket, time::Duration};
fn main() -> Result<(), Box<dyn Error>> {
    let cfg = Config::new(10, 60)?;
    let mut client = Client::new(cfg);
    let mut server = Server::new(cfg, 4);
    let a = UdpSocket::bind("127.0.0.1:0")?;
    let b = UdpSocket::bind("127.0.0.1:0")?;
    a.connect(b.local_addr()?)?;
    b.set_nonblocking(true)?;
    a.set_nonblocking(true)?;
    client.connect(0);
    client.queue(b"hello over UDP")?;
    let mut buf = [0; 65536];
    for tick in 0..500 {
        for p in client.tick(tick)? {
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
            if let Some(msg) = ev.messages.into_iter().next() {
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
