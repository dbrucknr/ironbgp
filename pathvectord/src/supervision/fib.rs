//! Notices kernel route writes that fail.
//!
//! The writer task stays up through netlink errors, and does not retry them.
//! Until a later write for the same prefix succeeds, the kernel does not hold
//! what the daemon intends for it. A successful call sets a prefix's state
//! whatever the kernel held before (the [`FibWrite`] contract), so that later
//! success is enough to settle it.

use std::{
    collections::HashSet,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::{Arc, Mutex, PoisonError},
};

use pathvector_sys::{
    FibWrite,
    fib::{Change, ImmediateNextHop},
};

/// The prefixes whose latest kernel write failed.
#[derive(Clone, Default)]
pub(crate) struct FibFailures(Arc<Mutex<HashSet<(IpAddr, u8)>>>);

impl FibFailures {
    /// What to report while any write is outstanding.
    pub(crate) fn describe(&self) -> Option<String> {
        let count = self.0.lock().unwrap_or_else(PoisonError::into_inner).len();
        (count > 0).then(|| format!("{count} prefixes not applied to the kernel"))
    }

    fn record(&self, dst: IpAddr, prefix_len: u8, result: &io::Result<()>) {
        let mut failed = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if result.is_err() {
            failed.insert((dst, prefix_len));
        } else if !failed.is_empty() {
            failed.remove(&(dst, prefix_len));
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
    ($name:ident($addr:ty $(, $gateway:ident: $gw:ty)?)) => {
        async fn $name(&self, dst: $addr, prefix_len: u8 $(, $gateway: $gw)?) -> io::Result<()> {
            let result = self.writer.$name(dst, prefix_len $(, $gateway)?).await;
            self.failures.record(IpAddr::from(dst), prefix_len, &result);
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

    observed!(install_v4(Ipv4Addr, next_hop: ImmediateNextHop));
    observed!(withdraw_v4(Ipv4Addr));
    observed!(install_v6(Ipv6Addr, next_hop: ImmediateNextHop));
    observed!(withdraw_v6(Ipv6Addr));
    observed!(install_blackhole_v4(Ipv4Addr));
    observed!(withdraw_blackhole_v4(Ipv4Addr));
    observed!(install_blackhole_v6(Ipv6Addr));
    observed!(withdraw_blackhole_v6(Ipv6Addr));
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

        failures.record(a, 16, &failed());
        failures.record(b, 16, &failed());
        failures.record(a, 16, &failed());
        assert_eq!(
            failures.describe().as_deref(),
            Some("2 prefixes not applied to the kernel")
        );

        // Success for another prefix, or another length, settles nothing.
        failures.record(a, 24, &Ok(()));
        assert!(failures.describe().unwrap().starts_with('2'));

        failures.record(a, 16, &Ok(()));
        failures.record(b, 16, &Ok(()));
        assert_eq!(failures.describe(), None);
    }
}
