//! What shutting down means, as data: the deadline, what happens to kernel
//! routes, and what peers are told. No I/O.
//!
//! # Peers
//!
//! A session is closed with a Cease NOTIFICATION, subcode "Administrative
//! Shutdown" (RFC 4486 §4: a speaker that "decides to administratively shut
//! down its peering with a neighbor ... SHOULD send" it), carrying the
//! operator's reason as an RFC 9003 §2 Shutdown Communication when one is
//! configured, except in the one case below where the Cease would make the
//! peer drop routes `retain` is meant to keep.
//!
//! Whether the peer then keeps our routes is its Graceful Restart decision, and
//! the two [`ShutdownMode`]s differ exactly there. RFC 4724 §4: "the normal BGP
//! procedures MUST be followed when the TCP session terminates due to the
//! sending or receiving of a BGP NOTIFICATION message", so a peer drops our
//! routes, unless both sides advertised the RFC 8538 "N" bit. Then (RFC 8538
//! §4) a NOTIFICATION other than a Hard Reset has the peer follow the Receiving
//! Speaker rules and keep them, "stale", for its Restart Time. A Graceful
//! Restart peer without "N" keeps them only if the connection ends with no
//! NOTIFICATION: "When the Receiving Speaker detects termination of the TCP
//! session ... it MUST retain the routes received from the peer" (RFC 4724
//! §4.2).
//!
//! - [`ShutdownMode::Withdraw`] sends the Cease the way `RemovePeer` does
//!   ([`SessionCommand::HardStop`]): inside a Hard Reset (RFC 8538 §3.1) where
//!   "N" was exchanged, so the peer drops our routes too.
//! - [`ShutdownMode::Retain`] stops for a restart
//!   ([`SessionCommand::StopForRestart`]): a plain Cease to a peer that
//!   exchanged "N", which keeps our routes; **no NOTIFICATION at all** to a
//!   Graceful Restart peer without "N", whose connection is closed so that it
//!   keeps them too; and the plain Cease to a peer without Graceful Restart,
//!   which keeps nothing either way. The session decides, from the OPENs it
//!   exchanged (issue #340, ADR-026).
//!
//! | `shutdown_mode` | GR peer with "N" | GR peer without "N" | peer without GR |
//! |---|---|---|---|
//! | `withdraw` | Hard Reset carrying the Cease | Cease | Cease |
//! | `retain` | Cease (peer retains) | no NOTIFICATION (peer retains) | Cease |
//!
//! | a required task lost, either mode | Cease (peer retains) | no NOTIFICATION (peer retains) | Cease |
//!
//! The last row is [`Ending::TaskLost`] (ADR-120), whose Cease has subcode 0 and
//! no message: nobody asked for this end. "GR peer" means Graceful Restart negotiated on the last established
//! session with families listed in ours: `graceful_restart_time` is not 0.

use std::{fmt, time::Duration};

use ironbgp_session::{
    message::{CeaseError, NotificationError, NotificationMessage, encode_shutdown_message},
    transport::SessionCommand,
};
use serde::{Deserialize, Serialize};

/// The shutdown deadline when none is configured.
///
/// Below the ten seconds a container runtime gives a stopping container before
/// it kills it.
pub const DEFAULT_DEADLINE_SECS: u16 = 5;

/// The longest deadline that can be configured.
pub const MAX_DEADLINE_SECS: u16 = 300;

/// How long a requested shutdown may take, from the signal to the exit.
///
/// The whole sequence is bounded by it: refusing management changes, closing
/// the sessions and, in [`ShutdownMode::Withdraw`], removing the kernel routes.
/// Sessions are given at most half ([`sessions_budget`](Self::sessions_budget)),
/// so a peer that cannot be written to does not keep the routes in the kernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "u16")]
pub struct ShutdownDeadline(Duration);

/// Why a number of seconds is not a [`ShutdownDeadline`].
#[derive(Debug, PartialEq, Eq)]
pub struct DeadlineError(u16);

impl fmt::Display for DeadlineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "shutdown_deadline must be from 1 to {MAX_DEADLINE_SECS} seconds, not {}",
            self.0
        )
    }
}

impl TryFrom<u16> for ShutdownDeadline {
    type Error = DeadlineError;

    fn try_from(seconds: u16) -> Result<Self, DeadlineError> {
        if (1..=MAX_DEADLINE_SECS).contains(&seconds) {
            Ok(Self(Duration::from_secs(u64::from(seconds))))
        } else {
            Err(DeadlineError(seconds))
        }
    }
}

