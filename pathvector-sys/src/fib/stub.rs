//! Non-Linux stub for [`FibWriter`].
//!
//! All methods are no-ops that return `Ok(())`. This file is compiled only on
//! non-Linux platforms (macOS for development); on Linux the compiler sees
//! `linux.rs` exclusively, so neither file produces dead-code warnings on the
//! other platform.

#![allow(clippy::unused_async)]

use std::{
    net::{Ipv4Addr, Ipv6Addr},
    sync::Arc,
};

use super::{BgpRoutes, FibWrite, ImmediateNextHop, OwnedRoute, RouteLedger};

/// No-op FIB writer for non-Linux platforms.
///
/// Preserves the API surface of the Linux [`FibWriter`] so `pathvectord` can
/// use `FibWriter` unconditionally without `#[cfg]` at call sites.
pub struct FibWriter;

impl FibWriter {
    /// Returns `Ok(Self)` unconditionally — no OS resources are acquired.
    ///
    /// # Errors
    ///
    /// Never errors on non-Linux platforms.
    pub fn new(_table: u32, _metric: u32) -> std::io::Result<Self> {
        Ok(Self)
    }

    /// No-op.
    ///
    /// # Errors
    ///
    /// Never errors on non-Linux platforms.
    pub async fn install_v4(
        &self,
        _dst: Ipv4Addr,
        _prefix_len: u8,
        _next_hop: ImmediateNextHop,
    ) -> std::io::Result<()> {
        Ok(())
    }

    /// Nothing to record without a kernel table.
    #[must_use]
    pub fn with_ledger(self, _ledger: Arc<dyn RouteLedger>) -> Self {
        self
    }

    /// There is nothing to remove.
    ///
    /// # Errors
    ///
    /// Never errors on non-Linux platforms.
    pub async fn remove_left_behind(&self, _route: &OwnedRoute) -> std::io::Result<bool> {
        Ok(false)
    }

    /// Always empty: there is no kernel table to look in.
    ///
    /// # Errors
    ///
    /// Never errors on non-Linux platforms.
    pub async fn bgp_routes(&self) -> std::io::Result<BgpRoutes> {
        Ok((Vec::new(), Vec::new()))
    }

    /// No-op.
    ///
    /// # Errors
    ///
    /// Never errors on non-Linux platforms.
    pub async fn withdraw_v4(&self, _dst: Ipv4Addr, _prefix_len: u8) -> std::io::Result<()> {
        Ok(())
    }

    /// No-op.
    ///
    /// # Errors
    ///
    /// Never errors on non-Linux platforms.
    pub async fn install_v6(
        &self,
        _dst: Ipv6Addr,
        _prefix_len: u8,
        _next_hop: ImmediateNextHop,
    ) -> std::io::Result<()> {
        Ok(())
    }

    /// No-op.
    ///
    /// # Errors
    ///
    /// Never errors on non-Linux platforms.
    pub async fn withdraw_v6(&self, _dst: Ipv6Addr, _prefix_len: u8) -> std::io::Result<()> {
        Ok(())
    }
}

impl FibWrite for FibWriter {
    async fn install_v4(
        &self,
        _dst: Ipv4Addr,
        _prefix_len: u8,
        _next_hop: ImmediateNextHop,
    ) -> std::io::Result<()> {
        Ok(())
    }

    async fn withdraw_v4(&self, _dst: Ipv4Addr, _prefix_len: u8) -> std::io::Result<()> {
        Ok(())
    }

    async fn install_v6(
        &self,
        _dst: Ipv6Addr,
        _prefix_len: u8,
        _next_hop: ImmediateNextHop,
    ) -> std::io::Result<()> {
        Ok(())
    }

    async fn withdraw_v6(&self, _dst: Ipv6Addr, _prefix_len: u8) -> std::io::Result<()> {
        Ok(())
    }

    async fn install_blackhole_v4(&self, _dst: Ipv4Addr, _prefix_len: u8) -> std::io::Result<()> {
        Ok(())
    }

    async fn withdraw_blackhole_v4(&self, _dst: Ipv4Addr, _prefix_len: u8) -> std::io::Result<()> {
        Ok(())
    }

    async fn install_blackhole_v6(&self, _dst: Ipv6Addr, _prefix_len: u8) -> std::io::Result<()> {
        Ok(())
    }

    async fn withdraw_blackhole_v6(&self, _dst: Ipv6Addr, _prefix_len: u8) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use super::{FibWrite, FibWriter, ImmediateNextHop};

