//! [`FibWriter`] where there is no kernel integration.
//!
//! This file is compiled on non-Linux platforms (macOS for development), where
//! `linux.rs` is not, and in every platform's tests.

use std::{
    io,
    net::{Ipv4Addr, Ipv6Addr},
    sync::Arc,
};

use super::{BgpRoutes, FibWrite, ImmediateNextHop, OwnedRoute, RouteLedger};

/// A route writer that cannot be opened on this platform.
///
/// Keeps the API `ironbgpd` uses of the Linux `FibWriter`, so that it needs no
/// `#[cfg]` at call sites. None is ever made: [`new`](Self::new) always fails,
/// and so would every write, so no route can be reported as installed that no
/// kernel holds.
#[derive(Debug)]
pub struct FibWriter(());

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "kernel routes can be installed only on Linux",
    )
}

// The signatures of the Linux writer.
#[allow(clippy::unused_async)]
impl FibWriter {
    /// Always fails: routes can be installed only on Linux.
    ///
    /// # Errors
    ///
    /// Always [`io::ErrorKind::Unsupported`].
    pub fn new(_table: u32, _metric: u32) -> io::Result<Self> {
        Err(unsupported())
    }

    /// Never called: there is no writer.
    #[must_use]
    pub fn with_ledger(self, _ledger: Arc<dyn RouteLedger>) -> Self {
        self
    }

    /// Never called: there is no writer.
    ///
    /// # Errors
    ///
    /// Always [`io::ErrorKind::Unsupported`].
    pub async fn remove_left_behind(&self, _route: &OwnedRoute) -> io::Result<bool> {
        Err(unsupported())
    }

    /// Never called: there is no writer.
    ///
    /// # Errors
    ///
    /// Always [`io::ErrorKind::Unsupported`].
    pub async fn bgp_routes(&self) -> io::Result<BgpRoutes> {
        Err(unsupported())
    }
}

impl FibWrite for FibWriter {
    async fn install_v4(&self, _: Ipv4Addr, _: u8, _: ImmediateNextHop) -> io::Result<()> {
        Err(unsupported())
    }

    async fn withdraw_v4(&self, _: Ipv4Addr, _: u8) -> io::Result<()> {
        Err(unsupported())
    }

    async fn install_blackhole_v4(&self, _: Ipv4Addr, _: u8) -> io::Result<()> {
        Err(unsupported())
    }

    async fn withdraw_blackhole_v4(&self, _: Ipv4Addr, _: u8) -> io::Result<()> {
        Err(unsupported())
    }

    async fn install_v6(&self, _: Ipv6Addr, _: u8, _: ImmediateNextHop) -> io::Result<()> {
        Err(unsupported())
    }

    async fn withdraw_v6(&self, _: Ipv6Addr, _: u8) -> io::Result<()> {
        Err(unsupported())
    }

    async fn install_blackhole_v6(&self, _: Ipv6Addr, _: u8) -> io::Result<()> {
        Err(unsupported())
    }

    async fn withdraw_blackhole_v6(&self, _: Ipv6Addr, _: u8) -> io::Result<()> {
        Err(unsupported())
    }
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use super::*;

    /// Issue #65: it opened, and answered every write with success.
    #[test]
    fn a_writer_without_a_kernel_table_cannot_be_opened() {
        let error = FibWriter::new(254, 20).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(error.to_string().contains("Linux"), "{error}");
    }

    #[tokio::test]
    async fn no_write_succeeds() {
        let w = FibWriter(());
        let (v4, v6) = (Ipv4Addr::UNSPECIFIED, Ipv6Addr::UNSPECIFIED);
        let hop = |gateway: IpAddr| ImmediateNextHop {
            gateway,
            interface: None,
            onlink: false,
        };
        for done in [
            w.install_v4(v4, 0, hop(v4.into())).await,
            w.withdraw_v4(v4, 0).await,
            w.install_blackhole_v4(v4, 0).await,
            w.withdraw_blackhole_v4(v4, 0).await,
            w.install_v6(v6, 0, hop(v6.into())).await,
            w.withdraw_v6(v6, 0).await,
            w.install_blackhole_v6(v6, 0).await,
            w.withdraw_blackhole_v6(v6, 0).await,
        ] {
            assert_eq!(done.unwrap_err().kind(), io::ErrorKind::Unsupported);
        }
    }
}
