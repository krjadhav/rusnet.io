# rusnet on VioletOS

The first target is a Rust Open app sending ordered game inputs to one peer
over IPv4 UDP. Keep the game loop in charge of time, use one nonblocking
socket per peer, and measure drops and memory before adding transport features.
The existing wire format works with a desktop peer running the default config.

## Try it

```sh
cargo run --example demo_ch6 -- --violet
cargo test --test violet -- --nocapture
cargo test session_rings -- --nocapture
cargo bench --bench connection
```

The [example](../examples/demo_ch6.rs) runs both peers inside one process.
It checks 1,000 sequence numbers over real loopback sockets. On an Apple
silicon Mac it finished at tick 67 with a peak of 16 client datagrams per tick.
The [queue test](../tests/violet.rs) runs without sockets or sleeps.

For a client, start with `Client::new(Config::violet(100, 5_000)?)` if your
ticks are milliseconds. Pass monotonic elapsed milliseconds to `connect`,
`tick` and `receive`. Drain incoming datagrams until `WouldBlock`, send the
replies in `Events::packets`, and send the output of `tick` once per update.
Use the profile on each end that sends bursts. A peer using `Config::new`
retains its original send window. Sessions transmit tokens and data in clear.
Keep sensitive data off this transport.

## Open app setup

- Declare `caps: net` in the app manifest and obtain network consent.
  Use `127.0.0.1:0` for same-app loopback. For a Wi-Fi client, bind
  `0.0.0.0:0` and connect the UDP socket to the server. Phone Internet's
  relay cannot carry UDP.
- A receiving app needs `serve: apps` for loopback from other apps, or
  `serve: lan` for unsolicited LAN traffic on a wildcard bind. Use a port
  above 1023. Shield policy still applies.
- Build with the Violet Open app tooling for packaging and RELRO sealing.
  The demo cross-links as a static ELF for `aarch64-unknown-linux-musl`
  and `armv7-unknown-linux-musleabihf`. This checks target compatibility.
  The measurements here come from the Mac and a queue model. Handset and
  Preview measurements are still outstanding.

## Why the window depends on message size