    #[test]
    fn new_returns_ok() {
        assert!(FibWriter::new(254, 20).is_ok());
    }

    #[tokio::test]
    async fn there_are_no_routes_without_a_kernel_table() {
        let fw = FibWriter::new(254, 20).unwrap();
        assert_eq!(fw.bgp_routes().await.unwrap(), (vec![], vec![]));
    }

    #[tokio::test]
    async fn install_v4_is_noop() {
        let fw = FibWriter::new(254, 20).unwrap();
        assert!(
            fw.install_v4(
                Ipv4Addr::new(10, 0, 0, 0),
                8,
                ImmediateNextHop::direct(Ipv4Addr::new(192, 0, 2, 1).into())
            )
            .await
            .is_ok()
        );
    }

    #[tokio::test]
    async fn withdraw_v4_is_noop() {
        let fw = FibWriter::new(254, 20).unwrap();
        assert!(fw.withdraw_v4(Ipv4Addr::new(10, 0, 0, 0), 8).await.is_ok());
    }

    #[tokio::test]
    async fn install_v6_is_noop() {
        let fw = FibWriter::new(254, 20).unwrap();
        let gw: Ipv6Addr = "2001:db8::1".parse().unwrap();
        assert!(
            fw.install_v6(
                "2001:db8::".parse().unwrap(),
                32,
                ImmediateNextHop::direct(gw.into())
            )
            .await
            .is_ok()
        );
    }

    #[tokio::test]
    async fn withdraw_v6_is_noop() {
        let fw = FibWriter::new(254, 20).unwrap();
        assert!(
            fw.withdraw_v6("2001:db8::".parse().unwrap(), 32)
                .await
                .is_ok()
        );
    }

    // The tests above call inherent methods; these exercise the FibWrite trait
    // impl bodies (separate async fns in `impl FibWrite for FibWriter`) via
    // explicit UFCS so the coverage tool sees the trait impl as a distinct path.
    #[tokio::test]
    async fn fib_write_trait_install_v4_is_noop() {
        let fw = FibWriter::new(254, 20).unwrap();
        assert!(
            <FibWriter as FibWrite>::install_v4(
                &fw,
                Ipv4Addr::new(10, 0, 0, 0),
                8,
                ImmediateNextHop::direct(Ipv4Addr::new(192, 0, 2, 1).into())
            )
            .await
            .is_ok()
        );
    }

    #[tokio::test]
    async fn fib_write_trait_withdraw_v4_is_noop() {
        let fw = FibWriter::new(254, 20).unwrap();
        assert!(
            <FibWriter as FibWrite>::withdraw_v4(&fw, Ipv4Addr::new(10, 0, 0, 0), 8)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn fib_write_trait_install_v6_is_noop() {
        let fw = FibWriter::new(254, 20).unwrap();
        let gw: Ipv6Addr = "2001:db8::1".parse().unwrap();
        assert!(
            <FibWriter as FibWrite>::install_v6(
                &fw,
                "2001:db8::".parse().unwrap(),
                32,
                ImmediateNextHop::direct(gw.into())
            )
            .await
            .is_ok()
        );
    }

    #[tokio::test]
    async fn fib_write_trait_withdraw_v6_is_noop() {
        let fw = FibWriter::new(254, 20).unwrap();
        assert!(
            <FibWriter as FibWrite>::withdraw_v6(&fw, "2001:db8::".parse().unwrap(), 32)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn fib_write_trait_install_blackhole_v4_is_noop() {
        let fw = FibWriter::new(254, 20).unwrap();
        assert!(
            <FibWriter as FibWrite>::install_blackhole_v4(&fw, Ipv4Addr::new(192, 0, 2, 0), 24)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn fib_write_trait_withdraw_blackhole_v4_is_noop() {
        let fw = FibWriter::new(254, 20).unwrap();
        assert!(
            <FibWriter as FibWrite>::withdraw_blackhole_v4(&fw, Ipv4Addr::new(192, 0, 2, 0), 24)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn fib_write_trait_install_blackhole_v6_is_noop() {
        let fw = FibWriter::new(254, 20).unwrap();
        assert!(
            <FibWriter as FibWrite>::install_blackhole_v6(&fw, "2001:db8::".parse().unwrap(), 32)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn fib_write_trait_withdraw_blackhole_v6_is_noop() {
        let fw = FibWriter::new(254, 20).unwrap();
        assert!(
            <FibWriter as FibWrite>::withdraw_blackhole_v6(&fw, "2001:db8::".parse().unwrap(), 32)
                .await
                .is_ok()
        );
    }
}
