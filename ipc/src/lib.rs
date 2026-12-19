//! Linux v1 packet transport. See docs/ipc.md for the wire format.
mod audit;
mod buffer;
mod contract;
mod socket;

pub use audit::{
    AuditCommand, AuditInfo, AuditList, MAX_AUDITS, MAX_CONTROL_LINE, MAX_PROMPT_BYTES,
};
pub use buffer::{Buffer, MAX_RESULTS_BYTES, Role, image};
pub use contract::{matches_response, response, valid_session_id};
pub use socket::{Listener, MAX_PACKET, Packet, Socket};

use std::io;

/// Limit per axis for the original-resolution lossless WebP, not for IPC frames.
pub const MAX_WEBP_DIMENSION: u32 = 16_384;

fn invalid(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

pub fn monotonic_ns() -> u64 {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}
