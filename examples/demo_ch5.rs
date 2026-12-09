use rusnet::reliable::ReliableEndpoint;
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut sender = ReliableEndpoint::new(8, 5);
    let mut receiver = ReliableEndpoint::new(8, 5);
    let first = sender.send(b"first", 0)?;
    let second = sender.send(b"second", 0)?;
    println!(
        "Second packet arrived first. Delivered {} messages.",
        receiver.on_packet(&second, 0)?.len()
    );
    for msg in receiver.on_packet(&first, 1)? {
        println!("Delivered {}", String::from_utf8(msg)?);
    }
    sender.on_packet(&receiver.make_ack(), 2)?;
    println!("Outstanding messages: {}", sender.unacked_count());
    Ok(())
}
