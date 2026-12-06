//! Addresses the tests start a server on later, or that stay unanswered.

use std::net::{Ipv4Addr, SocketAddr, TcpListener};

/// An address nothing listens on yet, for a server a test starts later (or
/// never, to stay offline). A port freed on 127.0.0.1 can be handed to
/// another test's server bound to `127.0.0.1:0` meanwhile (nextest runs
/// tests at once): an "offline" engine then reached that server, and its
/// writes landed in the other test's count. On Linux every `127.x.y.z`
/// is this machine, so the address is on a loopback IP of its own, which no
/// `127.0.0.1` server can take; elsewhere (macOS answers only 127.0.0.1)
/// it is 127.0.0.1 as before.
pub fn free_addr() -> SocketAddr {
    let ip = if cfg!(target_os = "linux") {
        let mut b = [0u8; 3];
        getrandom::fill(&mut b).expect("OS random number generator");
        // Never 127.0.0.x.
        Ipv4Addr::new(127, b[0].max(1), b[1], b[2].max(1))
    } else {
        Ipv4Addr::LOCALHOST
    };
    TcpListener::bind((ip, 0)).unwrap().local_addr().unwrap()
}
