//! A port for a server that a test starts on a fixed address.

use std::{
    net::{Ipv4Addr, TcpListener},
    sync::atomic::{AtomicU16, Ordering},
};

/// Below the ports that Windows (from 49152) and Linux (from 32768) hand out by themselves: a port that the system
/// chose and that a test let go can belong to a mock server or to the next test before the server listens on it.
const FIRST: u16 = 20_000;
const COUNT: u16 = 12_000;

/// Never returns the same port twice in one process. Test programs that run side by side start at different places.
pub fn free_port() -> u16 {
    static TRIED: AtomicU16 = AtomicU16::new(0);
    let start = (std::process::id().wrapping_mul(97) % u32::from(COUNT)) as u16;
    (0..COUNT)
        .map(|_| FIRST + (start + TRIED.fetch_add(1, Ordering::Relaxed)) % COUNT)
        .find(|port| TcpListener::bind((Ipv4Addr::LOCALHOST, *port)).is_ok())
        .expect("a free port")
}
