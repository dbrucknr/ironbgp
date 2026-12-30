//! Configuration validation: one set of rules for every way a configuration
//! reaches the daemon.
//!
//! The same checks run for the TOML file at startup, for a peer saved in the
//! sidecar, for `ironbgpd check`, and for a peer added over gRPC, so that
//! the entry points cannot disagree about what is acceptable.
//!
//! - [`Config::validate`] and [`validate_peer`] are pure: they read nothing
//!   but the value they are given, so each rule is a plain function of its
//!   input that a test can drive directly.
//! - [`check_paths`] holds the checks that need the filesystem, behind the narrow
//!   [`Host`] port.
//! - [`Report`] collects every problem instead of stopping at the first, and
//!   keeps *errors* (the daemon must not start with this) apart from
//!   *warnings* (it can run, but the operator probably wants to know).
//!
//! Each rule names the clause it comes from. Where an RFC says an
//! implementation "SHOULD NOT treat" something as an error, the rule is a
//! warning, not an error.

mod asn;
mod bmp;
mod daemon;
mod graceful_restart;
mod host;
mod listeners;
mod peer;
mod report;
#[cfg(test)]
mod tests;

pub(crate) use host::{Host, OsHost, Paths, Replaced, check_paths, removed_store};
pub(crate) use peer::{PeerContext, validate_peer};
pub(crate) use report::{Report, Subject};

use crate::config::Config;

impl Config {
    /// Checks everything that can be checked without touching the host, and
    /// returns every problem found. The one thing it asks the host is whether
    /// IPv6 sockets accept IPv4, which decides whether two listeners clash.
    ///
    /// Call it on the complete configuration — the file together with the
    /// peers restored from the sidecar — before anything is bound, spawned or
    /// changed. A configuration with no [errors](Report::errors) is safe to
    /// start; [warnings](Report::warnings) describe what the daemon will do
    /// differently from what the file seems to say.
    #[must_use]
    pub fn validate(&self) -> Report {
        let mut report = Report::default();
        daemon::check(&self.daemon, &mut report);
        let context = PeerContext::of(&self.daemon);
        for peer in &self.peers {
            peer::check(peer, &context, &mut report);
        }
        peer::check_unique(&self.peers, &mut report);
        listeners::check(&self.daemon, &mut report);
        bmp::check(&self.bmp_stations, &mut report);
        graceful_restart::check(self, &mut report);
        report
    }
}
