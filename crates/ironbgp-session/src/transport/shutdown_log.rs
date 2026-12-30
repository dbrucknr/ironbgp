//! Logging the reason a peer gives for ending a session (RFC 9003).

use std::fmt::Write as _;
use std::net::SocketAddr;

use crate::message::{NotificationMessage, ShutdownCommunication};

/// Logs the Shutdown Communication of a received NOTIFICATION, if it has one.
///
/// RFC 9003 §2: reporting "SHOULD include methods such as syslog", so these
/// are session lines, logged by default (ADR-079). The text is
/// the peer's, so it is written escaped: §6 warns of one "formatted by
/// receiving systems in a way to make them appear as additional syslog
/// messages". §4: a malformed one is reported, "MAY be logged in a hexdump
/// format", and is not read as text. Nothing is sent back for either.
///
/// Not `in_full`, it is at DEBUG: the peer has had its lines (`RefusalLog`).
pub(super) fn log_shutdown_communication(
    peer: SocketAddr,
    notification: &NotificationMessage,
    in_full: bool,
) {
    let Some(communication) = notification.shutdown_communication() else {
        return;
    };
    let error = &notification.error;
    match communication {
        ShutdownCommunication::Absent => {}
        _ if !in_full => {
            tracing::debug!(
                target: super::SESSION_LOG_TARGET,
                %peer,
                error = ?error,
                notification = %notification.names(),
                communication = ?communication,
                "the peer sent a shutdown communication"
            );
        }
        ShutdownCommunication::Text(text) => {
            tracing::info!(
                target: super::SESSION_LOG_TARGET,
                %peer,
                error = ?error,
                notification = %notification.names(),
                communication = ?text,
                "the peer sent a shutdown communication"
            );
        }
        ShutdownCommunication::Truncated {
            declared,
            available,
        } => {
            tracing::warn!(
                target: super::SESSION_LOG_TARGET,
                %peer,
                error = ?error,
                notification = %notification.names(),
                declared,
                data = %hex(available),
                "the peer's shutdown communication is shorter than its length says"
            );
        }
        ShutdownCommunication::InvalidUtf8(octets) => {
            tracing::warn!(
                target: super::SESSION_LOG_TARGET,
                %peer,
                error = ?error,
                notification = %notification.names(),
                data = %hex(octets),
                "the peer's shutdown communication is not valid UTF-8"
            );
        }
    }
}

/// At most 255 octets: what one Length octet can cover.
fn hex(octets: &[u8]) -> String {
    octets.iter().take(255).fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}
