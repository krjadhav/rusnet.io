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

- [x] 1. Reading and Writing Packets
- [x] 2. Serialization Strategies
- [x] 3. Packet Fragmentation and Reassembly
- [x] 4. Sending Large Blocks of Data
- [x] 5. Reliable Ordered Messages
- [x] 6. Client/Server Connections

## Feature flags

| flag      | effect                                              |
|-----------|-----------------------------------------------------|
| `bitcode` | `bitcode`-backed serializer for benchmarks          |
| `quic`    | QUIC DATAGRAM transport via `quinn`                 |

## QUIC comparison

Loopback medians over 11 trials at v0.8.0, with one message acknowledged at a time and seeded application-level loss.
| Workload | Raw UDP | QUIC DATAGRAM | Faster |
|---|---:|---:|---|
| Cold first byte | 0.101 ms | 1.474 ms | UDP |
| 1,000 reliable 8-byte messages | 19.14 ms | 51.72 ms | UDP |
| 256 KiB block, 10% loss | 4.81 ms | 12.31 ms | UDP |

## License

MIT OR Apache-2.0
