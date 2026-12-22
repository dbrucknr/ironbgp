//! Safe wrappers over OS-level socket APIs required by ironbgp.
//!
//! All unsafe code in the ironbgp workspace lives here. Every other crate
//! maintains `unsafe_code = "forbid"` and calls this crate's safe public
//! functions instead.
//!
//! # Current surface
//!
//! - [`tcp`] — install and remove TCP MD5 signature keys (RFC 2385) with
//!   [`install_tcp_md5_key`] / [`remove_tcp_md5_key`]. A key that cannot be
//!   enforced is reported as [`TcpMd5Error::Unsupported`], never as success.
//! - [`min_ttl`](mod@min_ttl) — the lowest TTL / hop limit a socket accepts
//!   (`IP_MINTTL`, `IPV6_MINHOPCOUNT`), the receive check of RFC 5082 GTSM.
//!   A minimum that cannot be enforced is [`MinTtlError::Unsupported`].
//! - [`send_queue`] — the bytes written to a TCP socket that the peer has not
//!   acknowledged yet (`SIOCOUTQ`), on Linux.
//! - [`capabilities`] — make the capabilities the process is permitted
//!   effective ([`raise_capabilities`]), for a binary given them as file
//!   capabilities in the permitted set only.
//! - [`fib`] — kernel FIB integration via Linux netlink (`RTM_NEWROUTE` / `RTM_DELROUTE`)
//!
//! # Unsafe code
//!
//! Every `unsafe` block carries a `// SAFETY:` comment saying why it is sound
//! (`clippy::undocumented_unsafe_blocks`, denied below), and every size or
//! length the kernel relies on is asserted at compile time beside the block.

#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

pub mod capabilities;
pub mod fib;
pub mod min_ttl;
pub mod send_queue;
pub mod tcp;

pub use capabilities::{Capability, CapabilitySets, raise as raise_capabilities};
pub use fib::{
    FibSnapshot, FibStatus, FibWrite, FibWriter, Forwarding, KernelFib, KernelOracle, OwnedRoute,
    RT_TABLE_MAIN, RouteLedger, SnapshotHealth,
};
pub use min_ttl::{
    IpFamily, MIN_TTL_SUPPORTED, MinTtlError, MinTtlUnsupported, min_ttl, restore_default_ttl,
    set_min_ttl,
};
pub use send_queue::{UNACKNOWLEDGED_BYTES_SUPPORTED, unacknowledged_bytes};
pub use tcp::{
    KernelTcpMd5, TCP_MD5SIG_MAXKEYLEN, TcpMd5Error, TcpMd5Key, TcpMd5KeyError, TcpMd5Port,
    TcpMd5Unsupported, install_tcp_md5_key, remove_tcp_md5_key,
};
