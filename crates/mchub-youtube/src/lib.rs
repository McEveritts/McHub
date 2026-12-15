//! Self-contained native Rust YouTube InnerTube client, egress validator,
//! DASH/HLS manifest synthesizer, RSS parser, and isolated QuickJS-ng EJS solver.

#![forbid(unsafe_code)]

pub const CRATE_VERSION: &str = env!("CARGO_PKG_VERSION");
