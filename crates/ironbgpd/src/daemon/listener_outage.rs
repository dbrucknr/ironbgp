//! Reports a BGP listener that has no socket (issue #312).
//!
//! After a TCP MD5 key is added or rotated a [`BgpListener`] replaces its
//! socket, and the old one is gone before the new one can be bound (see its
//! module documentation). While the bind fails nobody can connect to us for
//! that address family; sessions that are up, and those we dial, are not
//! affected. The listener's task retries, and here each outcome reaches
//! health, the metrics and the log.
//!
//! Health changes with the first failure and with the success. The log has the
//! first failure, then at most one line per [`LogLimit::INTERVAL`], and the
//! recovery. The metric counts every failure, so an outage shorter than the
//! interval at which the health gauges are published still shows.

use std::io;

use ironbgp_session::transport::{listener::BgpListener, tcp_md5::TcpMd5Port};

use crate::supervision::{
    health::{Health, ListenerFamily},
    log_limit::LogLimit,
};

#[cfg(test)]
use super::mutants::{Mutant, active};

/// Reports the outcome of every replacement of `listener`'s socket to
/// `health`, and returns the record of its other accept errors.
pub(super) fn watch<P: TcpMd5Port>(listener: &mut BgpListener<P>, health: Health) -> AcceptErrors {
    let addr = listener.local_addr();
    let family = ListenerFamily::of(addr.ip());
    let accept_errors = AcceptErrors {
        family,
        log: LogLimit::default(),
        #[cfg(test)]
        health: health.clone(),
    };
    #[cfg(test)]
    let family = if active(Mutant::ListenerOutageWrongFamily) {
        ListenerFamily::Ipv4
    } else {
        family
    };
    let mut outage: Option<Outage> = None;
    listener.on_replacement(move |outcome| match outcome {
        Err(error) => {
            crate::metrics::on_listener_bind_failure(family);
            let outage = outage.get_or_insert_default();
            outage.failures += 1;
            if let Some(attempts) = due(&outage.log) {
                tracing::error!(
                    %addr,
                    %error,
                    attempts,
                    "BGP listener cannot be bound again after a TCP MD5 key change; \
                     dial-only for this address family until it is"
                );
            }
            #[cfg(test)]
            if active(Mutant::ListenerOutageUnreported) {
                return;
            }
            health.listener_unbound(
                family,
                format!("cannot bind {addr} again after a TCP MD5 key change: {error}"),
            );
        }
        Ok(()) => {
            let Some(Outage { failures, .. }) = outage.take() else {
                return;
            };
            tracing::info!(%addr, failures, "BGP listener bound again");
            #[cfg(test)]
            if active(Mutant::ListenerRecoveryUnreported) {
                return;
            }
            health.listener_rebound(family);
        }
    });
    accept_errors
}

/// From the first failed bind until one succeeds.
#[derive(Default)]
struct Outage {
    failures: u64,
    log: LogLimit,
}

/// Errors from accepting on one listener.
pub(super) struct AcceptErrors {
    family: ListenerFamily,
    log: LogLimit,
    #[cfg(test)]
    health: Health,
}

impl AcceptErrors {
    /// Counts and logs `error`, unless it is the failed bind that [`watch`]
    /// has reported: then the listener is not `listening`.
    pub(super) fn record(&self, error: &io::Error, listening: bool) {
        if !listening {
            return;
        }
        crate::metrics::on_bgp_accept_error(self.family);
        if let Some(errors) = due(&self.log) {
            tracing::warn!(%error, errors, "BGP listener accept error");
        }
        #[cfg(test)]
        if active(Mutant::AcceptErrorReportedDown) {
            self.health.listener_unbound(self.family, error.to_string());
        }
    }
}

/// [`LogLimit::event`].
fn due(log: &LogLimit) -> Option<u64> {
    let due = log.event();
    #[cfg(test)]
    if active(Mutant::ListenerErrorsUnbounded) {
        return Some(1);
    }
    due
}
