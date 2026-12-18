//! Bidirectional byte copying between a TCP and a Unix stream socket.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::unix::net::UnixStream;
use std::thread;

pub trait Stream: Read + Write + Send + Sized + 'static {
    fn dup(&self) -> io::Result<Self>;
    fn close_write(&self);
}

impl Stream for TcpStream {
    fn dup(&self) -> io::Result<Self> {
        self.try_clone()
    }
    fn close_write(&self) {
        let _ = self.shutdown(Shutdown::Write);
    }
}

impl Stream for UnixStream {
    fn dup(&self) -> io::Result<Self> {
        self.try_clone()
    }
    fn close_write(&self) {
        let _ = self.shutdown(Shutdown::Write);
    }
}

/// Copy both ways until each side has closed, passing half-closes on.
pub fn splice<A: Stream, B: Stream>(a: A, b: B) {
    let (Ok(a2), Ok(b2)) = (a.dup(), b.dup()) else {
        return;
    };
    let up = thread::spawn(move || {
        let (mut a, mut b2) = (a, b2);
        let _ = io::copy(&mut a, &mut b2);
        b2.close_write();
    });
    let (mut b, mut a2) = (b, a2);
    let _ = io::copy(&mut b, &mut a2);
    a2.close_write();
    let _ = up.join();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn splices_both_ways() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let (unix_ours, unix_far) = UnixStream::pair().unwrap();
        thread::spawn(move || splice(l.accept().unwrap().0, unix_far));

        let mut tcp = TcpStream::connect(addr).unwrap();
        tcp.write_all(b"ping").unwrap();
        tcp.shutdown(Shutdown::Write).unwrap();
        let mut unix = unix_ours;
        let mut got = String::new();
        unix.read_to_string(&mut got).unwrap();
        assert_eq!(got, "ping");
        unix.write_all(b"pong").unwrap();
        unix.shutdown(Shutdown::Write).unwrap();
        got.clear();
        tcp.read_to_string(&mut got).unwrap();
        assert_eq!(got, "pong");
    }
}
