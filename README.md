# rusnet.io

A game network protocol written in Rust, built from first principles: bit-level
packet serialization, fragmentation and reassembly, reliable ordered delivery,
and client/server session management over raw UDP — with an optional QUIC
DATAGRAM (RFC 9221) transport behind a feature flag, and a `bitcode`-backed
serializer that can be benchmarked against the built-in bit-packer.

This is a variant, not a port: the wire format, APIs, and tests are original,
with property-based round-trip testing and a deterministic chaos harness
(seeded loss / reorder / duplication / MTU jitter) baked in from the start.

## Chapters

- [ ] 1. Reading and Writing Packets
- [ ] 2. Serialization Strategies
- [ ] 3. Packet Fragmentation and Reassembly
- [ ] 4. Sending Large Blocks of Data
- [ ] 5. Reliable Ordered Messages
- [ ] 6. Client/Server Connections

## Feature flags

| flag      | effect                                              |
|-----------|-----------------------------------------------------|
| `bitcode` | `bitcode`-backed serializer for benchmarks          |
| `quic`    | QUIC DATAGRAM transport via `quinn`                 |

## License

MIT OR Apache-2.0