impl Default for ShutdownDeadline {
    fn default() -> Self {
        Self(Duration::from_secs(u64::from(DEFAULT_DEADLINE_SECS)))
    }
}

/// The most that closing the sessions may take after a required task was lost
/// (ADR-120), out of the time the process is not there to be restarted.
///
/// Correctness does not depend on the value: whatever is cut off is left as an
/// exit without the sequence leaves it.
const AFTER_A_LOSS: Duration = Duration::from_secs(2);

impl ShutdownDeadline {
    /// The deadline of the sequence run after a required task was lost: short,
    /// and never longer than what is configured for a requested stop.
    #[must_use]
    pub fn after_a_loss(self) -> Self {
        Self(self.0.min(AFTER_A_LOSS))
    }

    /// The whole deadline.
    #[must_use]
    pub fn total(self) -> Duration {
        self.0
    }

    /// The part of it that closing the sessions may use.
    #[must_use]
    pub fn sessions_budget(self) -> Duration {
        self.0 / 2
    }
}

/// What happens to the routes the daemon installed in the kernel.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShutdownMode {
    /// The daemon is going away: every route it installed is removed, and peers
    /// are told to drop ours too (see the module documentation).
    #[default]
    Withdraw,
    /// A restart is planned: the installed routes stay in the kernel, so
    /// traffic keeps being forwarded while the daemon is down, and peers that
    /// negotiated Graceful Restart keep ours, with or without RFC 8538 (see
    /// the module documentation). The next start removes what is left
    /// (`fib_journal`), since it cannot say they are still right.
    Retain,
}

impl fmt::Display for ShutdownMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Withdraw => "withdraw",
            Self::Retain => "retain",
        })
    }
}

/// Why the daemon is ending, and so what its peers and the kernel are left with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending<'a> {
    /// It was asked to stop.
    Stop {
        mode: ShutdownMode,
        /// The reason for a peer that has none of its own.
        message: Option<&'a ShutdownMessage>,
    },
    /// A required task was lost (ADR-120). Nobody chose this end, and a
    /// service manager is expected to start the daemon again, so it is
    /// never a withdrawal, whatever `shutdown_mode` says.
    TaskLost,
}

impl Ending<'_> {
    /// What becomes of the routes.
    #[must_use]
    pub fn mode(self) -> ShutdownMode {
        match self {
            Self::Stop { mode, .. } => mode,
            Self::TaskLost => ShutdownMode::Retain,
        }
    }
}

/// The longest Shutdown Communication sent (RFC 9003 §3: one that is "not
/// longer than 255 octets" may go to a peer known to support the RFC; "it
/// SHOULD NOT be longer than 128 octets" otherwise, and the peers are not
/// known).
pub const MAX_MESSAGE_BYTES: usize = 128;

/// A reason for the shutdown that fits an RFC 9003 Shutdown Communication.
///
/// Peers log it, often to syslog. RFC 9003 §6 warns that a crafted one "might
/// be formatted by receiving systems in a way to make them appear as
/// additional syslog messages", so control characters (a line break among them)
/// are refused here rather than sent.
///
/// Both `[daemon] shutdown_message` and each `[[peers]] shutdown_message` are
/// this type, so a value that breaks either rule is refused when the file (or
/// the sidecar) is read, never cut or sent as given (issue #341).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ShutdownMessage(String);

/// Why a string is not a [`ShutdownMessage`].
#[derive(Debug, PartialEq, Eq)]
pub enum MessageError {
    TooLong(usize),
    ControlCharacter,
}

impl fmt::Display for MessageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong(bytes) => write!(
                f,
                "shutdown_message is {bytes} bytes; RFC 9003 §3 says to send no more than \
                 {MAX_MESSAGE_BYTES}"
            ),
            Self::ControlCharacter => {
                f.write_str("shutdown_message must not contain control characters (RFC 9003 §6)")
            }
        }
    }
}

impl TryFrom<String> for ShutdownMessage {
    type Error = MessageError;

    fn try_from(text: String) -> Result<Self, MessageError> {
        if text.len() > MAX_MESSAGE_BYTES {
            Err(MessageError::TooLong(text.len()))
        } else if text.chars().any(char::is_control) {
            Err(MessageError::ControlCharacter)
        } else {
            Ok(Self(text))
        }
    }
}

impl From<ShutdownMessage> for String {
    fn from(message: ShutdownMessage) -> Self {
        message.0
    }
}

