//! Notices kernel route writes that fail.
//!
//! The writer task stays up through netlink errors. Until a later write for
//! the same prefix succeeds, the kernel does not hold what the daemon intends
//! for it. A successful call sets a prefix's state whatever the kernel held
//! before (the [`FibWrite`] contract), so that later success is enough to
//! settle it. A failed withdrawal is also settled once
//! [`FibWrite::cleanup`] removes the route it left.

use std::{
    collections::HashMap,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::{Arc, Mutex, PoisonError},
};

use pathvector_sys::{
    FibWrite,
    fib::{Change, ImmediateNextHop},
};

/// What a call asked the kernel to hold for a prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wanted {
    Route,
    Nothing,
}

/// The prefixes whose latest kernel write failed, and what it asked for.
#[derive(Clone, Default)]
pub(crate) struct FibFailures(Arc<Mutex<HashMap<(IpAddr, u8), Wanted>>>);

impl FibFailures {
    /// What to report while any write is outstanding.
    pub(crate) fn describe(&self) -> Option<String> {
        let count = self.0.lock().unwrap_or_else(PoisonError::into_inner).len();
        (count > 0).then(|| format!("{count} prefixes not applied to the kernel"))
    }

    fn record(&self, dst: IpAddr, prefix_len: u8, wanted: Wanted, result: &io::Result<()>) {
        let mut failed = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if result.is_err() {
            failed.insert((dst, prefix_len), wanted);
        } else if !failed.is_empty() {
            failed.remove(&(dst, prefix_len));
        }
    }

    /// The writer has removed what it still had to for these prefixes. That
    /// settles a failed withdrawal, not a route still to be installed.
    fn cleared(&self, prefixes: &[(IpAddr, u8)]) {
        let mut failed = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        for prefix in prefixes {
            if failed.get(prefix) == Some(&Wanted::Nothing) {
                failed.remove(prefix);
            }
        }
    }
}

/// A [`FibWrite`] that records the outcome of every call to another.
pub(crate) struct ObservedFibWriter<W> {
    pub(crate) writer: W,
    pub(crate) failures: FibFailures,
}

/// One method of the trait: forward the call, record its outcome.
macro_rules! observed {
    ($wanted:ident, $name:ident($addr:ty $(, $gateway:ident: $gw:ty)?)) => {
        async fn $name(&self, dst: $addr, prefix_len: u8 $(, $gateway: $gw)?) -> io::Result<()> {
            let result = self.writer.$name(dst, prefix_len $(, $gateway)?).await;
            self.failures
                .record(IpAddr::from(dst), prefix_len, Wanted::$wanted, &result);
            result
        }
    };
}

impl<W: FibWrite + Send + Sync> FibWrite for ObservedFibWriter<W> {
    fn prepare(&self, changes: &[Change]) -> io::Result<()> {
        self.writer.prepare(changes)
    }

    fn recover(&self) -> io::Result<()> {
        self.writer.recover()
    }

    fn unfinished(&self) -> bool {
        self.writer.unfinished()
    }

    async fn cleanup(&self) -> io::Result<Vec<(IpAddr, u8)>> {
        let cleared = self.writer.cleanup().await?;
        self.failures.cleared(&cleared);
        Ok(cleared)
    }

    observed!(Route, install_v4(Ipv4Addr, next_hop: ImmediateNextHop));
    observed!(Nothing, withdraw_v4(Ipv4Addr));
    observed!(Route, install_v6(Ipv6Addr, next_hop: ImmediateNextHop));
    observed!(Nothing, withdraw_v6(Ipv6Addr));
    observed!(Route, install_blackhole_v4(Ipv4Addr));
    observed!(Nothing, withdraw_blackhole_v4(Ipv4Addr));
    observed!(Route, install_blackhole_v6(Ipv6Addr));
    observed!(Nothing, withdraw_blackhole_v6(Ipv6Addr));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_prefix_is_outstanding_until_a_later_write_succeeds() {
        let failures = FibFailures::default();
        let a = IpAddr::from([10, 0, 0, 0]);
        let b = IpAddr::from([10, 1, 0, 0]);
        let failed = || Err(io::Error::other("netlink"));

        failures.record(a, 16, Wanted::Route, &failed());
        failures.record(b, 16, Wanted::Route, &failed());
        failures.record(a, 16, Wanted::Route, &failed());
        assert_eq!(
            failures.describe().as_deref(),
            Some("2 prefixes not applied to the kernel")
        );

        // Success for another prefix, or another length, settles nothing.
        failures.record(a, 24, Wanted::Route, &Ok(()));
        assert!(failures.describe().unwrap().starts_with('2'));

        failures.record(a, 16, Wanted::Route, &Ok(()));
        failures.record(b, 16, Wanted::Route, &Ok(()));
        assert_eq!(failures.describe(), None);
    }

    #[test]
    fn removing_what_was_left_settles_a_withdrawal_not_an_install() {
        let failures = FibFailures::default();
        let a = IpAddr::from([10, 0, 0, 0]);
        let b = IpAddr::from([10, 1, 0, 0]);
        let failed = || Err(io::Error::other("netlink"));

        failures.record(a, 16, Wanted::Nothing, &failed());
        failures.record(b, 16, Wanted::Route, &failed());
        failures.cleared(&[(a, 16), (b, 16)]);

        assert_eq!(
            failures.describe().as_deref(),
            Some("1 prefixes not applied to the kernel")
        );
    }
}
