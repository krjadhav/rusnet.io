# rusnet.io

At a gaming company I used to work at, we built a first-person extraction shooter and there was a lot of talk around netcode optimization. This was alien to me. I’d mostly dealt with async requests and stateless servers. I wanted to understand how games like that read and write packets.

A web server listens for requests, does some work asynchronously and sends responses back to clients. The web servers I was used to were generally stateless and most often I/O bound.

Game servers are different. Imagine a headless version of the game running in the cloud. It has to keep track of the state of the world and advance the simulation even if nobody sends a request. The traffic patterns are different too. Instead of infrequent requests from tens of thousands of clients, a game server might have far fewer clients, but process a continuous stream of input packets sent from each client 60 times per second, and broadcast the state of the world to clients 10, 20 or even 60 times per second.

And this state can be huge. Thousands of objects with hundreds of properties each. I kept coming across bitpacking tricks, hand-coded binary formats and delta encoding. I started with a much smaller problem. How many bytes does it take to tell another player where I am?

**rusnet** is what I ended up with in Rust. To see both ends of a connection on the same machine, I run `cargo run --example demo_ch6` from the repository root with stable Rust. The [UDP example](examples/demo_ch6.rs) opens two loopback sockets and queues a message while the client connects. On my Mac it printed `tick 5, Connected: hello over UDP`. The tick depends on when the sockets are ready.

I found it easier to understand what went across those sockets by looking at a single update first.

Encoding the world state as XML would be very verbose. JSON is somewhat compact. But it can still suffer from the same problem. The description of the data can be larger than the data itself. What if instead of fully describing the world state in each packet, we split it up into two parts?

1. A schema that describes the set of object classes and properties per class.
2. Data sent rapidly from server to client, encoded relative to the schema.

One way to do this is to send the schema once when the client connects. In rusnet the client and server already have it. It’s the order, type and size of the fields in the Rust code. Nothing in the first four bytes of the update tells me they’re a player ID.

### Text is very inefficient to communicate info

I tried taking the field names out. The update in the [packet example](examples/demo_ch1.rs) fits on one line as `42,1.5,-2.25,1,player-one`. I counted the bytes and got a surprise. That’s 25 bytes. The binary version also takes 25.

The text representation of integer values can be much less efficient than the binary format. For example, in text the largest unsigned 32-bit integer, `4294967295`, takes ten bytes, but in binary it takes just four. For `42` the arithmetic goes the other way.

In text, even the smallest numbers in the range 0–9 require at least one byte. In binary, values like 0, 11, 31 and 100 can be sent with fewer than eight bits if we know their range ahead of time.

If an integer value is negative, I spend a whole byte on the minus sign. There’s another byte for the decimal point in `-2.25`. The text representations of numerical values are of variable length, so I also need some way to tell where one value ends and the next begins.

That comma between the fields looked cheap until I tried putting a comma in the player’s name. Now I need rules for quoting or escaping it. With thousands of objects, all the separators, names and repeated descriptions add up. The thing I liked about the binary version was that I could tell how much room I’d need before I knew where the player was standing.

### Switching to a Binary Format