impl ShutdownMessage {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The reason to send one peer: its own `shutdown_message` if it has one, else
/// the daemon's.
#[must_use]
pub fn reason_for<'a>(
    peer: Option<&'a ShutdownMessage>,
    daemon: Option<&'a ShutdownMessage>,
) -> Option<&'a str> {
    peer.or(daemon).map(ShutdownMessage::as_str)
}

/// What to tell a session, in order: the Cease (or, in `retain`, the stop for a
/// restart that may close without it), then the end of the session task.
///
/// [`SessionCommand::Retire`] makes the task write the NOTIFICATION, report it
/// ended and then say it is gone ([`SessionEvent::Retired`]) once the closing
/// connection has written it or given up, which is how the daemon knows which.
/// When no NOTIFICATION was sent, it says none was owed.
///
/// [`SessionEvent::Retired`]: ironbgp_session::transport::SessionEvent::Retired
#[must_use]
pub fn closing_commands(mode: ShutdownMode, reason: Option<&str>) -> [SessionCommand; 2] {
    let cease = NotificationMessage {
        error: NotificationError::Cease(CeaseError::AdministrativeShutdown),
        data: reason.map(encode_shutdown_message).unwrap_or_default(),
    };
    let first = match mode {
        ShutdownMode::Withdraw => SessionCommand::HardStop(cease),
        ShutdownMode::Retain => SessionCommand::StopForRestart(cease),
    };
    [first, SessionCommand::Retire]
}

/// What to tell a session when a required task was lost (ADR-120): the stop for
/// a restart, so that a Graceful Restart peer keeps our routes as it would if
/// the connection just died.
///
/// The Cease has subcode 0. RFC 4271 §4.5: "If no appropriate Error Subcode is
/// defined, then a zero (Unspecific) value is used", and none of RFC 4486's
/// says that the speaker failed. "Administrative Shutdown" would be untrue, and
/// is one of those after which RFC 4486 §4 recommends that the peer damp its
/// retries. The operator's `shutdown_message` explains a stop the operator
/// asked for, so it is not sent.
#[must_use]
pub fn commands_after_a_loss() -> [SessionCommand; 2] {
    let cease = NotificationMessage {
        error: NotificationError::Cease(CeaseError::Unknown(0)),
        data: vec![],
    };
    [
        SessionCommand::StopForRestart(cease),
        SessionCommand::Retire,
    ]
}

#[cfg(test)]
mod tests {
    use ironbgp_session::message::{BgpMessage, decode_shutdown_message};

    use super::*;

    #[test]
    fn the_deadline_is_one_to_three_hundred_seconds() {
        assert!(ShutdownDeadline::try_from(0).is_err());
        assert!(ShutdownDeadline::try_from(MAX_DEADLINE_SECS + 1).is_err());
        assert_eq!(
            ShutdownDeadline::try_from(1).unwrap().total(),
            Duration::from_secs(1)
        );
        assert_eq!(
            ShutdownDeadline::try_from(MAX_DEADLINE_SECS)
                .unwrap()
                .total(),
            Duration::from_secs(300)
        );
        assert_eq!(
            ShutdownDeadline::default().total(),
            Duration::from_secs(5),
            "below a container runtime's ten seconds"
        );
    }

    #[test]
    fn sessions_get_half_of_the_deadline() {
        let deadline = ShutdownDeadline::try_from(10).unwrap();
        assert_eq!(deadline.sessions_budget(), Duration::from_secs(5));
    }

    #[test]
    fn the_message_is_the_most_rfc_9003_asks_to_send() {
        assert!(ShutdownMessage::try_from("x".repeat(MAX_MESSAGE_BYTES)).is_ok());
        assert_eq!(
            ShutdownMessage::try_from("x".repeat(MAX_MESSAGE_BYTES + 1)),
            Err(MessageError::TooLong(MAX_MESSAGE_BYTES + 1))
        );
        // Bytes, not characters: RFC 9003 §2 counts octets.
        assert!(ShutdownMessage::try_from("é".repeat(65)).is_err());
        assert!(ShutdownMessage::try_from("é".repeat(64)).is_ok());
    }

    /// RFC 9003 §6: a line break in what a peer logs can forge a log line.
    #[test]
    fn the_message_cannot_forge_a_log_line() {
        for text in ["a\nb", "a\rb", "a\0b", "a\x1b[31mb"] {
            assert_eq!(
                ShutdownMessage::try_from(text.to_string()),
                Err(MessageError::ControlCharacter),
                "{text:?}"
            );
        }
    }

