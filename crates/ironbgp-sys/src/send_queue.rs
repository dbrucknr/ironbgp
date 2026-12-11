//! How much of what was written to a TCP socket the peer has not yet
//! acknowledged.
//!
//! Linux answers `ioctl(fd, SIOCOUTQ)` (the same request number as
//! `TIOCOUTQ`) for a TCP socket with `write_seq - snd_una`: every byte the
//! application has written that the peer's TCP has not acknowledged, whether
//! it was transmitted or is still waiting in the send queue (`tcp_ioctl`,
//! `net/ipv4/tcp.c`, since Linux 2.2). A zero-window probe carries no new
//! data, so its acknowledgement does not move `snd_una`: behind a closed
//! window this count only grows. `SIOCOUTQNSD` (the unsent part alone) is not
//! what is wanted here; acknowledged is.
//!
//! In `SYN_SENT` and `SYN_RECV` Linux reports 0, and a listening socket is
//! `EINVAL`. Like the rest of this crate, the function only reports; what
//! the number means for a session is the caller's policy.
//!
//! Other systems are not wired up. macOS has `SO_NWRITE` (`so_snd.sb_cc`,
//! which for TCP holds data until it is acknowledged), but nothing here has
//! been run on macOS, so the build reports it as unsupported rather than
//! guess.

use std::io;
use std::os::fd::BorrowedFd;

/// Whether [`unacknowledged_bytes`] can answer on this build: Linux only.
pub const UNACKNOWLEDGED_BYTES_SUPPORTED: bool = cfg!(target_os = "linux");

/// The bytes written to the TCP socket `socket` that its peer has not
/// acknowledged yet (`SIOCOUTQ`).
///
/// # Errors
///
/// [`io::ErrorKind::Unsupported`] on a build other than Linux; otherwise the
/// `ioctl` error, for example `EINVAL` for a listening socket.
pub fn unacknowledged_bytes(socket: BorrowedFd<'_>) -> io::Result<usize> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = socket;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the unacknowledged byte count of a socket (SIOCOUTQ) is only read on Linux",
        ))
    }

    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        // `tcp_ioctl` stores the count in a kernel `int`, which
        // `sock_ioctl_out` copies to the pointer: four bytes. `value` must be
        // at least that large.
        const _: () = assert!(std::mem::size_of::<libc::c_int>() == 4);
        let mut value: libc::c_int = 0;
        // SAFETY: `socket` is a live descriptor for the duration of the
        // borrow, and SIOCOUTQ writes exactly one `int` (4 bytes, asserted
        // above) through the pointer, which points at `value`, a writable
        // `c_int`.
        let ret = unsafe { libc::ioctl(socket.as_raw_fd(), libc::TIOCOUTQ, &raw mut value) };
        if ret != 0 {
            return Err(io::Error::last_os_error());
        }
        usize::try_from(value).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("SIOCOUTQ reported {value} unacknowledged bytes"),
            )
        })
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::os::fd::AsFd;
    use std::time::{Duration, Instant};

    use super::*;

    /// Wait until `f` holds, for at most 5 s.
    fn eventually(mut f: impl FnMut() -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        false
    }

    /// Written bytes count until the peer's TCP acknowledges them, which it
    /// does when they reach its receive buffer, read or not.
    #[test]
    fn counts_written_bytes_until_the_peer_acknowledges_them() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut sender = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut receiver, _) = listener.accept().unwrap();
        assert_eq!(unacknowledged_bytes(sender.as_fd()).unwrap(), 0);

        sender.write_all(&[0xff; 19]).unwrap();
        // Loopback acknowledges within microseconds; the receiver has not
        // read anything.
        assert!(eventually(
            || unacknowledged_bytes(sender.as_fd()).unwrap() == 0
        ));
        let mut buf = [0u8; 19];
        receiver.read_exact(&mut buf).unwrap();
    }

    /// Behind a closed window the count is everything the peer's TCP has not
    /// taken: zero-window probes do not acknowledge new data.
    #[test]
    fn grows_behind_a_closed_window() {
        let socket =
            socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        socket.set_recv_buffer_size(1).unwrap();
        socket
            .bind(
                &"127.0.0.1:0"
                    .parse::<std::net::SocketAddr>()
                    .unwrap()
                    .into(),
            )
            .unwrap();
        socket.listen(1).unwrap();
        let listener: TcpListener = socket.into();
        let mut sender = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_receiver, _) = listener.accept().unwrap();
        sender.set_nonblocking(true).unwrap();

        // Write until the local socket refuses; the peer never reads.
        let mut written = 0usize;
        let chunk = [0u8; 1024];
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            match sender.write(&chunk) {
                Ok(n) => written += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("{e}"),
            }
        }
        // Whatever the peer took is acknowledged within a round trip. The
        // rest, nearly all of it with a receive buffer this small, is not.
        // (The peer's kernel can still take a few more bytes as it compacts
        // its receive queue, so the count is not exactly constant.)
        assert!(eventually(|| written
            - unacknowledged_bytes(sender.as_fd()).unwrap()
            > 0));
        let outstanding = unacknowledged_bytes(sender.as_fd()).unwrap();
        assert!(outstanding < written, "{outstanding} of {written}");
        assert!(
            written - outstanding < 64 * 1024,
            "the peer took {} of {written}",
            written - outstanding
        );
    }

    /// A listening socket has no send queue.
    #[test]
    fn a_listening_socket_is_an_error() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        assert!(unacknowledged_bytes(listener.as_fd()).is_err());
    }
}