In the web world there are some really good libraries that read and write binary formats like [Protocol Buffers](https://protobuf.dev/), [FlatBuffers](https://flatbuffers.dev/), [Cap’n Proto](https://capnproto.org/) and [MessagePack](https://msgpack.org/).

If I upgrade a backend, older clients may still need to talk to it with the old format. A backend written in Go might need to talk to a web client written in JavaScript and other server-side components written in Python.

Here I can change both ends at once. That made it easy to try a custom format. It also made it easy to overlook a version mismatch. An older client can quite happily read a velocity where the new server wrote a position. Both are perfectly good floating point numbers.

So what are the benefits of using a library when I control both ends? Convenience. Ease of use. Less code to write, test and debug. I also wanted to know whether writing my own format actually saved any time. I tried [bitcode](https://docs.rs/bitcode/) and [rkyv](https://rkyv.org/) on the same set of entities to find out.

### Binary Format

One option for creating a custom binary protocol is to use the in-memory format of the data structures as the over-the-wire format. Put a packet type at the front, copy the corresponding structure into the packet and on read do the reverse.

It couldn’t get simpler. So what goes wrong?

The first thing I ran into was the [layout of a Rust struct](https://doc.rust-lang.org/reference/type-layout.html). The default representation gives the compiler room to reorder fields and insert padding. And if a struct contains a `Vec`, copying the struct doesn’t copy the elements. The address of a buffer on my Mac is of no use to another machine.

The next thing is endianness. Take the integer 42. Written as a four-byte little-endian integer it starts with `2a`. Read those same four bytes as big endian and I get 704,643,072. Both reads succeed. There’s no way for the reader to know which number I meant.

Then there are variable sized structures. If I have room for 32 elements but most of the time the array is empty or only has a few elements, it’s wasteful to always send the array at its worst case size. I’d like to send the actual number of elements followed by just those elements.

The next level of sophistication is read and write functions per packet. [PacketWriter and PacketReader](src/packet.rs) gave me a way to see exactly what happened to each field. I ran `cargo run --example demo_ch1` and marked where the reader was after each operation.

![A 25-byte update with little-endian ID, X, Y, alive flag, string length and player-one at offsets 0, 4, 8, 12, 13 and 15.](docs/assets/player.svg)

The writer starts with space for 64 bytes. Only the 25 bytes it actually wrote go into the packet. The first three reads use up 12 bytes. The next byte is `01`, so the player is alive. The two bytes `0a 00` say the name is ten bytes long. After reading `player-one` the reader reports zero bytes remaining.

I found it useful to work backwards from a short packet. Suppose the last byte never made it into the buffer I handed the reader. The length still says ten but only nine bytes remain. `read_str` returns `Underflow`. If all ten are present but they aren’t valid UTF-8, I get `InvalidUtf8` instead. A value of 2 in the alive field gives me `InvalidBool(2)`.

That last check surprised me. There’s enough room to read a byte and yet there’s still something wrong with the value. I ran into exactly the same problem when I started writing individual bits.

### Bitpacking

What if we have a value in the range [0, 1000]? We really only need ten bits to represent all possible values. Wouldn’t it be nice if we could write just ten bits, instead of rounding up to 16? What about boolean values? It would be nice to send these as one bit instead of eight!

I could group all the booleans together into one integer and serialize them as a group. But this gets tedious pretty quickly. A much more flexible way is a bitpacker. This is code that reads and writes non-multiples of eight bits to a buffer.

Let’s say we want to write three bits followed by ten bits, then 24. That’s 37 bits. We have to handle the case where the total number of bits doesn’t divide evenly into bytes.

![The first three bits of byte zero hold x. The ten bits of y straddle two bytes and z ends five bits into byte four.](docs/assets/bits.svg)

I drew the first bit written on the left. That’s bit zero, the least significant bit of the first byte. I found it much easier to follow [BitWriter](src/bits.rs) by keeping track of the empty space in the current byte.

1. Write the low three bits of `x`. Five bits remain in the first byte.
2. Write the low five bits of `y` into that space. Shift `y` right by five and write its remaining five bits at the start of the second byte.
3. There are three bits left in the second byte. Put the first three bits of `z` there. That leaves 21 bits. Two whole bytes take care of 16 of them. The last five go into the fifth byte.

A word-at-a-time implementation can do this with a scratch word. If I have 30 bits in scratch and add another ten, I need somewhere to put 40 bits. With a 64-bit scratch word I can flush the low 32 and keep the eight bits of overflow for the next write.

The Rust implementation fills bytes as it goes. Each time around the loop it takes the smaller of the number of bits remaining in the value and the space left in the byte. It masks off that many bits, shifts them into place and advances the bit count. I don’t have to remember to flush the last word.

To read the bitpacked data, start with the buffer sent over the network. Read off the low three bits. The next read asks for ten. Only five are available in this byte, so the reader takes those five and puts the low five from the following byte above them. Reading 24 more bits takes the cursor to bit 37.

I’d originally thought that telling the reader I had five bytes was enough. Five bytes give me 40 bits. If I accidentally ask for another boolean I’ll get a perfectly plausible `false` out of the padding. `into_bytes` returns both the buffer and its exact bit length. Giving `BitReader` the length 37 makes that extra read fail. If I send just the bytes, the layout or a separate length field has to supply that information.

### Beyond Bitpacking

Reading and writing integer values into a packet by specifying the number of bits to read and write is not the most user-friendly option.

Suppose I have an array with a maximum of 32 elements. Five bits give me 32 possible values. That sounded right until I remembered the empty array. There are 33 possible *counts*, from 0 through 32. The last valid *index* is 31.

Now suppose I increase the maximum from 32 to 200 but forget to change the six bits I allocated for the count. `write_bits` writes the low bits of the value. A count of 200 comes out as 8. The receiver reads eight elements and starts interpreting element nine as the next field.

One way around this is to define the maximum in terms of the number of bits sent. Another is to work out how many bits are required from the inclusive range. For a minimum of 0 and a maximum of 200, seven bits only get me to 127. I need eight.

There’s still a problem. All values in [0, 32] fit in six bits, but there are additional values within six bits that are outside the array bounds, [33, 63]. A successful six-bit read tells me nothing about whether the count fits the array.

That left me with two checks to make. Does the field fit in the packet? Does the value fit in the game? The bit reader can answer the first question. Only the code that knows about that array can answer the second.

## Serialization Strategies

Once I started checking for errors on every read, I found I was repeating the same few operations. Read a count. Read that many elements. Stop on the first error. And somewhere else I’d written the other half of the same format in the opposite direction.

I wanted to keep the rules for writing a value together with the rules for reading it back. That’s where serialization started to make sense to me.

### Serializing Bits

The simplest case is three integer variables, `x`, `y` and `z`, with 32 bits each. If I know nothing about their values, that’s 96 bits. If each is in the range [0, 1000], the same three variables fit in 30 bits. Taken on their own they occupy four bytes. In a continuous bitstream I can use the two remaining bits for something else.

Now consider a rigid body at rest. It has a position, an orientation, a linear velocity and an angular velocity. If the last two are both zero, why send six floating point values to say so?

I can write a single bit indicating whether the body is at rest. If it is, the reader supplies zero for both velocities. Otherwise it reads the six components. The interesting part is what happens when the body *comes* to rest. If I simply skip reading velocity and reuse the old object, it keeps moving.

This is a layout I can build with the primitives. The [runnable example](examples/demo_ch2.rs) uses a simpler fixed layout, so I could account for every bit before trying to leave fields out.

![The 21-byte player record becomes nine bytes with a 16-bit ID, three 16-bit coordinates, seven health bits and one alive bit.](docs/assets/packing.svg)

`cargo run --example demo_ch2` wrote 21 bytes with the byte writer and 72 bits, or nine bytes, with the bit writer. The ID was 7, health was 87 and the player was alive. All three came back exactly. The position didn’t.

### Implementation in Rust

The [Serialize trait](src/serialize.rs) pairs a `write` operation with a `read` operation for the byte format. The implementations for the primitive numbers are almost identical. A small Rust macro supplies the matching reader and writer for each type. The implementations for composite values call those operations and use `?` to return as soon as one fails.

I’d expected to be able to carry on with the next field after a failed read. With a variable length array I might have read the count and half the elements before finding out something was wrong. I no longer know where the next field starts. I discard the packet.

For the byte format I can test that writing a value and reading it back gives me the same value. There’s no need to convert a floating point number to decimal first. The writer preserves the bits of an `f32` in little-endian order.

But what about situations where we don’t need full precision? What about a floating point value in the range [0, 10] with an acceptable precision of 0.01? Is there a way to send this over the network using fewer bits?

The trick is to divide by 0.01, round to an integer in the range [0, 1000] and send that value over the network. On the other side, convert back to a float by multiplying by 0.01. That costs ten bits.

`Quantizer` starts at the other end of the problem. I give it a minimum, a maximum and a bit budget. It clamps the input to the range, subtracts the minimum, divides by the span and scales the result across all the available integer codes. Rounding gives me the code to send. Decoding reverses the scaling.

For 16 bits there are 65,536 codes and 65,535 intervals between them. I kept getting this off by one until I drew the two-bit case. Four points, three gaps. If the two endpoints matter, the gaps are what I divide the range by.

### Serializing Vectors and Quaternions

Once I could serialize floating point values I could serialize a vector by doing the same thing three times. In the example, position is bounded between −2,048 and 2,048 on each axis. Each step is 4,096 / 65,535, or about 0.0625 world units. Rounding to the nearest step puts an in-range value within about 0.03125 units before floating point rounding.

| Coordinate | Written | Read back, printed to two decimals |
| --- | ---: | ---: |
| X | 12.50 | 12.47 |
| Y | −3.25 | −3.22 |
| Z | 100.00 | 99.97 |

Even zero falls between two codes in this symmetric range. And the small rounding error says nothing about an object outside the world. A position of 3,000 would come back as 2,048. I found that choosing the range was as important as choosing the number of bits.

The [snapshot benchmark](benches/serialize.rs) adds velocity. Its range is only −64 to 64, so the same 16 bits give me steps about 32 times smaller. Position and velocity together take 96 bits instead of 192.

A quaternion gave me another way to think about this. I could send four floats for an orientation. For a unit quaternion the sum of their squares is one, so knowing three components tells me the magnitude of the fourth. I’d still need to know which component was left out and how to recover its sign.

One possible encoding is to leave out the largest component by absolute value, use two bits to identify it and flip the signs of all four components if the omitted one is negative. The two signs of a unit quaternion represent the same rotation. On read I can take the positive square root of one minus the sum of the other three squares, allowing for rounding. I haven’t included a quaternion codec in rusnet. The measured sizes below are for position and velocity only alongside the ID, health and alive flag.

### Serializing Strings and Arrays

What if I need to serialize a string over the network?

I could send a null-terminated string and scan for the end. With a length up front I know immediately whether there are enough bytes left. The length of `player-one` happens to be both ten characters and ten bytes. The distinction matters as soon as I put a name like `Zoë` into the packet. That takes four bytes of UTF-8.

`write_str` and `write_bytes` prefix the data with a little-endian `u16` byte count. That limits one field to 65,535 bytes. `read_str` can return a string borrowed from the packet. Reading an owned `String` through `Serialize` makes a copy. That difference showed up again when I tried rkyv.

What if the last field I wrote ended three bits into a byte? I can bitpack every byte of the string across two adjacent bytes, or I can spend five bits to get back to a byte boundary. `BitWriter::align` fills that gap with zeros. `BitReader::align` skips it. The reader doesn’t check the skipped bits. Both sides still have to agree on where alignment occurs.

A `Vec<T>` starts with a `u16` *element* count followed by each element in turn. Three `u32` values take 14 bytes including the count. A `Vec<u8>` happens to have exactly the same representation as a length-prefixed blob. The reader caps its initial reservation at 4,096 elements and then reads each value. That reservation is separate from the maximum count.

An `Option<T>` has one more decision to make. Is there a value at all? In the byte serializer the presence flag takes a whole byte. In a hand-packed layout I can make that decision with one bit.

### Serializing Array Subsets

Sooner or later I need to serialize an array of objects over the network. Perhaps the server needs to send object state down to the client, or there is an array of messages to be sent.

This is straightforward if we’re sending all objects in the array. Just iterate across the array and serialize each object in turn. But what if we want to send a subset of the array?

The simplest approach is to iterate across all objects in the array and serialize a bit per object indicating whether that object is to be sent. If the value of the bit is 1 then the object data follows in the bitstream, otherwise it’s omitted.

For 4,096 objects that’s 512 bytes even when nothing changed. What if I write the count followed by the index of each object I’m sending? Each index costs 12 bits. I need 13 bits for a count that includes both 0 and 4,096.

| Objects sent | One bit per object | Count and absolute indices |
| ---: | ---: | ---: |
| 0 | 4,096 bits | 13 bits |
| 10 | 4,096 bits | 133 bits |
| 340 | 4,096 bits | 4,093 bits |
| 341 | 4,096 bits | 4,105 bits |
| 2,048 | 4,096 bits | 24,589 bits |

These are calculated indexing costs before padding or object data. I was surprised how early the two columns crossed. At 341 changes I’m still sending less than a tenth of the objects.

There’s another difference. On write I’m walking the set of objects looking for the ones that changed. On read I’m walking just the entries in the packet. If I put the count first, I either have to know it before I start writing or collect the changed indices as I go. A list of changed objects maintained by the simulation would already have that information.

I can reduce the overhead by encoding each object index relative to the previous object index. Think about it. We’re walking from left to right along an array, so object indices start at 0 and go up to the size of the array minus one. A run of nearby objects might have indices 700, 701, 702, 712 and 713. After 700 the differences are just 1, 1, 10 and 1.

For example, I could spend one bit to say “the next one” and otherwise write a zero followed by the full 12-bit index. The five indices above would cost 12 + 1 + 1 + 13 + 1 = 28 bits instead of 60. If none were adjacent I’d spend 64. Adding a short code for a gap of 2 through 17 would help some distributions and cost an extra decision on others.

There’s a catch with sending only changes. If I say “object 700 moved another two units”, which position did the client start with? A dropped update changes the answer. I’d need a baseline both ends agree on. The benchmark below sends complete snapshots so I can compare their sizes without assuming anything about a previous packet.

### Protocol IDs, CRC32 and Serialization Checks

We’re sending a completely unattributed binary stream. What if I somehow get read and write out of sync? How can I debug this? What if somebody tries to connect to the latest server code with an old version of the client?

One technique is to include a protocol ID in the packet. For example, it could be a combination of a unique number for the game and a hash of the wire format. Another is to calculate a CRC32 over the packet and include the result in the header. If both sides already know the protocol ID, they could include it in the checksum calculation without transmitting it.

I originally grouped all these checks together. They answer different questions. A version identifies the layout. A checksum can catch accidental corruption. A known marker between sections can help find the first place the reader lost its way. None establishes who sent the packet.

rusnet doesn’t add a protocol hash, CRC32 or section markers. The message type selects a parser. The parser checks lengths and field values. I can also check how many bytes remain at the end, compare decoded values with the originals and keep a known packet to catch a change that both reader and writer picked up together.

I wanted to see what those choices cost. I ran `cargo bench --all-features --bench serialize` on an **Apple M3 Max with 14 CPU cores and 36 GiB of memory**, running macOS 15.8.2, native arm64 Rust 1.94.1. I used the optimized Cargo bench profile with fat LTO and one code generation unit. I took these measurements on 15 December 2026. The Criterion 0.5.1 figures here and below are the middle estimates from 100 samples after a three-second warm-up, with a five-second measurement target.

| 64 entities | Encoded bytes | Encode | Decode to owned values |
| --- | ---: | ---: | ---: |
| Byte writer | 2,112 | 555 ns | 251 ns |
| Bit writer | 960 | 1,887 ns | 1,462 ns |
| bitcode 0.6.9 | 1,677 | 620 ns | 189 ns |
| rkyv 0.8.18 | 2,312 | 329 ns | 84.9 ns |

The byte writer spends 33 bytes per entity. Four for the ID, 24 for the two vectors, four for health and one for the boolean. The bit writer spends 15. Both decoders already know there are 64 entities. bitcode and rkyv encode the collection too. The IDs here are consecutive, the health values are small and one position component is constant. I wouldn’t expect the same byte counts from every set of players.

I tried rkyv because I wanted to see what it meant to read an archived value in place. The benchmark checks that the archive decodes back to the original vector. I timed that operation separately from [checked access](https://docs.rs/rkyv/0.8.18/rkyv/fn.access.html), which took 19.1 ns to validate the archive and return a borrowed view. That timing ends before doing any game logic with the entities. It uses the aligned buffer produced by rkyv. A slice starting partway through a received datagram might have different alignment.

![Only the 960-byte packed snapshot fits the session’s 1,173-byte reliable message budget.](docs/assets/sizes.svg)

The smallest packet took the longest to write. It also changed the coordinates. In return it saved 1,152 bytes per snapshot over the byte writer. At a hypothetical 20 snapshots per second that’s 23,040 bytes per second per client before headers. But the most useful difference for me was that 960 bytes fit in one rusnet message.

I profiled the packed write separately with `cargo bench --all-features --bench serialize -- bit_encode --profile-time 10`. Two seconds into the run I used macOS `sample` on the benchmark process for five seconds at a 1 ms interval. Of 4,278 main-thread samples, 3,798 (88.8%) had `encode_bits` at the top of the stack. Buffer growth and allocation also showed up. With optimizations and inlining I can’t tell from that figure alone how much time went into quantizing the floats and how much went into moving individual bits.

I also ran the separate [packet benchmark](benches/packets.rs). It writes a count followed by 64 updates with flags and a name, then reads the fields without building an owned vector. That’s 4 + 64 × 38 = 2,436 bytes. Writing took 274 ns, reading 421 ns and the combined round trip 708 ns. I nearly put those in the same table before noticing the two readers were doing different jobs.

## Packet Fragmentation and Reassembly

As soon as I had something interesting to put in a packet I ran into another question. How big should our packets be?

To answer this I needed a bit of background about how packets are actually sent over the Internet. Packets hop from one router to another to reach their destination. Each link along this route has a maximum transmission unit, or MTU. The smallest one along the path is the one that matters.

I could write a multiplayer game where the average packet size is quite small, let’s say a few hundred bytes. Every now and then a lot of stuff is happening in the game and there’s a burst of packet loss. If I include all the unacknowledged events in each new packet, the packets get larger just when I’m already having trouble getting them through.

Another common case is delta encoded snapshots in a first-person shooter. Here packet size depends on how much state changed between the baseline and current snapshots for each client. A player who missed the last few updates might need the largest delta.

### MTU in the real world

I looked up the default route with `route -n get default` and checked the interfaces with `ifconfig`. On this Mac, `en0` reported an MTU of 1,500 bytes. The loopback interface `lo0` reported **16,384**. Suddenly a successful test between two sockets on my laptop didn’t tell me very much about packet size on the way to another player.

There are several sizes here that I’d been calling the MTU.

| Starting point | What occupies the space | Bytes left for the UDP payload |
| --- | --- | ---: |
| 1,500-byte IPv4 packet | 20-byte base IP header and 8-byte UDP header | 1,472 |
| 1,500-byte IPv6 packet | 40-byte base IP header and 8-byte UDP header | 1,452 |
| 1,280-byte IPv6 packet | Same base headers | 1,232 |

Those are calculated budgets without options, extension headers or tunnel overhead. The local interface can’t tell me whether a smaller link sits further along the route. IPv4 can fragment in transit when permitted. With [IPv6](https://www.rfc-editor.org/rfc/rfc8200.html#section-4.5) only the source fragments a packet. Losing one IP fragment prevents delivery of the whole datagram.

The [UDP usage guidelines](https://www.rfc-editor.org/rfc/rfc8085.html#section-3.2) helped me separate IP fragmentation from splitting up the data myself. [Datagram packetization layer path MTU discovery](https://www.rfc-editor.org/rfc/rfc8899.html) describes how an endpoint can probe what gets through. rusnet doesn’t run those probes. The session code uses a fixed 1,200-byte budget for the bytes it hands to UDP.

The parameter called `mtu` in [Fragmenter](src/fragment.rs) is a limit on the bytes it returns, including its own header. If I put that result inside another packet, I have to account for the outer header first. I got very different answers for “how much fits?” depending on where I started counting.

### Fragment Packet Structure

The first thing I needed to decide was how to represent fragment packets over the network. If I cut a packet into nine pieces, how does the receiver know which packet they belong to? And what if the last piece gets there first?

Sequence numbers are useful for a bunch of things like acknowledgements, reliability and detecting out-of-order packets. In this case the sequence number identifies which packet a fragment belongs to. Every fragment of the same packet has the same sequence number.

![Sequence 42 has a four-byte sequence, one-byte fragment ID, one-byte count and a variable payload. Fragment zero carries 122 bytes and fragment eight carries 24.](docs/assets/fragment.svg)

The header takes six bytes. The first four hold the little-endian sequence number, the next byte is the fragment ID and the last is the fragment count. IDs start at zero. The count starts at one. A one-byte count gives me at most 255 fragments, with IDs 0 through 254. Even an empty payload produces one header.

I don’t need a length field for the last fragment. UDP preserves the datagram boundary. Once I’ve read the header, all the remaining bytes belong to this fragment. And since the header ends on a byte boundary, there are no spare bits to shift out of the way before copying the data.

### Sending Packet Fragments

I deliberately made the limit tiny in [the fragmentation example](examples/demo_ch3.rs). With 128 bytes per datagram and six bytes of header, I have 122 bytes left. Eight full fragments take care of 976 bytes. The last 24 bytes go into a ninth fragment. That’s 1,054 bytes of UDP payload to get 1,000 bytes of data across.

One consequence of this is that if any fragment of that packet is lost, the entire packet is lost unless something sends the missing piece again.

To calculate the probability of losing a packet, I found it easier to calculate the probability of *all* fragments being delivered successfully and subtract that from one. If losses are independent and each datagram has loss probability `p`, the chance of missing at least one of `n` fragments is `1 − (1 − p)ⁿ`.

For example, if we send a non-fragmented packet over the network with 1% packet loss, there’s a 1 in 100 chance the packet will be dropped. As the number of fragments increases, packet loss is amplified.

![With independent 1% loss, the chance of an incomplete packet grows from 1% for one fragment to 8.65% for nine, 63.40% for 100 and 89.04% for 220.](docs/assets/loss.svg)

This is a calculation for one attempt, with no retries or extra copies. Real losses can come in bursts. What struck me was that even under this simple model, a 100-fragment update is more likely to arrive incomplete than intact.

If the next snapshot is already on its way, I might be quite happy to forget the incomplete one. If a client is waiting for the initial state of the world before it can join, I have a different problem.

### Receiving Packet Fragments

Sending turned out to be the easy part. On receive, any fragment can be the first one I see. I might receive the same fragment twice, receive fragments in reverse order or get halfway through one packet before fragments from the next start arriving.

I worked through the failure cases before counting a fragment as received.

- A packet shorter than six bytes doesn’t have a complete header.
- A count of zero can’t describe a fragment. With a count of nine, ID nine is already out of range.
- A non-final fragment can’t be empty.
- Two fragments claiming to belong to the same sequence have to agree on the count. If the count changes during assembly, the partial entry is discarded.

The receiver doesn’t know the sender’s configured fragment size. It can check the structure without knowing whether the original data made sense. The enclosing session checks its own datagram length separately.

### Data Structure on Receiver Side

The first thing I needed was somewhere to store fragments before they were reassembled. [Reassembler](src/fragment.rs) keeps a hash map indexed by sequence number. The first fragment of a new packet tells me how many slots to allocate, even if it happens to be the last fragment.

Suppose fragment 8 of 9 arrives first. I put its 24 bytes in slot 8 and set the number received to one. Fragment 0 arrives and fills slot 0. A second copy of fragment 8 leaves the count at two. Counting arrivals instead of occupied slots would let me finish a packet with holes in it.

Each insertion gives one of three results. `Pending` means there are still empty slots. `Duplicate` means I already have that piece or recently completed the packet. `Complete` gives me the bytes joined in fragment ID order. The map entry goes away as soon as the packet is complete.

Removing it raised another question. What happens if the duplicate of the last fragment arrives *after* I’ve removed the entry? With a one-fragment payload I’d deliver the whole thing twice. The receiver remembers the last 1,024 completed sequence numbers for precisely this case. That history is finite, so it also matters when the sender reuses a sequence number.

An incomplete packet might never get another fragment. The caller can run `evict_stale` to clear entries whose last activity was more than the timeout ago. If the table fills up, a new sequence displaces the least recently active entry. Those limits bound how many partial packets I keep around.

The [fragment benchmark](benches/fragment.rs) splits a 16 KiB payload at a 1,200-byte limit and reassembles the 14 fragments in order. It took 719 ns to split and 1.12 µs to reassemble, including creating the receiver.

### Test Driven Development

`cargo run --example demo_ch3` sent nine fragments through [ChaosChannel](src/chaos.rs) with seed 7, no loss, a 25% chance of duplication and up to four ticks of delay. The channel delivered 11 packets. The receiver recognized two duplicates and returned the original 1,000 bytes intact.

I found that much more useful than testing with real sockets every time. I can repeat the same sequence of decisions by keeping the seed and the order of calls the same. A tick is just a number I supply. I can advance through a long timeout without waiting for a clock.

The [fragmentation tests](tests/chaos_fragmentation.rs) made me think about what each test could reasonably expect.

1. With duplication and reordering but no loss, every payload in the test should come back once.
2. With loss and no retries, some payloads may never come back. Every one that does come back must match the original.
3. If the effective datagram limit varies between 32 and 64 bytes, a 20-byte payload plus six bytes of header always fits. Full-sized fragments sometimes disappear even with random loss turned off.

I ran `cargo test --all-features` on the Mac. All 88 unit tests and 11 integration tests passed. The property tests exercise combinations of values and lengths, while the seeded channels let me follow a specific exchange. A failure in the latter is much easier to understand when I can see which fragment never arrived.

## Sending Large Blocks of Data

It’s common for a server to send a large block of data to the client on connect, for example the initial state of the game world for a late join.

Let’s assume this data is 256 KiB in size and the client needs to receive it before joining the game. The client is stuck behind a loading screen waiting for the data, so I’d like it to get across as quickly as possible.

In the [block example](examples/demo_ch4.rs) that’s 220 fragments. At 1% independent loss I have about an 11% chance of getting all 220 through on the first try. If I throw away every incomplete attempt and start over, I’d expect to send the whole block about 9.13 times on average.

What bothered me about this was how much data had already made it across. Even if the receiver is only missing a single fragment I’m about to send the other 219 again.

### Chunks and Slices

I found it useful to give the two pieces of this problem names. The large block of data is a chunk. The pieces small enough to send over the network are slices. In [the Rust code](src/block.rs) they’re called blocks and fragments.

The basic idea is that slices are sent over the network repeatedly until they all get through or the sender runs out of retries. The receiver tells the sender which slices it already has.

![A four-slice block loses slice one. The receiver reports slices zero, two and three so the sender can retry only slice one.](docs/assets/block.svg)

With only one chunk in flight this is easy to follow. There’s also a cost. After sending the last slice I have to wait for the final acknowledgement before I can start the next chunk. The block sender has a configurable window for this reason. The example uses one block at a time. A session allows eight in flight, each with its own sequence number and its own set of acknowledgements.

### Packet Structures

There are two sides to the chunk system, the sender and the receiver. The sender queues up the chunk and sends slices over the network. The receiver collects the slices and sends acknowledgements in the opposite direction. Either the client or the server can do both jobs.

| Packet | Type | Sequence | Next fields | Remaining bytes |
| --- | --- | --- | --- | --- |
| Block fragment | `0x01` | 4 bytes | 1-byte ID, 1-byte count | Slice data |
| Block acknowledgement | `0x02` | 4 bytes | 1-byte count | One bit per slice, rounded up to bytes |

The extra type byte makes a difference. I now have 1,200 − 1 − 6 = 1,193 bytes per full slice. Dividing 262,144 bytes by 1,193 leaves 219 full slices and one last slice of 877 bytes. A block with 220 slices needs 28 bytes of acknowledgement bits. With the six-byte header each ack is 34 bytes.

Ack is short for acknowledgement. An ack for slice 100 means the receiver is acknowledging that it has received slice 100. With IDs starting at zero that’s bit four of byte 12 of the bitfield. Both ends can locate it without walking over the first 100 slices.

Looking a bit deeper into the ack packet, at first glance it seems a bit redundant. Why are we sending acks for all slices in every packet?

Well, ack packets are sent over UDP so there’s no guarantee that all ack packets are going to get through. I don’t want to implement an ack system for acks. Since the worst case bitfield is just 255 bits rounded up to 32 bytes, I can send the entire state each time.

Suppose the first report says I have slices 0 and 2. The next says I have 0, 1 and 2. If the second report arrives before the first, replacing my copy with the older one would make slice 1 disappear again. Instead I only change a slice from unacknowledged to acknowledged. An old report can add information but it can’t take any away.

### Sender Implementation

That gave me two simple rules for the sender.

1. Keep sending slices that haven’t been acknowledged while there’s still a retry budget.
2. Don’t resend slices that have already been acknowledged.

`send_block` checks whether there’s room in the window, assigns a sequence number and builds the packets for the first send. It returns the packets to the caller and keeps a copy for later. For each slice it records whether it’s been acknowledged, when it was last sent and how many times it’s been retried.

When an acknowledgement comes in, `on_ack` looks up the block by sequence and checks the fragment count. Each newly set bit increments the acknowledged count once. When the count reaches the number of slices, the sender removes the block and returns its sequence number. Another copy of that ack can arrive later and do nothing.

On each tick, `poll_retransmits` skips acknowledged slices and those sent too recently. For the remaining slices it updates the last send time, increments the retry count and returns the packets to transmit. If a slice has exhausted its retries, the block appears in the failed list.

I’d been thinking about the retry interval as the time it takes for the slice to reach the other machine. The sender has to allow time for the answer to come back too. With three ticks of simulated delay in each direction a perfectly good exchange can take six ticks just in transit. The example waits eight ticks before retrying.

### Kicking it up a notch

I ran `cargo run --example demo_ch4` with seed 2026, 15% configured loss, 5% duplication and up to three ticks of delay. There’s a separate channel for acknowledgements with a different seed.

| What happened on the forward channel | Result |
| --- | ---: |
| Original fragments | 220 |
| Retransmissions | 35 |
| Total sends | 255 |
| Dropped sends | 35 |
| Receiver completed | Tick 27 |
| Bytes compared with the original | 262,144, all equal |

The program prints 13% because it uses integer division. The observed fraction was 35 / 255, about 13.73%. The configured 15% is a probability on each send. And while the dropped and retried counts happen to be equal here, a lost ack can also cause a retransmission.

The sender hands all 220 initial packets to the application at once. That makes the simulation fast. It tells me very little about how fast I can put those bytes onto a real link. Even without headers or loss, 262,144 bytes at a hypothetical 256,000 bits per second take 8.192 seconds.

I can think of pacing in terms of a byte budget. At that rate I earn 32,000 bytes per second. At 60 updates per second that’s about 533 bytes per update. I’d have to carry unused credit forward just to send a full slice. The retry timer alone doesn’t impose that budget or respond to congestion. The [congestion control guidance for UDP](https://www.rfc-editor.org/rfc/rfc8085.html#section-3.1) helped me see what’s missing from this simulation.

### Receiver Implementation

The block receiver reuses the fragment reassembler. After each accepted slice it looks up the occupied slots and builds an ack. When the last hole is filled I get a `Complete` event containing both the data and the final ack.

What if that last ack is lost? I’ve already given the data to the game and freed the partial block. The sender has no way of knowing that. It waits and sends the unacknowledged slice again.

The receiver remembers the sequence and count of the last 1,024 completed blocks. When it sees a late copy, it can construct another all-set ack without handing the block to the game a second time. That’s why the count is useful even after the bytes are gone.

There’s another edge case I hadn’t considered. If the receiver evicts a *partial* block, it forgets slices the sender may already have marked as delivered. Resending only the missing slices can’t reconstruct what was evicted. The receive window and timeout have to leave enough room for the transfer, or the application needs a way to restart it.

The demo stops when the receiver has the data. The [block tests](tests/chaos_block.rs) also exercise 30% loss and check that a lossless run needs no retries. The loopback benchmark below goes further and waits for confirmation at the sender. The [in-memory benchmark](benches/block.rs) takes about 220 µs with 10% simulated loss and stops at receiver completion. The simulated ticks don’t sleep, so that figure measures computation on the Mac.

## Reliable Ordered Messages

A common approach to reliability in games is to have two packet types, reliable ordered and unreliable. The basic idea is that the library resends reliable packets until they are received by the other side.

I could see why I’d want to skip an old position update. But suppose the first message creates a player and the second changes the player’s name. If I process them in the order they arrive I might be trying to rename a player that doesn’t exist yet.

With the block system I knew in advance how many slices I was waiting for. With messages I might be sending them for the entire game. There’s no final slice and I’d like the first message to be available as soon as it arrives.

The easiest way I could think of to do this was to include all unacknowledged messages in each packet sent. Each message has an ID that increments each time a message is sent. Each outgoing packet includes the start message ID followed by the data for a number of messages.

This is simple and easy to implement, but if a large burst of packet loss occurs while I’m sending messages I get a spike in packet size due to unacknowledged messages. I’m back to the problem that got me interested in fragmentation.

I could put an upper bound on the number of messages included per packet. But at a send rate of 60 packets per second and a round trip time of 100 ms there are six opportunities to send the same message before an answer comes back.

[The reliable endpoint](src/reliable.rs) makes a simpler trade-off. One non-empty message goes into one packet. A retry keeps the same sequence number and message, but the packet header can change. To see why that’s useful I had to look at the traffic going the other way.

### Packet Level Acks

Every time I send a message I have an opportunity to tell the other side which of *their* messages I’ve received. It takes ten bytes to put both pieces of information in the packet.

![A ten-byte header with type 03, sequence 7, ack 105, a 32-bit ack mask of 0x19 and the ack-valid flag set.](docs/assets/reliable-header.svg)

`sequence` is a number that increases with each new message sent. `ack` is the most recent data sequence received, where “most recent” means furthest ahead in sequence order. `ack_bits` is a bitfield encoding the set of earlier packets received.

I got the first bit wrong when I tried to work this out on paper. We’ve already spent two bytes saying we received packet 105. Bit zero is free to tell us about 104. Bit one tells us about 103. In general, bit `n` acknowledges `ack − 1 − n`, with the subtraction wrapping around at zero.

![With ack 105 and low bits 1, 0, 0, 1, 1, the receiver reports 105, 104, 101 and 100.](docs/assets/ack.svg)

The low five bits in the example add up to 1 + 8 + 16 = 25, or `0x19`. A packet can report receipt of up to 33 sequences, the explicit ack and the 32 preceding it. The sender can free 100, 101, 104 and 105 while keeping 102 and 103 around.

Why spend another byte on flags? Before either side has received anything, its ack number is zero. Zero also happens to be the sequence number of the very first message. Without the ack-valid flag, two peers sending at the same time could each believe their first message had arrived before the other had even seen it.

The bitfield adds redundancy to combat packet loss. If one ack gets lost, a later packet can carry much of the same information. How often an ack is repeated depends on what arrives and how often I send something back.

If I don’t receive an ack, the packet might have been lost. But it might also have arrived and the ack just didn’t get through. I can’t distinguish those cases by looking at the sender. I have to be able to receive the same message again without applying it twice.

### Sequence Buffers

To implement this ack system I need a data structure on the sender side to track whether a packet has been acknowledged. On the receiver side I need somewhere to keep messages that have arrived out of order.

What I wanted was constant time insertion and lookup by sequence number, even when packets arrive out of order. I thought of a hash table. But there’s a much simpler way for a bounded set of consecutive numbers.

The trick here is a rolling buffer indexed by sequence number. Divide the sequence number by the buffer size and use the remainder as the index. For a buffer size of 1,024, sequences 7, 1,031 and 2,055 all land in slot 7.

That last part sounded like a bug to me. How do I know which of those three messages I found? Each occupied slot stores the full sequence number alongside its data. Looking up an entry takes two steps. Find the slot and check the number. An empty slot is `None`.

The sender has 4,096 slots. If a slot is still occupied when I come around again, `send` returns `SendBufferFull`. There’s also a list of live sequence numbers in send order. That way checking what’s due for a retry involves walking the outstanding messages even when most of the 4,096 slots are empty.

The receiver has 1,024 slots for pending messages. If I’m waiting for 7, I can hold 8 through 1,030 ahead of it. A message 1,024 places ahead would land on top of the slot I’m about to need. The receiver only buffers messages strictly less than a ring length ahead.

Then there’s the sequence number itself. A 16-bit number wraps at 65,536. At 60 new messages a second that’s about 18 minutes and 12 seconds. In a long game I’m going to see zero again. If the last number was 65,535, zero is one step ahead. An ordinary greater-than comparison gives me the wrong answer.

The [wrap tests](src/reliable.rs) include both directions across zero and the halfway point. The idea is to compare numbers within a limited distance of one another. With a whole turn of the counter between them, the numbers alone couldn’t distinguish an old packet from a new one.

### Ack Algorithm

I found it easier to follow the algorithm by keeping two sets of numbers on paper. What have I sent that the other side hasn’t acknowledged? What have I received that I need to tell the other side about?

On packet send I go through the following steps.

1. Take the next send sequence and check that its slot is available.
2. Fill the packet header with the sequence, the latest received sequence, the bitfield and the flag indicating whether the ack is valid.
3. Keep the message, its send time and a retry count in the send buffer.
4. Advance the send sequence and pass the packet to the caller for transmission.

On packet receive the direction of the information changes halfway through the header.

1. Read the header and check the packet type and minimum length.
2. If the ack is valid, remove the acknowledged entries from the local send buffer.
3. For a non-empty payload, update the record of sequences received from the peer.
4. Deliver any messages that are now in order and hold on to messages that arrived early within the receive window.

The part I had to work through a few times was moving the bitfield. Suppose the latest sequence is 100 and 103 arrives. I shift the old bits left by three places. The old explicit ack, 100, is now three behind, so I set bit two. Bits zero and one are clear because I haven’t seen 102 or 101 yet.

If 101 turns up late I set bit one. The most recent sequence stays at 103. If 103 arrives again I already have it. For a forward jump of exactly 32 the old explicit ack just fits in bit 31. Any further and all of the old history falls off the end.

Both sides run the same logic, maintaining their own sequence number for sent messages and tracking the most recent received sequence number from the other side. If I have no data to send, `make_ack` builds a header with an empty payload. It doesn’t consume a new sequence number. Otherwise I’d have to acknowledge the acknowledgement.

### Message Objects

I started out thinking of a message as an object that knows how to serialize itself. It could be a request to join, an update to a name or an event in the game. To the reliable endpoint it’s just a non-empty sequence of bytes.

One useful trick with more complicated messages is to measure how many bits would be written before actually writing them. A measuring stream could follow the same decisions as the writer, incrementing a count instead of touching a buffer. That would help if I were trying to fit several variable length messages into a packet.

In this implementation I already have the encoded bytes by the time I queue the message. I can check the length directly. The endpoint keeps an owned copy so the application can reuse its original buffer as soon as the call returns. I pay for that copy even when the first packet gets through.

There’s a reason to keep the message separate from the packet. Imagine I send sequence 7 and then receive three messages while I’m waiting for its ack. If I resend the exact same packet I miss the opportunity to tell the other side about those three messages. `poll_resends` rebuilds the header with the latest ack information. The [bidirectional tests](tests/chaos_reliable.rs) check that a retry can carry fresh acknowledgements.

### Reliable Ordered Message Algorithm

Working through the whole exchange made me realize that I had three different limits. I can store 4,096 outstanding messages, buffer 1,024 positions on receive and describe just 32 previous sequences in an ack. Which number tells me when to stop sending?

Suppose message 0 gets lost. Messages 1 through 32 arrive. Ack 32 can still say something about 0 in bit 31. If I let 33 through, the oldest number I can report is now 1. A late copy of 0 could unblock delivery of every message and the sender could still be waiting for an ack it can never get.

The number of outstanding messages alone doesn’t tell me this. Everything except 0 might already have been acknowledged.

I finally understood why the [send loop](benches/reliable.rs) checks `within_ack_horizon` before taking the next message off the queue.

1. Before sending a new message, check how far its sequence is from every outstanding sequence. A distance of 32 still fits.
2. When there isn’t room, leave the new message queued. Keep processing incoming acks and retrying overdue messages.
3. On receipt, record the sequence even if an earlier message is missing. If the message is ahead of the next expected ID and fits in the receive buffer, store it.
4. When the next expected message arrives, deliver it and advance the expected ID. Keep taking consecutive entries out of the buffer until the first gap.
5. On acknowledgement remove the corresponding stored message. The newly available space can be used on the next send.

`ReliableEndpoint::send` checks storage capacity. The caller of the standalone endpoint is responsible for the horizon check. The session’s `tick` does that check for queued messages.

The retry budget matters too. With a finite budget, `poll_resends` can report a failed sequence. Giving up on message 0 at the sender doesn’t tell the receiver to skip it. If the application still needs an ordered conversation it has to deal with the gap, for example by starting a fresh session with a known state.

## The End Result

I could see the difference between *received* and *delivered* with just two messages. I ran `cargo run --example demo_ch5`. The [example](examples/demo_ch5.rs) hands the receiver the second packet first.

![Sequence one is buffered. When zero arrives, first and second are delivered in order. One ack covers both.](docs/assets/reorder.svg)

The first call to `on_packet` returned zero messages. The next call returned two, `first` followed by `second`. One ack went back and the sender reported zero outstanding messages.

I’d expected one call to read one message. That’s why the return value is a collection. A single packet can fill the hole that was holding up an entire queue.

The [reliability benchmark](benches/reliable.rs) sends 1,000 messages through two simulated channels. It offers at most one new message per tick, checks the ack window, allows up to four ticks of delay and configures a 5% chance of duplication. The receiver gets opportunities to send a separate ack every 16 ticks. The run finishes when all 1,000 have been delivered and nothing is outstanding.

On the Mac that took 265 µs with no loss and 306 µs with 10% loss. Those figures include running the simulated channels. There are still no sockets involved.

## Client Server Connection

Coming from a web background, I wondered why games go to such effort to build a client/server connection on top of UDP when for many applications TCP is good enough.

The reason that finally made sense to me was time critical data. I’d just spent all this effort making sure the second message couldn’t get past the first. What if the second message contains everything I need to know about the current position of the player?

Consider a game server broadcasting the state of the world to clients ten times per second. Each client advances time forward and wants to display the most recent state it receives from the server.

![An ordered stream waits for the missing update at 10.0. Independent snapshots can show 10.1 and 10.2 while the earlier update is missing.](docs/assets/snapshots.svg)

If the bytes containing state for time 10.0 are lost, [TCP](https://www.rfc-editor.org/rfc/rfc9293.html#section-2.2) has to fill that gap before the application can read the following bytes for 10.1 and 10.2, even though they may already have arrived. This is known as head-of-line blocking.

Worse still, by the time the missing data arrives it may be far too late for the client to do anything useful with it. The client has already advanced past 10.0 and wants to display something around 10.3 or 10.4.

So why resend dropped packets at all? For independent snapshots I’d like to skip over the missing one and access the most recent data. For the player creation and name change I’d still like to wait.

UDP gives me individual datagrams. I get to decide what to do with a gap. If I send every snapshot through the reliable ordered queue I’ve recreated the wait myself. The standalone packet and fragmentation code can be used for disposable updates. The session API here carries reliable messages and blocks. It doesn’t expose a separate unreliable snapshot channel.

But using UDP comes at a cost. UDP doesn’t provide any concept of a connection between two players. Even after I call `connect` on a UDP socket, the other end has yet to hear from me.

## Client/Server Abstraction

The goal is to create an abstraction on top of a UDP socket where the server presents a number of virtual slots for clients to connect to. When a client requests a connection it needs one of those slots. When the client leaves the slot becomes available again.

I pictured an array of players numbered from zero. In [connection.rs](src/connection.rs) the server actually keeps two maps keyed by the source socket address, one for pending challenges and one for connected sessions. The address includes the port, so two clients behind the same router can have the same public IP address and still be distinct.

The [loopback example](examples/demo_ch6.rs) gives the server a capacity of four. With three connected clients and one pending challenge, there’s no room for another address. A new request is silently ignored. The client can’t tell from the silence whether the server is full or its request got lost.

Once a client is connected, packets are exchanged in both directions. The application owns the sockets and the clock. I found it useful to follow one trip around the loop.

1. Call `client.tick` and `server.tick` with the current tick. Send the datagrams they return. The server also tells me which address each one goes to.
2. Read the server socket until it would block. Pass the actual source address and just the bytes received to `server.receive`.
3. Send the reply packets and handle the messages or completed blocks in the returned events.
4. Read replies from the connected client socket, pass them to `client.receive` and send any packets it produces.

I’d missed that both `tick` and `receive` can generate packets. A request can cause an immediate challenge even when the next scheduled send is a long way off. Conversely, if I only call the protocol when a packet arrives, a lost packet can leave both ends waiting forever. The timer is what makes retries and timeouts work.

### Simple Connection Protocol

First up is the client state machine. The client is in one of four states.

| State | What happens next |
| --- | --- |
| `Disconnected` | An explicit call to `connect` starts an attempt. |
| `Connecting` | The client sends a request, answers a challenge and waits for confirmation. |
| `Connected` | The client can send queued data and exchange heartbeats. |
| `Timeout` | The next tick starts another attempt with a fresh nonce. |

Initially the client starts disconnected. When it connects to a server it transitions to the connecting state. The first tick produces a connection request.

Since connection request packets are sent over UDP, they may be lost, received out of order or in duplicate. I can keep sending the packet appropriate to the current state until I get a response or the attempt times out. On both client and server I can ignore packets that don’t correspond to what I’m expecting.

The example uses a keepalive interval of ten ticks and a timeout of 60. If there’s nothing else to send for the interval, the session can send a heartbeat. If no qualifying packet arrives for the timeout, the session expires. The keepalive interval has to be positive and shorter than the timeout.

I initially read 60 ticks as one second. That only follows if I drive the loop at 60 ticks per second. The demo sleeps for about a millisecond between iterations. The tests can advance the same 60 ticks without sleeping at all.

### Naive Protocol is Naive

My first idea was that if I had a free slot I could accept the connection immediately and reply to the address on the request. If the response got lost I could just send it again when the client retried.

That left me with a few questions I couldn’t answer.

- How do I know the person who sent the request can receive packets at that address?
- If an old connection disappears and the same address is used again, how do I distinguish the old packets from the new ones?
- What happens if one player shuts down cleanly while the other is still waiting for a timeout?
- If anyone who can read the traffic can also see the session identifiers, what does checking those identifiers actually prove?

I’d been treating “I got a packet from this address”, “someone can receive packets there” and “I know which player this is” as the same thing. They’re three different claims.

### Improving The Connection Protocol

Instead of accepting a connection immediately on request, the server sends back a challenge. It only completes the connection when the client replies with information from that challenge.

![A client sends a request with nonce N. The server adds token T. The client echoes both in a proof, receives a heartbeat, then exchanges data and an ack.](docs/assets/connect.svg)

The client nonce is a random 64-bit integer chosen each time the client starts a new attempt. The first request carries that nonce and a zero token. The server picks a random 64-bit token, stores the pair with the pending address and sends both numbers back.

If a second request arrives from the same address with the same nonce, the server can repeat the pending challenge. If the nonce changes while the attempt is pending, it generates a new token and restarts the timer. A request from an address with an active session doesn’t replace that session.

The client echoes the pair in a proof. The server checks that it matches an unexpired pending entry for the source address. Only then does the server create a connection. It sends a heartbeat to tell the client it succeeded.

This was the part of the handshake that seemed redundant to me. The server already considers the client connected. Why send another packet? Because the client doesn’t know whether its proof arrived. If the first heartbeat gets lost, the client can send the proof again. An already connected server recognizes that proof and replies with another heartbeat.

The pair of numbers identifies one lifetime of the connection, called an epoch in the code. Every session packet starts with a one-byte kind, the eight-byte nonce and the eight-byte token. A control packet is exactly 17 bytes. A data packet has a body as well.

![The 17-byte session header leaves 1,183 bytes. A reliable header leaves 1,173 message bytes and a block header leaves 1,176 bytes of slice data.](docs/assets/session.svg)

Now I can go back to the original question about packet size. A reliable message has 1,200 − 17 − 10 = 1,173 bytes available. The packed 960-byte snapshot would take 987 bytes with both headers. The byte writer’s 2,112 bytes won’t fit and `queue` returns `Size`. The outbox also has a limit of 4,096 messages. It can fill while the client is still connecting.

For a block I have 1,176 bytes per slice inside the session. The same 256 KiB that took 220 standalone fragments takes 223 here. The largest block that fits in one session transfer is 255 × 1,176 = 299,880 bytes.

A clean disconnect sends a burst of ten `BYE` packets with kind `0x14` and the current pair of identifiers. The first matching one is enough to close the session. If all of them disappear, the other end can still time out. An explicit client disconnect also clears its queue.

A timeout is different. The client keeps the outbox, clears its old sequence bookkeeping and tries again. The [connection test](tests/chaos_connection.rs) cuts the link from tick 500 through 799. It queues messages during the outage, checks that the client times out and watches the messages arrive after the link comes back.

![During a simulated outage from tick 500 through 799 the client first times out at 555 and reconnects at 810.](docs/assets/reconnect.svg)

I ran `cargo test --all-features --test chaos_connection -- --nocapture` to see the state changes. The test uses a 61-tick timeout. The link came back at tick 800 and I still saw another timeout at 803. The attempt that began at 742 had run out of time. The next one started at 804 and connected at 810. All six messages arrived in submission order.

What if the server processed a message just before the link went down and only its ack was lost? On reconnect the client can send that message again with a new sequence. Ordered delivery is scoped to one session. For something like awarding a player an item I’d need an application ID that survives reconnects and a record of which awards had already been applied.

The challenge checks return reachability. Both identifiers travel in clear text. A request and its challenge are the same size, but pending requests still consume capacity. The handshake doesn’t authenticate a player, encrypt the traffic or protect a packet against modification. I treat the raw UDP example as a way to study the protocol on loopback.

I wanted to see what happened if I kept the message format and changed the transport. The [Quinn example](examples/quic_datagram.rs) runs with `cargo run --features quic --example quic_datagram`. It generates a certificate for localhost, explicitly trusts it on the client and sends a reliable rusnet packet inside a [QUIC DATAGRAM](https://www.rfc-editor.org/rfc/rfc9221.html). [QUIC uses TLS](https://www.rfc-editor.org/rfc/rfc9001.html) to protect the connection. DATAGRAM frames themselves aren’t retransmitted by QUIC, so I can still see the rusnet ack go back.

I ran `cargo bench --all-features --bench quic_bakeoff` on the same Mac. These are median elapsed times over 11 trials per transport. The [benchmark](benches/quic_bakeoff.rs) alternates which transport runs first.

| Loopback workload | Raw UDP | QUIC DATAGRAM |
| --- | ---: | ---: |
| Cold connection to first application byte | 0.076 ms | 1.302 ms |
| 1,000 individually acknowledged 8-byte messages | 15.607 ms | 43.826 ms |
| 256 KiB block with 10% seeded loss | 3.655 ms | 11.084 ms |

The cold measurement starts after endpoint construction. On raw UDP it includes the rusnet challenge and the first queued byte. On QUIC it includes establishing the protected connection and sending the first byte in a datagram. The two handshakes do different work.

For the other two rows both transports carry the same standalone rusnet packets. Each message waits for its own ack before the next goes out. The block uses a 1,100-byte datagram budget and seed 42. The benchmark discards some data packets and acks in the application before sending them. It waits for both intact delivery and an empty sender window. That measures rusnet’s retries on loopback. It doesn’t simulate the way QUIC responds to congestion on an Internet path.

I also ran the [session benchmark](benches/connection.rs) without sockets. Creating both sides and completing the four one-way handshake steps took 8.62 µs. With the handshake outside the timed loop, queuing and delivering 1,000 four-byte messages took 221 µs. That loop can send several messages per tick, which helped explain why it looked so different from the one-at-a-time socket test.

To repeat the measurements I used `cargo bench --all-features --bench NAME`, replacing `NAME` with `packets`, `serialize`, `fragment`, `block`, `reliable`, `connection` or `quic_bakeoff`.

I started out wondering how many bytes it took to tell another player where I was. The part I kept coming back to was the second packet arriving first. For a name change I want the receiver to hang on to it. For a position I might want to show it straight away. For a piece of the world I want to keep it and ask for whatever’s missing. The bytes can go through the same socket. It took me building both ends to see why I’d want three different answers.

I adapted the explanations and examples from Glenn Fiedler’s [Gaffer On Games](https://gafferongames.com/post/reading_and_writing_packets/), following the progression from bitpacking to [reliable messages](https://gafferongames.com/post/reliable_ordered_messages/) and [client/server connections](https://gafferongames.com/post/client_server_connection/). The Rust implementation and measurements here are specific to rusnet.

## License

MIT OR Apache-2.0
