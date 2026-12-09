//! rusnet — a game network protocol in Rust.
//!
//! Built chapter by chapter:
//! 1. Reading and writing packets (byte-level cursor with typed errors)
//! 2. Serialization strategies (bit-packer + pluggable serializers)
//! 3. Packet fragmentation and reassembly
//! 4. Sending large blocks of data
//! 5. Reliable ordered messages
//! 6. Client/server connections
#![forbid(unsafe_code)]

/// Crate version, mirrors `Cargo.toml`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub mod bits;
pub mod block;
pub mod chaos;
pub mod connection;
pub mod fragment;
pub mod packet;
pub mod reliable;
pub mod serialize;
