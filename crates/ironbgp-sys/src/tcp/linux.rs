//! Linux `setsockopt(TCP_MD5SIG)`.

use std::io;
use std::mem::{self, offset_of};
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, BorrowedFd};

// The kernel's `struct tcp_md5sig`, generated from the UAPI headers (the libc
// crate does not have it). `include/uapi/linux/tcp.h`:
//
//     struct tcp_md5sig {
//             struct __kernel_sockaddr_storage tcpm_addr;  /* address associated */
//             __u8    tcpm_flags;                          /* extension flags */
//             __u8    tcpm_prefixlen;                      /* address prefix */
//             __u16   tcpm_keylen;                         /* key length */
//             int     tcpm_ifindex;                        /* device index for scope */
//             __u8    tcpm_key[TCP_MD5SIG_MAXKEYLEN];      /* key (binary) */
//     };
use linux_raw_sys::net::tcp_md5sig;

use super::TCP_MD5SIG_MAXKEYLEN;

// The offsets that header gives, with `_K_SS_MAXSIZE` = 128
// (`include/uapi/linux/socket.h`). The kernel refuses a shorter argument
// (`if (optlen < sizeof(cmd)) return -EINVAL;`) and reads the fields at these
// offsets, so a binding that disagrees must not build.
const _: () = {
    assert!(mem::size_of::<tcp_md5sig>() == 216);
    assert!(offset_of!(tcp_md5sig, tcpm_addr) == 0);
    assert!(offset_of!(tcp_md5sig, tcpm_flags) == 128);
    assert!(offset_of!(tcp_md5sig, tcpm_prefixlen) == 129);
    assert!(offset_of!(tcp_md5sig, tcpm_keylen) == 130);
    assert!(offset_of!(tcp_md5sig, tcpm_ifindex) == 132);
    assert!(offset_of!(tcp_md5sig, tcpm_key) == 136);
    assert!(mem::size_of::<tcp_md5sig>() == MD5SIG_OPTLEN as usize);
    // `md5sig_v4` copies a `sockaddr_in` into the start of `tcpm_addr`.
    assert!(mem::size_of::<libc::sockaddr_in>() <= offset_of!(tcp_md5sig, tcpm_flags));
};

/// The option length passed with `TCP_MD5SIG`: the size of the struct, which
/// the assertions above hold to the header's 216 bytes.
const MD5SIG_OPTLEN: libc::socklen_t = 216;

/// The `TCP_MD5SIG` argument that sets `key` for `peer`, or deletes the
/// peer's key if `key` is empty.
fn md5sig_v4(peer: Ipv4Addr, key: &[u8]) -> tcp_md5sig {
    assert!(
        key.len() <= TCP_MD5SIG_MAXKEYLEN,
        "TcpMd5Key guarantees at most {TCP_MD5SIG_MAXKEYLEN} bytes"
    );

    // SAFETY: tcp_md5sig is a C struct of integers, byte arrays and a socket
    // address storage, for which all-zero bytes are a valid value. It has no
    // padding (checked above: the fields are contiguous and fill it).
    let mut sig: tcp_md5sig = unsafe { mem::zeroed() };

    // AF_INET is 2 and always fits in sa_family_t (u16).
    #[allow(clippy::cast_possible_truncation)]
    let addr_in = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        // The kernel ignores the port: a key applies to every connection
        // to or from this address.
        sin_port: 0,
        sin_addr: libc::in_addr {
            s_addr: u32::from(peer).to_be(),
        },
        sin_zero: [0; 8],
    };
    // SAFETY: the address storage is 128 bytes, large enough to hold
    // sockaddr_in (asserted at compile time above). Only sizeof(sockaddr_in)
    // bytes are copied into its start; the rest stays zeroed. Source and
    // destination are distinct locals, so they do not overlap.
    unsafe {
        std::ptr::copy_nonoverlapping(
            std::ptr::addr_of!(addr_in).cast::<u8>(),
            std::ptr::addr_of_mut!(sig.tcpm_addr).cast::<u8>(),
            mem::size_of::<libc::sockaddr_in>(),
        );
    }

    // Native byte order, as the kernel reads a `__u16`.
    sig.tcpm_keylen = u16::try_from(key.len()).expect("at most 80 bytes, asserted above");
    sig.tcpm_key[..key.len()].copy_from_slice(key);
    sig
}

/// Sets `TCP_MD5SIG` for `peer` on `socket`. An empty `key` deletes the
/// peer's key (`tcp_v4_parse_md5_keys`: `if (!cmd.tcpm_keylen) return
/// tcp_md5_do_del(...)`).
pub(super) fn set_md5sig_v4(socket: BorrowedFd<'_>, peer: Ipv4Addr, key: &[u8]) -> io::Result<()> {
    let sig = md5sig_v4(peer, key);

    // SAFETY: `socket` is a live descriptor for the duration of the borrow.
    // The kernel copies `MD5SIG_OPTLEN` bytes from the pointer, which points
    // at `sig`: fully initialised (zeroed whole, then written) and exactly
    // that size (asserted at compile time above).
    let ret = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_MD5SIG,
            std::ptr::addr_of!(sig).cast::<libc::c_void>(),
            MD5SIG_OPTLEN,
        )
    };

    if ret == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// The bytes the kernel is given.
    fn bytes(sig: &tcp_md5sig) -> [u8; 216] {
        // SAFETY: `transmute` checks the size, and every byte of `sig` is
        // initialised: it was zeroed whole and has no padding.
        unsafe { mem::transmute::<tcp_md5sig, [u8; 216]>(*sig) }
    }

    /// The argument written out byte by byte from the UAPI header, using none
    /// of the binding's field names.
    fn expected(peer: Ipv4Addr, key: &[u8]) -> [u8; 216] {
        let mut want = [0; 216];
        // `struct sockaddr_in`: family (native), port, address (network).
        want[0..2].copy_from_slice(&2u16.to_ne_bytes());
        want[4..8].copy_from_slice(&peer.octets());
        // `__u8 tcpm_flags`, `__u8 tcpm_prefixlen`: zero at 128 and 129.
        // `__u16 tcpm_keylen`: native byte order.
        want[130..132].copy_from_slice(&u16::try_from(key.len()).unwrap().to_ne_bytes());
        // `int tcpm_ifindex`: zero at 132..136. Then the key.
        want[136..136 + key.len()].copy_from_slice(key);
        want
    }

    /// Both ends of the accepted range, and the delete request.
    #[test]
    fn the_key_length_is_a_native_endian_u16_at_offset_130() {
        let peer = Ipv4Addr::new(192, 0, 2, 7);
        for len in [0usize, 1, 80] {
            let key = vec![0xa5; len];
            let sig = md5sig_v4(peer, &key);
            // `__u16`, where the struct this crate used to define had a `u8`.
            assert_eq!(mem::size_of_val(&sig.tcpm_keylen), 2);
            let got = bytes(&sig);
            assert_eq!(
                u16::from_ne_bytes([got[130], got[131]]),
                u16::try_from(len).unwrap()
            );
            assert_eq!(got, expected(peer, &key), "key of {len} bytes");
        }
    }

    proptest! {
        #[test]
        fn prop_every_byte_is_where_the_header_puts_it(
            peer in any::<u32>(),
            key in proptest::collection::vec(any::<u8>(), 0..=80),
        ) {
            let peer = Ipv4Addr::from(peer);
            prop_assert_eq!(bytes(&md5sig_v4(peer, &key)), expected(peer, &key));
        }
    }
}
