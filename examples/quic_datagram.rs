//! Carry a chapter-five packet over an RFC 9221 datagram on loopback.
use quinn::{ClientConfig, Endpoint, ServerConfig};
use rusnet::reliable::ReliableEndpoint;
use rustls::{RootCertStore, pki_types::PrivatePkcs8KeyDer};
use std::{error::Error, sync::Arc, time::Duration};
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    tokio::time::timeout(Duration::from_secs(5), exchange()).await?
}
async fn exchange() -> Result<(), Box<dyn Error>> {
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
    let outgoing = client.connect(server.local_addr()?, "localhost")?;
    let incoming = async {
        server
            .accept()
            .await
            .ok_or("endpoint closed")?
            .await
            .map_err(Box::<dyn Error>::from)
    };
    let (a, b) = tokio::join!(outgoing, incoming);
    let a = a?;
    let b = b?;
    let mut sender = ReliableEndpoint::new(8, 8);
    let mut receiver = ReliableEndpoint::new(8, 8);
    a.send_datagram(sender.send(b"hello over QUIC DATAGRAM", 0)?.into())?;
    for m in receiver.on_packet(&b.read_datagram().await?, 1)? {
        println!("{}", String::from_utf8(m)?);
    }
    b.send_datagram(receiver.make_ack().into())?;
    sender.on_packet(&a.read_datagram().await?, 2)?;
    assert_eq!(sender.unacked_count(), 0);
    Ok(())
}