VioletOS [loopback](https://github.com/Immortal-Protocols/VioletOS/blob/439b7c33/runtime/open/sockets.rs)
can queue 16 datagrams per socket. The smaller
[Radio transmit ring](https://github.com/Immortal-Protocols/VioletOS/blob/439b7c33/runtime/open/net.rs)
holds 8,192 bytes. A successful send can still lose a datagram when a queue
fills. Each message consumes 27 bytes of rusnet headers plus its payload,
9 bytes of Radio framing and up to 255 bytes reserved for a destination name.
Five maximum-size messages fit. Small inputs can use all 16 positions.

The profile counts the unretired prefix of the reliable queue, including
selectively acknowledged entries behind a gap. This leaves room for simultaneous
retries. It assumes one session and an initially empty queue. Immediate ACKs,
heartbeats, block fragments and other sessions sharing a socket can still
compete for space. Schedule bulk transfers separately.

### Results for 1,000 messages

Each cell gives **queue drops / data rounds**. A round drains one client
burst and returns its ACKs immediately. Retries occur after eight ticks.
The fixed policy feeds five new messages per tick. The other two start
with all messages queued. Drops include repeated attempts.

| Model and application payload | Default | Fixed five | Violet |
| --- | ---: | ---: | ---: |
| Loopback, 4 bytes | 279 / 264 | 0 / 200 | 0 / 63 |
| Radio, 1,173 bytes with maximum name reservation | 1,488 / 784 | 0 / 200 | 0 / 200 |

The same test also checks ordered delivery with 10% seeded forward loss,
5% duplication and up to three ticks of delay. Queue drops and simulated
network loss are counted separately.

Correlated loss is harsher than iid loss for a fixed-rate sender. A second
test drops every forward datagram for K consecutive ticks once half the
messages are delivered (a handoff/interference burst; retries fire every
eight ticks). The Violet profile still has **zero queue drops** at
K = 8, 16 and 32 in both models, finishes in exactly K extra rounds
(63 → 71/79/95 loopback, 200 → 208/216/232 Radio), and resends each
burst-dropped datagram exactly once. Fixed five-per-tick feeding, which is
drop-free without loss, breaks under the same burst (1/126/126 queue drops
loopback, 690 Radio at every K) because it keeps adding new messages while
retries pile up behind the gap. Counting the whole unretired prefix is
what reserves room for the simultaneous retry burst.

Sessions can have at most 33 sequence positions outstanding. Two 64-slot
rings cover that span across wraparound. On the 64-bit host their combined
storage fell from 229,376 to 5,120 bytes per endpoint. Standalone
`ReliableEndpoint` keeps its larger capacity. The rings now also allocate
lazily — the send ring (3,072 bytes) on the first reliable send, the
receive ring (2,048 bytes) on the first message buffered behind a gap —
so construction, the handshake, ack-only traffic and in-order delivery
allocate no ring storage. A counting-allocator probe on a small x86-64 VM
(3 × 2,000 handshakes, exact counts) measured a fresh Violet handshake
including `Client`/`Server` construction at 14 allocations / 12,508 bytes
before, of which the two endpoints' rings were 10,240 bytes (82%); after,
10 allocations / 2,300 bytes, with the same 68 wire bytes (the endpoint
struct grows 8 bytes to remember the unallocated capacities, which also
enlarges the server's session hash table slightly). The remaining bytes
are the four datagrams and their outer vectors plus the server's
pending/session hash tables. A session that never sends reliable traffic
never allocates the send ring, and one that only receives in order never
allocates the receive ring; capacities are unchanged once allocated.

Queued payloads are bounded too: the Violet profile's outgoing queue holds
at most 33 messages (one ack window) and `queue` returns `Error::Full`
beyond that, so refill as acknowledgements retire messages rather than
queueing a whole transfer up front. For uniform payload size `s`, retained
reliable-queue payload per endpoint is at most `33s` queued, plus a
duplicate of each in-flight message (`min(16, floor(8192 / (291 + s)))`
messages), plus `32s` buffered behind a receive gap from a session peer.
At the maximum `s = 1,173` that is 38,709 + 5,865 + 37,536 payload bytes,
87,230 bytes including the rings — versus 4,853,129 bytes when the queue
alone could hold 4,096 maximum-size messages. This excludes block state,
allocator and container capacity overhead, and transient packet buffers.

The existing Criterion benchmarks compare the default configuration at
`19830ee` with v0.9.0 on the same Mac. With 30 samples, one second of
warmup and two seconds of measurement, the in-memory handshake went from
8.87 µs to 0.62 µs. Delivery of 1,000 messages went from 228.51 µs to
206.46 µs. Both benchmarks exclude socket I/O and network latency.

## Reconnect cost

A fresh handshake is four 17-byte datagrams (68 bytes, two round trips);
there is no shorter resume token. What carries over an epoch change is
only the unretired reliable outbox: the client preserves its own across a
timeout, and a client that restarts or loses its BYE can now reconnect
from the same address while the server session is still live — the new
epoch is challenged as usual, replaces the old session only when the
proof returns (an unproven request cannot kill a live session), and the
server replays its unconfirmed messages in the new epoch. In a tick model
with `Config::violet(100, 5_000)` and cap 1, that reconnect previously
waited for the server session to expire: connected at tick 5,000 after
starting at 100, 50 REQUEST retries, 102 datagrams / 2,714 bytes, and the
server's unconfirmed message was lost. It now connects in the same tick
the proof returns, for the same 68 handshake bytes plus the replay, and
the message is delivered. Reliable and block state are rebuilt per epoch,
so applications still need IDs for cross-epoch deduplication. If the
address itself changes (new NAT mapping after a Wi-Fi/cellular handoff)
or the server session already expired, the server's unconfirmed messages
are not replayed; with cap 1 the new address also waits for the old
session to expire. Handset measurements are still outstanding, as above.

## Next measurements

Use the same 1,000-message workload in Preview and on both supported boards.
Record p95 delivery latency, resend counts, peak resident memory and idle
wakeups. Then test bidirectional traffic mixed with block transfers to decide
how much of each socket's budget to reserve for replies.
