//! Whether the process may open enough file descriptors for what it is
//! configured to do (ADR-096, #624).
//!
//! The listeners that others can flood are each bounded, so the most the
//! daemon needs can be added up. If the process's limit is lower, a flood can
//! still leave BGP, the route store or the log without a descriptor, and the
//! daemon says so when it starts. It does not refuse to start: that would
//! withdraw every route over a risk.

use crate::{management::connections::MAX_STARTING, supervision::http};

/// What does not grow with the configuration: the runtime's own (epoll,
/// wakers, signals), the standard streams, listeners, the kernel's routing
/// sockets, RPKI and BMP connections, and the files written now and then (the
/// sidecar, the route store and its compaction, the journals), with room to
/// spare. An idle daemon has about 25 open.
const OWN: usize = 64;

/// One peer, at most: the connection the session uses, one it is dialling,
/// and an inbound one that may replace either (RFC 4271 §6.8).
const PER_PEER: usize = 3;

/// The most descriptors a daemon needs that serves `management_connections`
/// and has `peers` peers.
pub(crate) fn needed(management_connections: usize, peers: usize) -> usize {
    // One more on each listener: the connection about to be refused.
    let management = management_connections + MAX_STARTING + 1;
    let http = 2 * (http::MAX_CONNECTIONS + 1);
    OWN + management + http + peers * PER_PEER
}

/// The process's soft limit on open descriptors, as it is now.
fn limit() -> std::io::Result<u64> {
    let (soft, _) = nix::sys::resource::getrlimit(nix::sys::resource::Resource::RLIMIT_NOFILE)?;
    Ok(soft)
}

/// Logs a warning if the process may open fewer descriptors than it can need.
pub(crate) fn warn_if_too_few(management_connections: usize, peers: usize) {
    match limit() {
        Ok(limit) => warn_below(limit, management_connections, peers),
        Err(error) => tracing::warn!(%error, "cannot read the limit on open file descriptors"),
    }
}

fn warn_below(limit: u64, management_connections: usize, peers: usize) {
    let needed = needed(management_connections, peers);
    if limit < needed as u64 {
        tracing::warn!(
            limit,
            needed,
            max_connections = management_connections,
            peers,
            "the limit on open file descriptors is lower than this configuration can need: a \
             flood of connections could leave BGP sessions and the route store without one. \
             Raise it (systemd: LimitNOFILE), or lower [daemon.management] max_connections"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_capture::capture;

    const WARNING: &str = "the limit on open file descriptors is lower than this configuration \
                           can need: a flood of connections could leave BGP sessions and the \
                           route store without one. Raise it (systemd: LimitNOFILE), or lower \
                           [daemon.management] max_connections";

    #[test]
    fn every_connection_and_peer_is_counted() {
        // 64 of its own; 100 open, 32 starting and 1 being refused; 16 and 1
        // for health and the same for metrics; 3 for each of 10 peers.
        assert_eq!(needed(100, 10), 64 + 133 + 34 + 30);
    }

    #[test]
    fn it_warns_below_what_is_needed_and_not_at_it() {
        let enough = needed(64, 2) as u64;
        for (limit, lines) in [(enough - 1, 1), (enough, 0), (enough + 1, 0)] {
            let (captured, _guard) = capture("warn".parse().unwrap());
            warn_below(limit, 64, 2);
            let warned = captured.with_message(WARNING);
            assert_eq!(warned.len(), lines, "limit {limit}: {:?}", captured.lines());
            if let [line] = &warned[..] {
                assert_eq!(line.field("limit"), Some(&*limit.to_string()));
                assert_eq!(line.field("needed"), Some(&*enough.to_string()));
            }
        }
    }
}
