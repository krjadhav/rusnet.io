# rusnet.io

rusnet is a Rust game networking protocol that delivers ordered messages over UDP. Six runnable examples take you from writing a player's coordinates into a packet to exchanging a message between two sockets. The crate has its own wire format, and your application controls the sockets and the clock.

## Send a message over UDP

From the repository root, run the client and server together with stable Rust and Cargo. The demo opens two loopback sockets and queues a message while the client connects.

```sh
cargo run --example demo_ch6
```

When the handshake finishes and the server receives the message, the demo prints a line like `tick 6, Connected: hello over UDP`. To see how to drive the protocol from a game loop, follow the calls to `tick` and `receive` in the [UDP example](examples/demo_ch6.rs).

## Explore the six chapters

Run any chapter with `cargo run --example demo_chN`, replacing `N` with the chapter number.

| Chapter | What the example does | Implementation |
| --- | --- | --- |
| [1. Read and write packets](examples/demo_ch1.rs) | Encode a player's fields, inspect the wire bytes, then read the fields back. | [Packet reader and writer](src/packet.rs) |
| [2. Pack fields into bits](examples/demo_ch2.rs) | Compare the byte counts for the same entity with full-width and quantized fields. | [Bit packing](src/bits.rs) and [serialization](src/serialize.rs) |
| [3. Fragment and reassemble](examples/demo_ch3.rs) | Split a 1,000-byte payload to fit a 128-byte datagram limit and reassemble the fragments. | [Fragmenter and reassembler](src/fragment.rs) |
| [4. Transfer a block](examples/demo_ch4.rs) | Send 256 KiB through a simulated link with 15% packet loss and retry missing fragments. | [Block transfer](src/block.rs) |
| [5. Deliver messages in order](examples/demo_ch5.rs) | Feed the receiver the second message first. Watch it hold that message until the first arrives, then deliver both. | [Reliable endpoint](src/reliable.rs) |
| [6. Connect a client and server](examples/demo_ch6.rs) | Complete a challenge handshake and send a reliable message over loopback UDP. | [Session state machines](src/connection.rs) |

![The 10-byte reliable header contains a packet type, sequence number, latest acknowledgement, 32 acknowledgement bits, and flags.](docs/assets/reliable-header.svg)

One acknowledgement can report the latest sequence number and receipt of the preceding 32. If the sender keeps advancing while an old message awaits acknowledgement, that message can fall outside the window. The [reliable delivery tests](tests/chaos_reliable.rs) show how to pace sends within that limit.

## Test delivery under packet loss

```sh
cargo test --all-features
```

The suite combines property tests for packet encoding with a seeded channel that drops, delays, duplicates, and reorders packets and varies the maximum datagram size. Reusing a seed repeats the same channel conditions. The [block tests](tests/chaos_block.rs) exercise retries under loss. The [connection tests](tests/chaos_connection.rs) interrupt a link, let the session time out, and check that queued messages arrive after reconnection.

## Compare serializers and transports

The default build uses raw UDP and the built-in serializers. Enable `bitcode` to benchmark an alternate serializer. Enable `quic` to run the Quinn example, which carries a reliable rusnet packet inside a QUIC DATAGRAM.

```sh
cargo bench --features bitcode --bench serialize
cargo run --features quic --example quic_datagram
cargo bench --features quic --bench quic_bakeoff
```

The v0.8.0 loopback benchmark recorded these median completion times over 11 trials.

| Workload | Raw UDP | QUIC DATAGRAM |
| --- | ---: | ---: |
| Cold connection to first application byte | 0.101 ms | 1.474 ms |
| 1,000 individually acknowledged 8-byte messages | 19.14 ms | 51.72 ms |
| 256 KiB block with 10% seeded loss | 4.81 ms | 12.31 ms |

The cold measurement excludes endpoint construction and includes the handshake. Raw UDP sends its challenge in plaintext. QUIC sets up TLS. For the block transfer, the benchmark drops datagrams at the application layer, so the numbers measure rusnet's retries on loopback. See the [benchmark implementation](benches/quic_bakeoff.rs).

## License

MIT OR Apache-2.0
