//! The session-down line (ADR-079).
//!
//! One line each time an Established session ends, on the session target
//! ([`SESSION_LOG_TARGET`]), naming the peer, why it ended and what became of
//! its routes. A NOTIFICATION's code and subcode are written as numbers and as
//! their registered names (RFC 4271 §4.5, RFC 4486 §3), so that an operator
//! does not have to look them up.
//!
//! The level says whether to look: INFO when this daemon was asked to stop the
//! session (`OperatorStop`), WARN for every other end, since the session went
//! down without anyone here asking for it.

use std::net::IpAddr;

use pathvector_session::{
    message::NotificationMessage,
    transport::{SESSION_LOG_TARGET, TerminationReason},
};

/// What happened to the peer's routes when its session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RoutesKept {
    /// They were withdrawn.
    None,
    /// RFC 4724 §4.2: kept as stale, in the families named, for up to
    /// `restart_time` seconds.
    Stale {
        restart_time: u16,
        ipv4: bool,
        ipv6: bool,
    },
}

/// Logs the end of `peer`'s Established session.
pub(super) fn session_down(
    peer: IpAddr,
    peer_as: Option<u32>,
    reason: &TerminationReason,
    routes: RoutesKept,
) {
    let notification = match reason {
        TerminationReason::Notification(n) | TerminationReason::NotificationSent(n) => Some(n),
        _ => None,
    };
    let (error_code, error_subcode) = notification
        .map(|n| n.error.codes())
        .map_or((None, None), |(c, s)| (Some(c), Some(s)));
    let notification = notification.map(|n| tracing::field::display(Named(n)));
    let reason_label = crate::metrics::termination_reason_label(reason);
    let (routes, restart_time) = match routes {
        RoutesKept::None => ("withdrawn", None),
        RoutesKept::Stale {
            restart_time,
            ipv4,
            ipv6,
        } => (
            match (ipv4, ipv6) {
                (true, true) => "stale_ipv4_ipv6",
                (true, false) => "stale_ipv4",
                (false, true) => "stale_ipv6",
                (false, false) => "withdrawn",
            },
            Some(restart_time),
        ),
    };
    if *reason == TerminationReason::OperatorStop {
        tracing::info!(
            target: SESSION_LOG_TARGET,
            %peer,
            peer_as,
            reason = reason_label,
            routes,
            "session down"
        );
    } else {
        tracing::warn!(
            target: SESSION_LOG_TARGET,
            %peer,
            peer_as,
            reason = reason_label,
            error_code,
            error_subcode,
            notification,
            routes,
            restart_time,
            "session down"
        );
    }
}

/// "Cease/Administrative Shutdown".
struct Named<'a>(&'a NotificationMessage);

impl std::fmt::Display for Named<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}/{}",
            self.0.error.code_name(),
            self.0.error.subcode_name()
        )
    }
}