    #[test]
    fn a_peers_own_reason_is_sent_before_the_daemons() {
        let daemon = ShutdownMessage::try_from("maintenance".to_string()).unwrap();
        let peer = ShutdownMessage::try_from("peer".to_string()).unwrap();
        assert_eq!(reason_for(Some(&peer), Some(&daemon)), Some("peer"));
        assert_eq!(reason_for(Some(&peer), None), Some("peer"));
        assert_eq!(reason_for(None, Some(&daemon)), Some("maintenance"));
        assert_eq!(reason_for(None, None), None);
    }

    fn cease_of(command: &SessionCommand) -> &NotificationMessage {
        match command {
            SessionCommand::HardStop(n) | SessionCommand::StopForRestart(n) => n,
            other => panic!("not a NOTIFICATION command: {other:?}"),
        }
    }

    /// RFC 4486 §4: Cease / Administrative Shutdown, with RFC 9003 §2's length
    /// byte and UTF-8 text.
    #[test]
    fn the_notification_is_an_administrative_shutdown_with_the_reason() {
        for mode in [ShutdownMode::Withdraw, ShutdownMode::Retain] {
            let [first, second] = closing_commands(mode, Some("upgrade, back soon"));
            let cease = cease_of(&first);
            assert_eq!(
                cease.error,
                NotificationError::Cease(CeaseError::AdministrativeShutdown)
            );
            assert_eq!(cease.data[0] as usize, "upgrade, back soon".len());
            assert_eq!(
                decode_shutdown_message(&cease.data).as_deref(),
                Some("upgrade, back soon")
            );
            assert!(matches!(second, SessionCommand::Retire));
        }
    }

    #[test]
    fn without_a_reason_the_cease_carries_no_data() {
        let [first, _] = closing_commands(ShutdownMode::Withdraw, None);
        assert!(cease_of(&first).data.is_empty());
    }

    /// RFC 8538 §3.1/§4: only a Hard Reset has an "N"-capable peer drop our
    /// routes; a plain NOTIFICATION has it keep them. RFC 4724 §4/§4.2: a
    /// Graceful Restart peer without "N" keeps them only if there is no
    /// NOTIFICATION. `Withdraw` asks for the Hard Reset (the session decides
    /// whether "N" was exchanged), `Retain` for the stop for a restart (the
    /// session decides whether to send the Cease at all; see
    /// `ironbgp-session`'s `stop_for_restart` tests for the matrix).
    #[test]
    fn withdraw_asks_for_a_hard_reset_and_retain_for_a_restart() {
        let [withdraw, _] = closing_commands(ShutdownMode::Withdraw, None);
        let [retain, _] = closing_commands(ShutdownMode::Retain, None);
        assert!(matches!(withdraw, SessionCommand::HardStop(_)));
        assert!(matches!(retain, SessionCommand::StopForRestart(_)));
    }

    /// ADR-120: RFC 4271 §4.5's Unspecific subcode, and never a Hard Reset, which
    /// has a peer drop our routes (RFC 8538 §3.2).
    #[test]
    fn after_a_loss_the_session_stops_for_a_restart_with_an_unspecific_cease() {
        let [first, second] = commands_after_a_loss();
        let SessionCommand::StopForRestart(cease) = first else {
            panic!("{first:?}");
        };
        // RFC 4271 §4.1 and §4.5: the marker and length (18 octets), type 3,
        // then the code, the subcode and the data.
        let encoded = BgpMessage::Notification(cease).encode();
        assert_eq!(encoded[18..], [3, 6, 0]);
        assert!(matches!(second, SessionCommand::Retire));
        assert_eq!(Ending::TaskLost.mode(), ShutdownMode::Retain);
    }

    #[test]
    fn after_a_loss_the_deadline_is_short_and_no_longer_than_a_stops() {
        let after = |secs| {
            ShutdownDeadline::try_from(secs)
                .unwrap()
                .after_a_loss()
                .total()
        };
        assert_eq!(after(1), Duration::from_secs(1));
        assert_eq!(after(300), Duration::from_secs(2));
    }

    #[test]
    fn modes_are_read_by_name() {
        #[derive(Deserialize)]
        struct T {
            mode: ShutdownMode,
        }
        for (name, expected) in [
            ("withdraw", ShutdownMode::Withdraw),
            ("retain", ShutdownMode::Retain),
        ] {
            let t: T = toml::from_str(&format!("mode = \"{name}\"")).unwrap();
            assert_eq!(t.mode, expected);
            assert_eq!(expected.to_string(), name);
        }
        assert!(toml::from_str::<T>("mode = \"drain\"").is_err());
    }
}
