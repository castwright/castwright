//! Request reading and closing for the loopback HTTP fakes in these tests.
//!
//! A fake must read the whole request, body included, before it answers and closes. Closing a
//! socket with unread bytes in it makes Windows send a reset, which the client sees as error
//! 10054 or a cut-short answer (#524).

use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::time::Duration;

/// Reads one request: the head up to the blank line, then `Content-Length` bytes of body.
/// Returns the head and the body.
pub fn read_request(c: &mut TcpStream) -> (String, String) {
    let mut req = Vec::new();
    let mut buf = [0u8; 4096];
    let end = loop {
        if let Some(i) = req.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        match c.read(&mut buf) {
            Ok(0) | Err(_) => break req.len(),
            Ok(n) => req.extend_from_slice(&buf[..n]),
        }
    };
    let head = String::from_utf8_lossy(&req[..end]).to_string();
    let length: usize = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse().ok())?
        })
        .unwrap_or(0);
    while req.len() < end + length {
        match c.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => req.extend_from_slice(&buf[..n]),
        }
    }
    let body = String::from_utf8_lossy(&req[end..]).to_string();
    (head, body)
}

/// Writes the whole answer, then closes our side cleanly so the client reads all of it
/// before the socket goes.
pub fn respond(c: &mut TcpStream, answer: &str) {
    let _ = c.write_all(answer.as_bytes());
    let _ = c.flush();
    let _ = c.shutdown(Shutdown::Write);
    let _ = c.set_read_timeout(Some(Duration::from_secs(1)));
    let _ = c.read(&mut [0u8; 512]);
}
