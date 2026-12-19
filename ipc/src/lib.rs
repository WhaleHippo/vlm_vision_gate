//! Linux v1 packet transport. See docs/ipc.md for the wire format.
mod buffer;
mod contract;
mod socket;

pub use buffer::{Buffer, Role, image};
pub use contract::{matches_response, response};
pub use socket::{Listener, MAX_PACKET, Packet, Socket};

use std::io;

fn invalid(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

pub fn monotonic_ns() -> u64 {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}
