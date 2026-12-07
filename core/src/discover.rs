//! Finding a paired device again after its address changed: a UDP broadcast "who has this key?" on the Link port, and
//! the owner answers. It proves nothing by itself; the handshake that follows checks the key.

use std::{
    io,
    net::{SocketAddr, UdpSocket},
    thread,
    time::Duration,
};

use crate::hex;

/// TCP for sessions and UDP for discovery.
pub const PORT: u16 = 47470;

const ASK: &str = "MLK? ";
const HERE: &str = "MLK! ";

/// Answers questions about `key` for as long as the process runs.
pub fn answer(key: [u8; 32], port: u16) -> io::Result<()> {
    let socket = UdpSocket::bind(("0.0.0.0", port))?;
    thread::spawn(move || {
        let mut buf = [0; 128];
        let question = format!("{ASK}{}", hex::encode(&key));
        while let Ok((n, from)) = socket.recv_from(&mut buf) {
            if &buf[..n] == question.as_bytes() {
                let _ = socket.send_to(format!("{HERE}{port}").as_bytes(), from);
            }
        }
    });
    Ok(())
}

/// Broadcasts for the owner of `key`; its session address, if it answers within a second and a half.
pub fn find(key: [u8; 32], port: u16) -> Option<SocketAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.set_broadcast(true).ok()?;
    socket.set_read_timeout(Some(Duration::from_millis(1500))).ok()?;
    socket.send_to(format!("{ASK}{}", hex::encode(&key)).as_bytes(), ("255.255.255.255", port)).ok()?;
    let mut buf = [0; 128];
    let (n, mut from) = socket.recv_from(&mut buf).ok()?;
    from.set_port(std::str::from_utf8(&buf[..n]).ok()?.strip_prefix(HERE)?.parse().ok()?);
    Some(from)
}
