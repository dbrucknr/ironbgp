//! BGP TCP transport.
//!
//! Wires the [`crate::framing::BgpCodec`] and [`crate::fsm::Fsm`] together
//! over a real TCP connection. Call [`spawn`] to start a session task and
//! interact with it via the returned [`SpawnedSessionHandle`], which
//! implements the [`SessionHandle`] trait.
//!
//! # Timer supervision and backpressure
//!
//! The session task waits in exactly one place; writing, emitting events and
//! arming timers never block. So the RFC 4271 and RFC 9687 timers keep running
//! however much input is ready, whether or not the peer is reading and whether
//! or not events are being consumed:
//!
//! * overdue timers and ready input alternate (`schedule`);
//! * writes are buffered and flushed alongside everything else (`link`);
//! * events that do not fit the channel are held in order, and the peer is not
//!   read while any are held (`outbox`).

#[cfg(test)]
mod candidate_idle_tests;
mod drains;
mod failure_log;
mod jitter;
#[cfg(test)]
mod late_dial_tests;
mod line_budget;
mod link;
pub mod listener;
mod malformed_log;
mod outbox;
#[cfg(test)]
mod prop_tests;
pub(crate) mod refusal_log;
mod schedule;
mod shutdown_log;
mod sink;
pub mod tcp_md5;
pub mod ttl;
// Every test that drives the kernel's TTL options is Linux-only; elsewhere the
// shared helpers are unused (#519).
#[cfg(test)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]
mod ttl_tests;

use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::time::Duration;

use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{Instant, Sleep};
use tracing::Instrument as _;

use crate::framing::FramingError;
pub use crate::fsm::{
    ConnectionRecord, InvalidSendHoldTime, SendHoldTime, SendProgress, SessionUpdates,
    UpdateSender, UpdatesWritten,
};
use crate::fsm::{
    Fsm, FsmConfig, FsmInput, FsmOutput, RequiredCapability, SessionInfo, UpdateRecovery,
};
use crate::message::{
    AsnWidth, BgpMessage, Capability, CeaseError, DecodeFailureClass, MessageSizeLimit,
    NotificationError, NotificationMessage, OpenMessage, OpenMsgError, UpdateMessage,
};

use crate::fsm::{Damping, refuses_retry};
pub use crate::fsm::{IdleHoldPolicy, MIN_IDLE_HOLD_TIME};

pub use drains::CloseDrains;
use failure_log::{Failure, FailureLog};
pub use jitter::TimerJitter;
pub use link::{Acknowledged, BgpReader, BgpTransport, BgpWriter, MessagesWritten};
use link::{CloseStep, FramedBgpTransport, Link, Outbound, ready_now};
use malformed_log::MalformedLog;
use outbox::Outbox;
use refusal_log::{Refusal, RefusalLog, warn_or_debug};
use schedule::{
    CLOSE_FLUSH_TIMEOUT, Deadlines, EventBacklogLimit, HoldGrace, Timer, Turns, WriteBatch,
};
use shutdown_log::log_shutdown_communication;

/// Capacity of each session's outbound UPDATE queue ([`UpdateSender`]).
///
/// A full queue is back-pressure, not a fault: the sender waits for room
/// (see [`UpdateSender`]). A peer that stops reading altogether is closed by
/// the RFC 9687 `SendHoldTimer`.
///
/// Small on purpose. The queue is a FIFO: a change made during a table dump
/// (a block) waits behind every UPDATE already in it, and while the peer
/// reads slower than the daemon writes it is full. 16 UPDATEs of 4,096
/// octets are some 64 KiB, the same as the kernel is left to hold
/// (`link::NOTSENT_LOWAT`), which keeps the connection busy between two
/// pumps; the rest of the dump waits in the daemon, where changes take turns
/// with it. At 256 a 3M-route dump to a reading-bound receiver kept a mid-dump
/// change some 0.5 s (p50) to 3.9 s (p99) from the wire, with the kernel's
/// own unbounded buffer. At 30 ms round-trip time this depth did not slow the
/// dump (ADR-022, amendment).
///
/// It bounds messages, not octets. To a peer with Extended Messages (RFC 8654)
/// 16 UPDATEs may be up to 1 MiB, and are some 330 KB in a dump of /32s (#786).
pub const UPDATE_CHANNEL: usize = 16;

/// How long to wait for a staged, not-yet-validated second (collision
/// candidate) connection to send its OPEN before giving up on it and
/// leaving the existing connection undisturbed.
///
/// RFC 4271 §6.8 doesn't specify a value for this — it's a project-level
/// resource-exhaustion guard, not a protocol requirement. Mirrors the FSM's
/// own `OPEN_HOLD_TIMER` (240s) for symmetry: this is the same "how long do
/// we wait for a peer's OPEN" question, just applied to a second,
/// unconfirmed connection instead of the primary one.
const COLLISION_CANDIDATE_OPEN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(240);

/// While a message is unacknowledged, the session asks the transport what
/// the peer has acknowledged this often ([`SendProgress`], ADR-125), and at
/// least [`SEND_HOLD_CHECKS`] times per `SendHoldTime`. One system call for a
/// session with something outstanding, none for an idle one.
const PROGRESS_CHECK: Duration = Duration::from_secs(2);

/// How often, at least, per `SendHoldTime` the session asks what the peer has
/// acknowledged while a message is not (ADR-067). A message's acknowledgement
/// is then seen at most `SendHoldTime / SEND_HOLD_CHECKS` after it arrives, so
/// a peer whose window closes is closed at most
/// `SendHoldTime × (1 + 1 / SEND_HOLD_CHECKS)` after it took its last message:
/// 540 s at the default 480 s, and 482 s with [`PROGRESS_CHECK`].
///
/// Latency, not correctness: at any value the timer expires only when a
/// fresh look finds no message acknowledged since the last restart, so a
/// peer that takes a message within every `SendHoldTime` is never closed.
const SEND_HOLD_CHECKS: u32 = 8;

/// Which side initiated a TCP connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectionOrigin {
    Outbound,
    Inbound,
}

/// The local/peer IP addresses and initiator of one TCP connection, used to
/// test RFC 4271 §6.8's actual collision definition.
///
/// RFC 4271 §6.8 (quoted verbatim): "If the source IP address used by one
/// of these connections is the same as the destination IP address used by
/// the other, and the destination IP address used by the first connection
/// is the same as the source IP address used by the other, connection
/// collision has occurred." Deliberately IP-address-only, no ports: BGP's
/// own asymmetry (one side always dials the peer's listening port 179; the
/// other's local port is an OS-assigned ephemeral one) means a port-inclusive
/// comparison would essentially never match a genuine collision.
///
/// Translating "source"/"destination" to what `TcpStream::local_addr()` /
/// `peer_addr()` actually report takes care: those two calls always report
/// "my end" / "their end" symmetrically, regardless of which side dialed —
/// they are *not* source/destination in the RFC's packet-direction sense.
/// For an outbound connection, local = source and peer = destination. For
/// an inbound (accepted) one, local = destination and peer = source (the
/// direction is reversed, precisely because the socket API doesn't care who
/// initiated). Substituting that mapping into the RFC's own check — one
/// outbound connection and one inbound connection — reduces to: **the same**
/// local IP, **the same** peer IP, and opposite `origin`. All three are
/// necessary:
/// - Same local/peer alone (ignoring origin) also matches two *inbound*
///   connections from the same peer, which is not a collision under the
///   RFC's definition (no connection we dialed is involved at all).
/// - Opposite origin alone (ignoring endpoints) also matches a multihomed
///   local speaker's outbound dial from address A colliding with an
///   unrelated inbound connection that happens to land on a *different*
///   local address C — same peer, but not a reversed pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ConnectionIdentity {
    local: IpAddr,
    peer: IpAddr,
    origin: ConnectionOrigin,
}

impl ConnectionIdentity {
    fn is_reversed_pair_with(self, other: ConnectionIdentity) -> bool {
        self.local == other.local && self.peer == other.peer && self.origin != other.origin
    }
}

/// Captures a `TcpStream`'s local/peer IP addresses and pairs them with
/// `origin`. `None` if either address lookup fails (should not happen for a
/// connected socket, but this is used purely for the RFC 4271 §6.8 collision
/// check, not correctness-load-bearing elsewhere — treat a lookup failure
/// the same as "identity unknown," which conservatively fails the
/// reversed-pair check).
fn connection_identity(stream: &TcpStream, origin: ConnectionOrigin) -> Option<ConnectionIdentity> {
    Some(ConnectionIdentity {
        local: stream.local_addr().ok()?.ip(),
        peer: stream.peer_addr().ok()?.ip(),
        origin,
    })
}

/// Which rule a staged candidate is being evaluated under — fixed at the
/// moment it's staged (see `stage_collision_candidate`), not re-derived from
/// the primary's state whenever the candidate happens to be resolved.
///
/// The primary can move through several states between a candidate being
/// staged and that candidate finishing its own OPEN handshake (e.g. an
/// `OpenConfirm`-staged candidate might not validate until the primary has
/// already reached `Established`). Re-deriving "why was this staged" from
/// whatever the primary's state happens to be *later* silently reinterprets
/// the candidate: an RFC 4271 §6.8 collision candidate staged while the
/// primary was mid-handshake must never be treated as an RFC 4724 §4.2 GR
/// reconnect just because the primary went on to reach `Established`+GR in
/// the meantime — GR renegotiating after staging doesn't retroactively make
/// the candidate a GR reconnect, and adopting it that way would displace a
/// healthy, just-established primary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CollisionPurpose {
    /// Staged while the primary was `OpenSent`/`OpenConfirm` — RFC 4271
    /// §6.8. Requires a genuine reversed TCP pair.
    Collision,
    /// Staged while the primary was `Established` with GR negotiated — RFC
    /// 4724 §4.2. Not gated on the reversed-pair check.
    GracefulRestart,
}

/// A second connection staged while resolving a potential RFC 4271 §6.8
/// collision or RFC 4724 §4.2 GR override: an inbound connection accepted
/// while `link` already holds one, or this session's own outbound dial when
/// it completes after an inbound connection was adopted (issue #364; see
/// `handle_dial_result`). `identity.origin` says which.
///
/// Or the session's own first connection, once the second one had the peer's
/// OPEN before it (`swap_with_candidate`, #791).
///
/// `open` is `None` until the candidate has sent (and had validated) its
/// own OPEN message, and what becomes of it is then settled at once: it is
/// adopted, closed, or changes places with a connection still in `OpenSent`.
/// RFC 4271 §6.8 has nothing to decide against that one: it examines
/// connections in `OpenConfirm`, and one in `OpenSent` only "if [the
/// implementation] knows the BGP Identifier of the peer by means outside of
/// the protocol", which this one does not.
///
/// `sent_open` is the OPEN this session sent on the candidate when it was
/// staged, for a `Collision`-purpose candidate (issues #364 review, #366).
/// RFC 4271 §8.2.1 instantiates a state machine "for each incoming
/// connection", and in Connect or Active that machine answers Event 16 or 17
/// by "send[ing] an OPEN message to its peer". §6.8 then resolves the
/// collision "Upon receipt of an OPEN message". If the candidate stayed
/// silent until adopted, two speakers that each hold the other's connection
/// as a candidate would each wait for an OPEN the other withholds. A
/// `GracefulRestart`-purpose candidate is not sent one (see
/// `stage_collision_candidate`).
///
/// `failure_counted` is whether the session's own connection failed while this
/// candidate waited, and damping counted it. If the candidate is adopted, that
/// failure was the loss of a duplicate and is taken back
/// (`Damping::attempt_goes_on`, #611, #647). It goes with the candidate
/// otherwise, and the failure stays counted.
struct CollisionCandidate<T: BgpTransport> {
    link: Link<T>,
    identity: ConnectionIdentity,
    open: Option<OpenMessage>,
    purpose: CollisionPurpose,
    sent_open: Option<OpenMessage>,
    failure_counted: bool,
}

/// Cease with `subcode`: the NOTIFICATION that closes a candidate this side
/// decides not to keep.
fn cease(subcode: CeaseError) -> NotificationMessage {
    NotificationMessage {
        error: NotificationError::Cease(subcode),
        data: vec![],
    }
}

/// How long a message received on the session's connection may be, while the
/// session is in `state` and `local` is the capability set its OPEN carries.
///
/// RFC 8654 §6: "if the receiver has advertised the BGP Extended Message
/// Capability, this document raises that limit to 65,535", and §4: an
/// implementation that advertises it "MUST be capable of receiving a message
/// with a length up to and including 65,535 octets". Advertising is sending
/// the OPEN, which RFC 4271 §8.2.2 does on entering `OpenSent`: no part of
/// either RFC waits for the peer's OPEN or KEEPALIVE. So from `OpenSent` on, a
/// premature UPDATE that fits the advertised limit reaches the FSM, and gets
/// the FSM Error RFC 6608 §4 requires rather than Bad Message Length (#545).
/// In Idle, Connect and Active no OPEN has gone out on the connection, and
/// RFC 8654 §5: a speaker that has not advertised the capability "MUST NOT
/// accept a BGP Extended Message".
///
/// OPEN and KEEPALIVE keep 4,096 octets whatever this returns (RFC 8654 §4;
/// `message/header.rs`).
pub(crate) fn receive_limit(state: crate::fsm::State, local: &[Capability]) -> MessageSizeLimit {
    use crate::fsm::State;
    match state {
        State::OpenSent | State::OpenConfirm | State::Established => {
            MessageSizeLimit::advertised_by(local)
        }
        State::Idle | State::Connect | State::Active => MessageSizeLimit::Standard,
    }
}

// ── SessionHandle trait ───────────────────────────────────────────────────────

/// Caller-facing interface for controlling a running BGP session.
///
/// The trait abstracts over both the real TCP-backed session ([`SpawnedSessionHandle`]
/// returned by [`spawn`]) and test doubles so that the daemon event loop can be
/// driven in unit tests without opening real TCP connections.
///
/// All methods mirror those on [`SpawnedSessionHandle`]; see the struct-level
/// docs there for full semantics.
pub trait SessionHandle: Send + 'static {
    /// Signal the session to begin its TCP connect / FSM start sequence.
    fn start(&self) -> impl Future<Output = ()> + Send + '_;

    /// Receive the next [`SessionEvent`] from the session.
    ///
    /// Returns `None` when the session task has exited and no further events
    /// will arrive.
    fn next_event(&mut self) -> impl Future<Output = Option<SessionEvent>> + Send + '_;

    /// Clone the command sender the event loop stops or resets the session
    /// with.
    fn stop_sender(&self) -> mpsc::Sender<SessionCommand>;

    /// Clone the command sender for delivering an accepted inbound TCP
    /// connection to this session (RFC 4271 §6.8 collision detection).
    fn incoming_sender(&self) -> mpsc::Sender<SessionCommand>;

    /// Send a ROUTE-REFRESH request to the peer for the given address family
    /// (RFC 2918). The peer will re-advertise all routes for that AFI/SAFI.
    ///
    /// Silently ignored if the session is not currently established or if the
    /// command channel is full.
    fn send_route_refresh(
        &self,
        rr: crate::message::RouteRefreshMessage,
    ) -> impl Future<Output = ()> + Send + '_;

    /// Set the capabilities to advertise once the session has been
    /// Established; see [`SessionCommand::SetReconnectCapabilities`].
    fn set_reconnect_capabilities(
        &self,
        caps: Vec<crate::message::Capability>,
    ) -> impl Future<Output = ()> + Send + '_;
}

// ── Public API ────────────────────────────────────────────────────────────────

/// RFC 4271 §8.1 recommended default `ConnectRetry` interval.
pub const DEFAULT_CONNECT_RETRY_TIME: std::time::Duration = std::time::Duration::from_secs(120);

/// The shortest time the session waits on its `ConnectRetry` timer, whatever
/// [`SessionConfig::connect_retry_time`] says.
///
/// Every failure starts the timer again, so without a floor a zero or tiny
/// interval makes a peer that keeps refusing the session into a busy loop of
/// dials. RFC 4271 §8.2.2: the value "is a local matter, but it SHOULD be
/// sufficiently large to allow TCP initialization."
pub const MIN_CONNECT_RETRY_TIME: std::time::Duration = std::time::Duration::from_secs(1);

/// The shortest time the session waits on its `KeepaliveTimer`, whatever the
/// jitter. RFC 4271 §4.4: "KEEPALIVE messages MUST NOT be sent more frequently
/// than one per second." With a negotiated `HoldTime` of 3 to 5 s the interval
/// is 1 s already, so it gets no jitter.
const MIN_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(1);

/// Configuration for a BGP session.
#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub local_as: u32,
    pub local_bgp_id: Ipv4Addr,
    /// Proposed hold time in seconds (`0` to disable; otherwise ≥ 3).
    pub hold_time: u16,
    /// RFC 4271 §8.1 `ConnectRetry` timer interval.  Use
    /// [`DEFAULT_CONNECT_RETRY_TIME`] for the RFC-recommended 120 s default.
    /// It paces dials in Connect and Active only: a session in Idle starts
    /// again on the `IdleHoldTimer` (`idle_hold`). A value below
    /// [`MIN_CONNECT_RETRY_TIME`] is raised to it. Each wait is this value less
    /// up to a quarter ([`TimerJitter`]), and never below the minimum.
    pub connect_retry_time: std::time::Duration,
    /// How long the session stays in Idle before it starts again by itself
    /// after a failure (RFC 4271 §8.1.1 `IdleHoldTime`, with
    /// `DampPeerOscillations`), and RFC 4486 §4's bound on consecutive
    /// retries. [`IdleHoldPolicy::default`] restarts after 1 s, doubling for a
    /// peer that keeps failing, up to 60 s.
    pub idle_hold: IdleHoldPolicy,
    /// RFC 9687 `SendHoldTime`: how long the session stays up when no BGP
    /// message can be sent to the peer. [`SendHoldTime::default`] is the
    /// RFC-recommended greater of 8 minutes and twice the negotiated hold
    /// time.
    pub send_hold_time: SendHoldTime,
    /// Capabilities advertised in the OPEN message. Left out of one OPEN after
    /// the peer refuses the parameter that carries them, where that is safe
    /// (RFC 5492 §3).
    pub capabilities: Vec<Capability>,
    /// Capabilities the peer MUST advertise. See
    /// [`FsmConfig::required_capabilities`]. Empty by default.
    pub required_capabilities: Vec<RequiredCapability>,
    /// Expected peer AS. `None` accepts any AS.
    pub peer_as: Option<u32>,
    /// Whether the peer is a fellow BGP confederation Member-AS (RFC 5065).
    /// See [`crate::fsm::FsmConfig::confederation_member`].
    pub confederation_member: bool,
    /// AS number placed in the OPEN message's `my_as` field and the
    /// `FourByteAsn` capability sent to this peer. See
    /// [`crate::fsm::FsmConfig::public_as`].
    pub public_as: u32,
    /// Address (IP + port) of the remote BGP peer.
    pub peer_addr: SocketAddr,
    /// RFC 2385 TCP MD5 authentication for this peer. When set, the outbound
    /// socket gets the key before `connect()`, so the kernel signs every
    /// segment and drops unsigned or wrongly signed ones. The peer must use
    /// the same key or the session will not establish. If the host cannot
    /// enforce the key, the connection is refused unless the policy is
    /// [`Md5Enforcement::BestEffort`](tcp_md5::Md5Enforcement::BestEffort).
    /// `None` disables TCP MD5.
    pub tcp_md5: Option<tcp_md5::TcpMd5Auth>,
    /// The IP TTL (hop limit) the connection is sent with and the lowest it
    /// accepts: eBGP multihop or RFC 5082 GTSM. Applied to the outbound
    /// socket before `connect()` and to an accepted connection before any of
    /// it is read or written; a connection it cannot be applied to is not
    /// used. [`ttl::SessionTtl::OsDefault`] (the `Default`) changes nothing.
    pub ttl: ttl::SessionTtl,
    /// Owns the connection this session is still closing once it has retired
    /// ([`SessionCommand::Retire`]), until the peer ends its side or the close
    /// deadline passes. A caller that must not end the process before then,
    /// such as a daemon shutting down, gives every session the same one and
    /// waits on it ([`CloseDrains::wait`]). [`CloseDrains::default`] for a
    /// caller that does not wait: the drain is bounded either way.
    pub close_drains: CloseDrains,
}

/// Commands sent to a running session via [`SessionHandle`].
#[derive(Debug)]
pub enum SessionCommand {
    /// Begin the TCP connect / FSM start sequence.
    Start,
    /// Operator stop (RFC 4271 §8.1.2 `ManualStop`): send CEASE/Administrative
    /// Shutdown, drop the connection, and stay down until [`Self::Start`].
    ///
    /// To reset a session that should come back, use [`Self::AutomaticStop`].
    Stop,
    /// Like `Stop`, with a caller-chosen NOTIFICATION (e.g. an RFC 9003
    /// shutdown message, or CEASE/Maximum Number of Prefixes Reached). The
    /// session stays down until [`Self::Start`], whatever state it was in. See
    /// [`FsmInput::NotificationToSend`].
    Notification(crate::message::NotificationMessage),
    /// Like [`Self::Notification`], for a caller that is discarding what it
    /// learned from the peer and wants the peer to do the same, such as on
    /// removing it.
    ///
    /// If both speakers set the RFC 8538 "N" bit on the last established
    /// session, the NOTIFICATION is sent inside a Cease / Hard Reset (§3.1),
    /// since any other would have the peer retain our routes (§4). Otherwise it
    /// is sent as given. The session decides, from the OPENs it exchanged, so a
    /// caller need not know whether the session is up.
    HardStop(crate::message::NotificationMessage),
    /// Like [`Self::Notification`], for a caller that is stopping for a
    /// planned restart and wants the peer to keep our routes as stale for it,
    /// such as a daemon shutting down with its routes retained.
    ///
    /// Where the last established session negotiated Graceful Restart (our
    /// OPEN listed a family, with a non-zero Restart Time, and the peer's
    /// carried the capability) and the RFC 8538 "N" bit was **not** exchanged,
    /// the session closes the TCP connection **without sending any
    /// NOTIFICATION** ([`FsmInput::CloseWithoutNotification`]): RFC 4724 §4
    /// has such a peer flush on any NOTIFICATION, and retain on a TCP failure
    /// (§4.2). Otherwise the NOTIFICATION is sent as given, which a peer that
    /// exchanged "N" treats as "Graceful" (RFC 8538 §3, §4). The session
    /// decides, from the OPENs it exchanged, as for [`Self::HardStop`].
    /// Before any session has been established the NOTIFICATION is sent.
    ///
    /// Either way the session stays down until [`Self::Start`], and an
    /// Established session reports [`TerminationReason::OperatorStop`]. A
    /// [`SessionEvent::Retired`] that follows reports
    /// [`NotificationDelivery::NotOwed`] when nothing was sent.
    StopForRestart(crate::message::NotificationMessage),
    /// Reset one Established session on the caller's own authority: send the
    /// NOTIFICATION, drop the connection, and reconnect after the
    /// `IdleHoldTimer` ([`SessionConfig::idle_hold`]).
    ///
    /// `session` names the session by its UPDATE queue, the
    /// [`SessionUpdates::sender`] of its [`SessionEvent::Established`]. The
    /// queue is closed when that session ends, and the command is then
    /// ignored: a caller acts on events it may have read late, and what it
    /// learned from one connection is no reason to drop the next (issue
    /// #173). So it is never applied before Established, although
    /// [`FsmInput::AutomaticStop`] is defined there: a connection still being
    /// set up is always a later one than any session that can be named.
    ///
    /// For RFC 4271 §8.1.2 `AutomaticStop` conditions that should be retried
    /// and UPDATE errors the caller detects (§8.2.2 Event 28). To keep the
    /// session down, as after a maximum-prefix limit, use
    /// [`Self::Notification`]. See [`FsmInput::AutomaticStop`].
    AutomaticStop {
        session: UpdateSender,
        notification: crate::message::NotificationMessage,
    },
    /// An inbound TCP connection from this peer was accepted by the daemon's
    /// BGP listener.  The session applies RFC 4271 §6.8 collision detection
    /// and either adopts the incoming connection or discards it.
    IncomingConnection(TcpStream),
    /// Send a ROUTE-REFRESH message to the peer for the given AFI/SAFI (RFC 2918).
    ///
    /// Instructs the peer to re-advertise all routes for the address family
    /// without resetting the session. Silently dropped if the session is not in
    /// `Established` state or if no transport is available.
    RouteRefresh(crate::message::RouteRefreshMessage),
    /// Set the capabilities advertised in every OPEN sent after the session
    /// has first reached Established. Until then, including after attempts
    /// that fail, [`SessionConfig::capabilities`] is sent. The current
    /// session's OPEN and negotiation are not affected.
    ///
    /// For what differs between a speaker's first session and a later one,
    /// such as the RFC 4724 §3 Restart State and Forwarding State bits. The
    /// session switches sets itself, so the first OPEN after an Established
    /// session carries the new one even when no consumer has yet seen that
    /// session end, as when RFC 4724 §4.2 replaces it with an incoming
    /// connection. Send it before [`Self::Start`].
    SetReconnectCapabilities(Vec<crate::message::Capability>),
    /// Replace [`SessionConfig::capabilities`], the set sent in every OPEN
    /// until the session has first been Established, for a caller that
    /// decides it only after spawning the session, such as the Forwarding
    /// State bit of a session held until its routes are complete (RFC 4724
    /// §3, §4.1). Send it before [`Self::Start`].
    ///
    /// Applied only while the session is Idle and has never been
    /// Established: an OPEN already sent, and what it negotiates, never
    /// change, and once Established the set given with
    /// [`Self::SetReconnectCapabilities`] applies. Ignored otherwise, with a
    /// warning.
    SetCapabilities(Vec<crate::message::Capability>),
    /// Stop as [`Self::Stop`] does, then end the session task for good, however
    /// many command senders are still alive. For a caller that is discarding
    /// the session, such as on removing the peer.
    ///
    /// The task first delivers what it still owes: a queued NOTIFICATION, and
    /// any events not yet taken, including the
    /// [`SessionEvent::Terminated`] of an Established session. It then emits
    /// [`SessionEvent::Retired`] and closes the event stream, so the consumer
    /// must keep calling [`SessionHandle::next_event`] until it returns
    /// `None`. Commands sent after this one are not acted on.
    Retire,
}

/// Why a BGP session was torn down.
///
/// Used by the daemon to decide whether to retain stale routes from the peer
/// during the peer's Graceful Restart window (RFC 4724 §4.2, RFC 8538).
///
/// RFC 4724 §4: "the normal BGP procedures MUST be followed when the TCP
/// session terminates due to the sending or receiving of a BGP NOTIFICATION
/// message." RFC 8538 §4 lets speakers that exchanged the "N" bit retain
/// routes then too, unless the NOTIFICATION is a Hard Reset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminationReason {
    /// The TCP session ended and this side neither received nor generated a
    /// NOTIFICATION. RFC 4724 §4.2 retention applies to a GR-capable peer.
    Unclean,
    /// The peer sent a NOTIFICATION.
    ///
    /// A malformed one counts, carrying only what could be read of it (see
    /// [`DecodeFailureClass::Notification`]).
    ///
    /// RFC 8538: when both sides have negotiated the N-bit in their
    /// `GracefulRestart` capability, the daemon MUST still retain stale routes
    /// unless the notification is `CEASE`/`HardReset` (subcode 9).  The daemon
    /// inspects the carried message to make that determination.
    Notification(crate::message::NotificationMessage),
    /// This side detected a condition, generated this NOTIFICATION and reset
    /// the session: Hold Timer expiry, a message header, UPDATE or Finite
    /// State Machine error, or [`SessionCommand::AutomaticStop`].
    ///
    /// Reported whether or not the NOTIFICATION could be written. RFC 8538 §4:
    /// "The BGP speaker generating the BGP NOTIFICATION message MUST also
    /// follow the rules for the Receiving Speaker."
    NotificationSent(crate::message::NotificationMessage),
    /// The caller stopped the session to keep it down:
    /// [`SessionCommand::Stop`], [`SessionCommand::Notification`],
    /// [`SessionCommand::HardStop`], [`SessionCommand::StopForRestart`] or
    /// [`SessionCommand::Retire`].  Always flushes routes immediately.
    ///
    /// Carries the NOTIFICATION this side generated for it, whether or not it
    /// could be written; `None` if it closed the connection without one, as
    /// [`SessionCommand::StopForRestart`] may.
    OperatorStop(Option<crate::message::NotificationMessage>),
    /// The RFC 9687 `SendHoldTimer` expired: nothing could be sent to the peer.
    ///
    /// This side generated a "Send Hold Timer Expired" NOTIFICATION (which the
    /// peer may well not have received), so Graceful Restart retention applies
    /// only under RFC 8538: "The BGP speaker generating the BGP NOTIFICATION
    /// message MUST also follow the rules for the Receiving Speaker" when the
    /// N bit was exchanged.
    SendHoldTimerExpired,
}

/// Events emitted by a session to its caller.
#[derive(Debug)]
pub enum SessionEvent {
    /// The session reached Established. Contains negotiated parameters.
    Established(SessionInfo),
    /// The session was torn down (after previously being Established).
    Terminated(TerminationReason),
    /// An UPDATE message was received; forward to the RIB layer.
    RouteUpdate(UpdateMessage),
    /// The peer sent a ROUTE-REFRESH request for this address family, which
    /// our OPEN advertised. RFC 2918 §4: re-advertise to the peer "the
    /// Adj-RIB-Out of the <AFI, SAFI> carried in the message, based on its
    /// outbound route filtering policy", through the same UPDATE channel as
    /// any other advertisement. Requests that RFC 2918 §4 and RFC 7313 say to
    /// ignore never reach this event.
    RouteRefresh(ironbgp_types::AfiSafi),
    /// The session acted on [`SessionCommand::Retire`]. Always the last event,
    /// and emitted from any state: a session that never reached Established
    /// emits it without a [`Self::Terminated`]. Its command senders already
    /// report [`closed`](mpsc::Sender::is_closed).
    ///
    /// Emitted only once the connection being closed has written what it
    /// still held or has given up ([`NotificationDelivery`]), so a consumer
    /// that ends the process on seeing it does not cut the NOTIFICATION off
    /// in this task's buffer.
    ///
    /// The session has ended logically: it sends nothing more and takes no
    /// more commands. Its connection may still be closing, owned by
    /// [`SessionConfig::close_drains`] from before this event is emitted: a
    /// consumer about to end the process waits there for the peer to have
    /// had the chance to read the NOTIFICATION (ADR-058).
    Retired(NotificationDelivery),
}

/// What became of the NOTIFICATION the caller last asked a session to send
/// ([`SessionCommand::Notification`], [`SessionCommand::HardStop`] or
/// [`SessionCommand::StopForRestart`]), as reported by
/// [`SessionEvent::Retired`].
///
/// RFC 4271 §3: "The error notification mechanism used in BGP assumes that TCP
/// supports a 'graceful' close (i.e., that all outstanding data will be
/// delivered before the connection is closed)." [`Self::Written`] is the most
/// a sender can know: the bytes were handed to the local operating system. It
/// is not proof that they left the host, that the peer received them, or that
/// the peer processed the NOTIFICATION. Whether the connection then closed
/// without a reset is the business of [`CloseDrains`], which logs and counts
/// a close it could not finish (ADR-058).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationDelivery {
    /// None was owed: none was asked for, there was no connection to send it
    /// on when it was, or [`SessionCommand::StopForRestart`] closed the
    /// connection without one.
    NotOwed,
    /// Every byte queued on the connection, the NOTIFICATION last, was
    /// written to the local operating system, and the sending direction
    /// ended after it. A local write only: see above.
    Written,
    /// It could not be written in full: the write failed, the connection was
    /// lost, or the close flush timed out and the connection was reset. Also
    /// what is reported when the session cannot tell.
    NotWritten,
}

/// [`NotificationDelivery`] while the session is still working on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Farewell {
    Settled(NotificationDelivery),
    /// Queued on a connection that is still closing.
    Pending,
}

/// Caller-facing handle returned by [`spawn`].
///
/// Implements [`SessionHandle`]. The concrete type is an implementation detail;
/// callers that need to be generic over session implementations should use the
/// [`SessionHandle`] trait bound instead.
///
/// It has no UPDATE queue: each Established session has its own, handed out
/// in [`SessionEvent::Established`] ([`SessionInfo::updates`]).
pub struct SpawnedSessionHandle {
    cmd_tx: mpsc::Sender<SessionCommand>,
    event_rx: mpsc::Receiver<SessionEvent>,
}

impl SpawnedSessionHandle {
    /// Send a [`SessionCommand::Stop`] to the session.
    ///
    /// Unlike [`SessionHandle::stop_sender`], this consumes the handle and
    /// waits for the send to complete — use it for direct, one-shot teardown.
    pub async fn stop(&self) {
        let _ = self.cmd_tx.send(SessionCommand::Stop).await;
    }
}

impl SessionHandle for SpawnedSessionHandle {
    async fn start(&self) {
        let _ = self.cmd_tx.send(SessionCommand::Start).await;
    }

    async fn next_event(&mut self) -> Option<SessionEvent> {
        self.event_rx.recv().await
    }

    /// Returns a sender that can be used to stop or reset the session from
    /// outside the session task.
    ///
    /// [`SessionCommand::Stop`] is an operator stop: the session does not come
    /// back by itself. [`SessionCommand::AutomaticStop`] resets it, and it
    /// reconnects. A full UPDATE queue is not a reason for either: it means
    /// "wait for room" (see [`UpdateSender`]).
    fn stop_sender(&self) -> mpsc::Sender<SessionCommand> {
        self.cmd_tx.clone()
    }

    fn incoming_sender(&self) -> mpsc::Sender<SessionCommand> {
        self.cmd_tx.clone()
    }

    async fn send_route_refresh(&self, rr: crate::message::RouteRefreshMessage) {
        let _ = self.cmd_tx.send(SessionCommand::RouteRefresh(rr)).await;
    }

    async fn set_reconnect_capabilities(&self, caps: Vec<crate::message::Capability>) {
        let _ = self
            .cmd_tx
            .send(SessionCommand::SetReconnectCapabilities(caps))
            .await;
    }
}

/// Spawn a BGP session task and return a handle to control it.
///
/// The session starts in `Idle`. Call [`SessionHandle::start`] to initiate the
/// TCP connection. The task ends on [`SessionCommand::Retire`], or when the
/// handle and every sender cloned from it have been dropped.
#[must_use]
pub fn spawn(config: SessionConfig) -> SpawnedSessionHandle {
    let span = session_span(&config);
    let (mut session, handle) = Session::<FramedBgpTransport>::new(config);
    session.connect_factory = Some(Box::new(FramedBgpTransport::from_stream));
    tokio::spawn(session.run().instrument(span));
    handle
}

/// The log target of session lifecycle lines: a NOTIFICATION sent or received
/// and a connection that failed before Established, here, and in the daemon a
/// session reaching Established or ending. Named under `ironbgpd`, so that a filter for the daemon's crate
/// (`RUST_LOG=ironbgpd=info`) includes it; `ironbgpd`'s default filter
/// enables it at INFO (ADR-079).
pub const SESSION_LOG_TARGET: &str = "ironbgpd::session";

/// The span every line from a session's task is logged in: `session`, with the
/// peer's address and, when the configuration names one, its AS.
///
/// At ERROR level so that it is enabled whenever any line is: a span a filter
/// disables adds nothing to the lines inside it, and a WARN line that does not
/// say which peer it is about is no use (ADR-079).
#[must_use]
pub fn session_span(config: &SessionConfig) -> tracing::Span {
    tracing::error_span!(
        "session",
        peer = %config.peer_addr.ip(),
        peer_as = config.peer_as,
    )
}

/// Whether sending `n` is the end of a session this side was asked to stop,
/// or that stops in the ordinary course of things (a collision), rather than
/// an error or a limit. A Hard Reset is judged by the NOTIFICATION it carries
/// (RFC 8538 §3.1: its data is that message's code, subcode and data).
fn administrative(n: &NotificationMessage) -> bool {
    let carried = n.encapsulated().map(|(error, _)| error);
    matches!(
        carried.as_ref().unwrap_or(&n.error),
        NotificationError::Cease(
            CeaseError::AdministrativeShutdown
                | CeaseError::PeerDeconfigured
                | CeaseError::AdministrativeReset
                | CeaseError::OtherConfigurationChange
                | CeaseError::ConnectionCollisionResolution
        )
    )
}

/// Counts an Established session replaced under RFC 4724 §5's Graceful
/// Restart collision override: `ironbgp_session_gr_collision_override_total`.
fn count_gr_collision_override(peer: IpAddr) {
    metrics::counter!(
        "ironbgp_session_gr_collision_override_total",
        "peer" => peer.to_string()
    )
    .increment(1);
}

/// Logs a NOTIFICATION this side sends: INFO for an administrative Cease,
/// WARN for everything else, which reports an error or a limit (ADR-079).
///
/// Every NOTIFICATION this side sends passes here, so each peer OPEN this side
/// refuses is counted here too, on the session's connection or a collision
/// candidate's: `ironbgp_session_open_refused_total{peer, reason}`, `reason`
/// from [`open_refused_reason`].
fn log_notification_sent(peer: IpAddr, n: &NotificationMessage, on: Connection) {
    if let NotificationError::OpenMessage(subcode) = n.error {
        metrics::counter!(
            "ironbgp_session_open_refused_total",
            "peer" => peer.to_string(),
            "reason" => open_refused_reason(subcode)
        )
        .increment(1);
    }
    let (error_code, error_subcode) = n.error.codes();
    let connection = on.field();
    if !on.in_full() {
        tracing::debug!(
            target: SESSION_LOG_TARGET,
            %peer,
            connection,
            error_code,
            error_subcode,
            notification = %n.names(),
            "NOTIFICATION sent"
        );
    } else if administrative(n) {
        tracing::info!(
            target: SESSION_LOG_TARGET,
            %peer,
            connection,
            error_code,
            error_subcode,
            notification = %n.names(),
            "NOTIFICATION sent"
        );
    } else {
        tracing::warn!(
            target: SESSION_LOG_TARGET,
            %peer,
            connection,
            error_code,
            error_subcode,
            notification = %n.names(),
            "NOTIFICATION sent"
        );
    }
}

/// The `reason` label of `ironbgp_session_open_refused_total`: the OPEN
/// Message Error subcode sent (RFC 4271 §6.2, RFC 5492 §5, RFC 9234 §4.2). A
/// closed set, so a peer cannot add series.
fn open_refused_reason(subcode: OpenMsgError) -> &'static str {
    match subcode {
        OpenMsgError::UnsupportedVersionNumber => "unsupported_version_number",
        OpenMsgError::BadPeerAs => "bad_peer_as",
        OpenMsgError::BadBgpIdentifier => "bad_bgp_identifier",
        OpenMsgError::UnsupportedOptionalParameter => "unsupported_optional_parameter",
        OpenMsgError::UnacceptableHoldTime => "unacceptable_hold_time",
        OpenMsgError::UnsupportedCapability => "unsupported_capability",
        OpenMsgError::RoleMismatch => "role_mismatch",
        OpenMsgError::Unknown(_) => "other",
    }
}

/// Logs a NOTIFICATION the peer sent, at WARN: the peer has closed the
/// connection, whatever its reason (ADR-079). `fsm_state` is the session's
/// state, so only for the session's own connection.
fn log_notification_received(peer: IpAddr, n: &NotificationMessage, on: Connection) {
    let (error_code, error_subcode) = n.error.codes();
    let fsm_state = match on {
        Connection::Session(state) => Some(tracing::field::debug(state)),
        Connection::CollisionCandidate { .. } => None,
    };
    warn_or_debug!(
        on.in_full(),
        target: SESSION_LOG_TARGET,
        %peer,
        connection = on.field(),
        fsm_state,
        error_code,
        error_subcode,
        notification = %n.names(),
        prefix_limit = n.prefix_limit().map(tracing::field::display),
        "NOTIFICATION received"
    );
}

/// Which connection a NOTIFICATION line is about: the session's own, in the
/// given FSM state, or a collision candidate (RFC 4271 §6.8) staged beside it,
/// which has no FSM of its own. A candidate's lines say so with
/// `connection="collision_candidate"`; the session's have no such field.
///
/// The session's are paced by the `IdleHoldTime`. No timer paces a candidate's,
/// so they are at DEBUG unless `in_full` ([`RefusalLog`]).
#[derive(Clone, Copy)]
enum Connection {
    Session(crate::fsm::State),
    CollisionCandidate { in_full: bool },
}

impl Connection {
    fn field(self) -> Option<&'static str> {
        match self {
            Connection::Session(_) => None,
            Connection::CollisionCandidate { .. } => Some("collision_candidate"),
        }
    }

    fn in_full(self) -> bool {
        match self {
            Connection::Session(_) => true,
            Connection::CollisionCandidate { in_full } => in_full,
        }
    }
}

/// Test-only variant of [`spawn`] that also returns two receivers: one told the
/// FSM state each time a collision candidate's OPEN has been validated, before
/// anything is done about it, and one told the FSM state after each input the
/// session processes (see `Session::test_fsm_states`).
#[cfg(test)]
fn spawn_observing_candidates_and_states(
    config: SessionConfig,
) -> (
    SpawnedSessionHandle,
    mpsc::UnboundedReceiver<crate::fsm::State>,
    mpsc::UnboundedReceiver<crate::fsm::State>,
) {
    let (mut session, handle) = Session::<FramedBgpTransport>::new(config);
    session.connect_factory = Some(Box::new(FramedBgpTransport::from_stream));
    session.jitter = TimerJitter::none();
    let (validated, validated_rx) = mpsc::unbounded_channel();
    session.test_candidate_validated = Some(validated);
    let (states, states_rx) = mpsc::unbounded_channel();
    session.test_fsm_states = Some(states);
    tokio::spawn(session.run());
    (handle, validated_rx, states_rx)
}

/// Test-only variant of [`spawn`] that overrides
/// `collision_candidate_open_timeout`, so collision-candidate-deadline tests
/// can use a short, real (unpaused) wall-clock wait instead of
/// `tokio::time::pause`, which races its own auto-advance-when-idle
/// behavior against this module's real-TCP collision tests badly enough to
/// deadlock outright (not just flake) rather than actually simulate elapsed
/// time correctly alongside real socket I/O.
#[cfg(test)]
fn spawn_with_collision_timeout(
    config: SessionConfig,
    collision_candidate_open_timeout: Duration,
) -> SpawnedSessionHandle {
    let span = session_span(&config);
    let (mut session, handle) = Session::<FramedBgpTransport>::new(config);
    session.connect_factory = Some(Box::new(FramedBgpTransport::from_stream));
    session.collision_candidate_open_timeout = collision_candidate_open_timeout;
    tokio::spawn(session.run().instrument(span));
    handle
}

/// Spawn a BGP session with a pre-built transport, bypassing TCP connection
/// establishment.
///
/// The injected transport is activated when the FSM first emits
/// [`FsmOutput::InitiateTcpConnect`] — i.e., immediately after
/// [`SessionHandle::start`] is called. The session then behaves as though TCP
/// connected instantly: the FSM receives `TcpConnected` and proceeds through
/// the normal OPEN/KEEPALIVE handshake via the injected transport.
///
/// Use this in tests that need a controllable transport without binding real
/// TCP sockets, or in production integrations that supply their own I/O layer.
pub fn spawn_with<T: BgpTransport>(config: SessionConfig, transport: T) -> SpawnedSessionHandle {
    spawn_with_jitter(config, transport, TimerJitter::random())
}

/// [`spawn_with`], with the jitter of the session's timers from `jitter`, so
/// that a test on paused time can say when each one expires.
pub fn spawn_with_jitter<T: BgpTransport>(
    config: SessionConfig,
    transport: T,
    jitter: TimerJitter,
) -> SpawnedSessionHandle {
    let span = session_span(&config);
    let (mut session, handle) = Session::<T>::new(config);
    session.jitter = jitter;
    session.pending_transport = Some(transport);
    tokio::spawn(session.run().instrument(span));
    handle
}

// ── Internal session worker ───────────────────────────────────────────────────

/// One session's task.
///
/// The only place this task waits is the `select!` in `wait_for_input`.
/// Everything a transition does (writing, emitting events, arming timers) is
/// synchronous, so neither a peer that stops reading nor a consumer that stops
/// taking events can suspend timer supervision.
struct Session<T: BgpTransport> {
    config: SessionConfig,
    fsm: Fsm,
    cmd_rx: mpsc::Receiver<SessionCommand>,
    events: Outbox,

    // Timer policy (`schedule`).
    deadlines: Deadlines,
    turns: Turns,
    hold_grace: HoldGrace,
    // The `IdleHoldTime` of each automatic restart (`fsm::idle_hold`).
    damping: Damping,
    // Whether the input being processed is a NOTIFICATION from the peer that
    // RFC 4486 §4 bounds retries after (`refuses_retry`).
    refused_by_peer: bool,
    // What the FSM is to hear of a message of its own that could not be sent
    // (`write_failed`).
    failed_send: Option<FsmInput>,
    // RFC 4486 §4's bound on retries is reached, unless the attempt goes on
    // over the collision candidate that is waiting (`report_retries_stopped`).
    retries_exhausted: bool,
    // A connection, or an attempt at one, that failed before Established and
    // has not been logged yet (`report_failure`).
    failed: Option<Failure>,
    failure_log: FailureLog,
    malformed_log: MalformedLog,
    refusal_log: RefusalLog,
    write_batch: WriteBatch,
    event_backlog_limit: EventBacklogLimit,
    // Shortens the KeepaliveTimer and the ConnectRetryTimer each time one is
    // armed (RFC 4271 §10).
    jitter: TimerJitter,
    // The interval the FSM last started the KeepaliveTimer with, before
    // jitter, so that sending an UPDATE can restart it.
    keepalive_interval: Option<Duration>,
    // The value the FSM started the SendHoldTimer with, so that sending a
    // message can restart it. `None` while it is stopped.
    send_hold_interval: Option<Duration>,
    // Set for a teardown that must not wait for the connection to drain.
    abort_on_close: bool,
    // Wakes the loop at the earliest deadline. Kept across iterations so it is
    // only re-registered when that deadline changes.
    wake: Pin<Box<Sleep>>,

    // Active connection — present when connected, None otherwise.
    link: Option<Link<T>>,
    // A connection that has been closed but is still taking its last bytes
    // (normally a NOTIFICATION), then waiting for the peer to end its side
    // (see `Link::close_step`). Bounded by `Timer::CloseFlush`.
    closing: Option<Link<T>>,
    // Transport waiting to be activated on the first InitiateTcpConnect output.
    // Used by spawn_with to inject a pre-built transport without real TCP.
    pending_transport: Option<T>,
    // Immediate FSM input to return on the next wait_for_input call.
    // Set when pending_transport is activated so the FSM receives TcpConnected
    // without going through the async connect-task path.
    pending_input: Option<FsmInput>,
    // Pending outbound TCP connect (production path only). It is *not*
    // abandoned when an inbound connection is adopted in Connect/Active: RFC
    // 4271 §8.2.2 OpenSent/OpenConfirm/Established expect it to complete
    // later (Event 16) and have it tracked per §6.8. See `handle_dial_result`.
    connect_task: Option<JoinHandle<io::Result<TcpStream>>>,
    // Test-only: when set, `start_dial` hands the test a sender that completes
    // the dial instead of connecting, so a test decides when and how the dial
    // ends relative to an inbound connection.
    #[cfg(test)]
    test_dials: Option<mpsc::UnboundedSender<tokio::sync::oneshot::Sender<io::Result<TcpStream>>>>,
    // Test-only: told each time a collision candidate's OPEN passes validation,
    // before anything is done about it, so a test can wait for that instead
    // of sleeping.
    #[cfg(test)]
    test_candidate_validated: Option<mpsc::UnboundedSender<crate::fsm::State>>,
    // Test-only: told the FSM state after each input `run()` processes, before
    // a pending collision candidate is resolved against it, so a test can wait
    // for a transition (the primary failing to Active, say) instead of
    // sleeping.
    #[cfg(test)]
    test_fsm_states: Option<mpsc::UnboundedSender<crate::fsm::State>>,
    // Constructs a T from a freshly connected TcpStream. None in injected-transport
    // (test) mode — any reconnect attempt is treated as TcpFailed instead.
    connect_factory: Option<Box<dyn Fn(TcpStream) -> T + Send>>,
    // Local TCP address captured at connect time; forwarded in SessionEstablished
    // so the daemon can use it as the eBGP NEXT_HOP (RFC 4271 §5.1.3). Kept as
    // the full IpAddr (not narrowed to Ipv4Addr) so a v6-transport session's
    // local address isn't silently discarded -- the daemon decides how to use
    // it per address family.
    local_addr: Option<IpAddr>,
    // The local/peer IP addresses and initiator of `self.link`'s TCP
    // connection. `None` when `self.link` is `None`. See `ConnectionIdentity`.
    transport_identity: Option<ConnectionIdentity>,
    // A second incoming connection staged while resolving a potential RFC
    // 4271 §6.8 collision or RFC 4724 §4.2 GR override. `None` unless a
    // genuine second connection is waiting for its OPEN; see `CollisionCandidate`,
    // `handle_collision_candidate_message`, and
    // `try_resolve_pending_candidate`.
    pending_collision_candidate: Option<CollisionCandidate<T>>,
    // How long to wait for a staged candidate's OPEN. Always
    // `COLLISION_CANDIDATE_OPEN_TIMEOUT` in production; overridable in tests
    // (`spawn_with_collision_timeout`) so the deadline can be exercised with
    // real, unpaused wall-clock time instead of `tokio::time::pause()` —
    // pausing time races its own auto-advance-when-idle behavior against
    // this module's real-TCP collision tests, which can deadlock outright
    // (confirmed while writing this fix's tests) rather than just flake.
    collision_candidate_open_timeout: Duration,
    // The receiving end of the Established session's UPDATE queue: `Some`
    // from `SessionEstablished` until `SessionTerminated`, and a new queue
    // each time (see `UpdateSender`).
    update_rx: Option<mpsc::Receiver<UpdateMessage>>,
    // Reason for the most recent (or current) session termination.  Set before
    // execute() so it can carry it in the event.
    termination_reason: TerminationReason,
    // The NOTIFICATION `handle_primary_message` generated for the input it
    // returned. The FSM sees only the `TcpFailed` that follows.
    // Set once the task is to end, after the stop that goes with it.
    exit: Option<Exit>,
    // What became of the NOTIFICATION the caller last asked for, for
    // `SessionEvent::Retired`.
    farewell: Farewell,
}

/// Why a session task is ending.
#[derive(Debug, Clone, Copy)]
enum Exit {
    /// Every command sender is gone, and with them the handle and its events.
    Abandoned,
    /// [`SessionCommand::Retire`].
    Retired,
}

impl<T: BgpTransport> Session<T> {
    fn new(config: SessionConfig) -> (Self, SpawnedSessionHandle) {
        let (cmd_tx, cmd_rx) = mpsc::channel(8);
        let (event_tx, event_rx) = mpsc::channel(64);

        let fsm = Fsm::new(FsmConfig {
            local_as: config.local_as,
            local_bgp_id: config.local_bgp_id,
            hold_time: config.hold_time,
            capabilities: config.capabilities.clone(),
            required_capabilities: config.required_capabilities.clone(),
            peer_as: config.peer_as,
            confederation_member: config.confederation_member,
            public_as: config.public_as,
            send_hold_time: config.send_hold_time,
        });
        let events = Outbox::new(event_tx, config.peer_addr.ip());
        if config.connect_retry_time < MIN_CONNECT_RETRY_TIME {
            tracing::warn!(
                peer = %config.peer_addr,
                configured = ?config.connect_retry_time,
                used = ?MIN_CONNECT_RETRY_TIME,
                "ConnectRetry time is below the minimum"
            );
        }

        let session = Self {
            damping: Damping::new(config.idle_hold),
            config,
            fsm,
            cmd_rx,
            events,
            deadlines: Deadlines::default(),
            turns: Turns::default(),
            hold_grace: HoldGrace::new(HoldGrace::DEFAULT_LIMIT),
            refused_by_peer: false,
            failed_send: None,
            retries_exhausted: false,
            failed: None,
            failure_log: FailureLog::default(),
            malformed_log: MalformedLog::default(),
            refusal_log: RefusalLog::default(),
            write_batch: WriteBatch::DEFAULT,
            event_backlog_limit: EventBacklogLimit::DEFAULT,
            jitter: TimerJitter::random(),
            keepalive_interval: None,
            send_hold_interval: None,
            abort_on_close: false,
            wake: Box::pin(tokio::time::sleep_until(Instant::now())),
            link: None,
            closing: None,
            pending_transport: None,
            pending_input: None,
            connect_task: None,
            #[cfg(test)]
            test_dials: None,
            #[cfg(test)]
            test_candidate_validated: None,
            #[cfg(test)]
            test_fsm_states: None,
            connect_factory: None,
            local_addr: None,
            transport_identity: None,
            pending_collision_candidate: None,
            collision_candidate_open_timeout: COLLISION_CANDIDATE_OPEN_TIMEOUT,
            update_rx: None,
            termination_reason: TerminationReason::Unclean,
            exit: None,
            farewell: Farewell::Settled(NotificationDelivery::NotOwed),
        };
        let handle = SpawnedSessionHandle { cmd_tx, event_rx };
        (session, handle)
    }

    async fn run(mut self) {
        loop {
            let input = self.wait_for_input().await;
            // Track why the session is terminating so SessionEvent::Terminated
            // carries the right reason.  Only relevant when Established; the
            // FSM only emits SessionTerminated from that state.
            let established = self.fsm.is_established();
            let reason_from_input = established.then(|| match &input {
                // The caller keeps the session down; always flush.
                FsmInput::ManualStop => Some(TerminationReason::OperatorStop(Some(cease(
                    CeaseError::AdministrativeShutdown,
                )))),
                FsmInput::NotificationToSend(n) => {
                    Some(TerminationReason::OperatorStop(Some(n.clone())))
                }
                FsmInput::CloseWithoutNotification => Some(TerminationReason::OperatorStop(None)),
                FsmInput::SendHoldTimerExpired => Some(TerminationReason::SendHoldTimerExpired),
                // Peer sent a NOTIFICATION — carry it so the daemon can
                // apply RFC 8538 logic (HardReset vs. non-HardReset).
                // Otherwise it depends on what this side sends in response.
                other => {
                    received_notification(other).map(|n| TerminationReason::Notification(n.clone()))
                }
            });
            // A teardown this side chose — `ManualStop`, `NotificationToSend`,
            // or an `AutomaticStop` (which this task only ever gives the FSM
            // in Established) — must close any staged/pending collision
            // candidate outright, whatever state the FSM ends up in. All three
            // land in Idle, exactly like `HoldTimerExpired` or a NOTIFICATION
            // from the peer, so `try_resolve_pending_candidate` cannot tell
            // them apart on its own, and a deliberately reset session (e.g.
            // over its prefix limit) must not carry on over the candidate.
            // Evicting here, before the FSM even processes the input, closes
            // the gap unconditionally: one that had already validated never
            // gets a chance to be adopted. A candidate that has our OPEN gets
            // the same NOTIFICATION the session's connection does (RFC 4271
            // §8.2.2 OpenSent/OpenConfirm, Event 2: "sends the NOTIFICATION
            // with a Cease"); one without it is closed silently (§8.1.1).
            let teardown_notification = match &input {
                FsmInput::ManualStop => Some(cease(CeaseError::AdministrativeShutdown)),
                FsmInput::NotificationToSend(msg) => Some(msg.clone()),
                FsmInput::AutomaticStop(msg) if self.fsm.is_established() => Some(msg.clone()),
                _ => None,
            };
            if let Some(notification) = teardown_notification
                && let Some(candidate) = self.pending_collision_candidate.take()
            {
                self.close_candidate(candidate, notification, true);
            }
            // A candidate goes without a NOTIFICATION too when the session's
            // own connection does: the peer is to see the connections fail.
            if matches!(input, FsmInput::CloseWithoutNotification)
                && self.pending_collision_candidate.take().is_some()
            {
                self.deadlines.cancel(Timer::CandidateOpen);
            }
            // RFC 9687 §4.3: send the NOTIFICATION only if that does not
            // delay dropping the connection.
            self.abort_on_close = matches!(input, FsmInput::SendHoldTimerExpired);
            // The caller's NOTIFICATION goes on the connection there is now,
            // if any; what became of an earlier one no longer matters.
            if matches!(input, FsmInput::NotificationToSend(_)) {
                self.farewell = if self.link.is_some() {
                    Farewell::Pending
                } else {
                    Farewell::Settled(NotificationDelivery::NotOwed)
                };
            }
            if matches!(input, FsmInput::CloseWithoutNotification) {
                self.farewell = Farewell::Settled(NotificationDelivery::NotOwed);
            }
            self.refused_by_peer = is_refusal(&input);
            match &input {
                // The session is to be down now, so an earlier failure still
                // waiting on a collision candidate no longer says why.
                FsmInput::ManualStop
                | FsmInput::NotificationToSend(_)
                | FsmInput::CloseWithoutNotification => {
                    self.failed = None;
                    self.retries_exhausted = false;
                }
                // RFC 4271 §8.2.2 Connect, Event 9: the dial in progress is
                // dropped for a new one.
                FsmInput::ConnectRetryTimerExpired if self.connect_task.is_some() => {
                    self.connection_failed(
                        "no answer to the connection attempt before the ConnectRetryTimer expired"
                            .to_owned(),
                    );
                }
                _ => {}
            }
            let outputs = self.fsm.process(input);
            // Set before `execute`, which puts it in the event.
            if let Some(reason) = reason_from_input {
                self.termination_reason = reason.unwrap_or_else(|| local_reason(&outputs));
            }
            if !self.execute(outputs) {
                // The reason already set stands: a NOTIFICATION this side
                // generated still counts when it could not be written.
                self.write_failed();
            }
            self.refused_by_peer = false;
            #[cfg(test)]
            if let Some(states) = &self.test_fsm_states {
                let _ = states.send(self.fsm.state());
            }
            // A no-op unless a collision candidate holds a validated OPEN.
            // That is settled as the OPEN is read (#791), so none should be
            // waiting here; one that is gets its decision on the state
            // `input` has led to.
            self.try_resolve_pending_candidate();
            if let Some(exit) = self.exit {
                self.finish(exit).await;
                return;
            }
        }
    }

    /// Deliver what the session still owes before the task ends.
    ///
    /// A closing connection gets its chance to write the Cease, bounded by
    /// the close deadline ([`CLOSE_FLUSH_TIMEOUT`] from the close). A retired
    /// session also hands over every event, which takes as long as the
    /// consumer does; dropping the handle ends the wait.
    ///
    /// `Retired` follows the write, and says how it went: seen any earlier, it
    /// could let the consumer end the process while the NOTIFICATION is still
    /// in this task's buffer. It does not wait for the connection to finish
    /// closing. Once written, the sending direction is ended and the
    /// connection handed to [`SessionConfig::close_drains`], which reads it
    /// until the peer ends its own, within the same deadline, so that data the
    /// peer sends meanwhile does not have the connection reset and the
    /// NOTIFICATION discarded (see [`drains`], ADR-058). It is handed over
    /// before `Retired` is emitted, so a consumer that sees `Retired` and then
    /// waits on the drains waits for this one.
    async fn finish(mut self, exit: Exit) {
        // Before `Retired` can be seen, so that its receiver can tell this
        // session's senders from those of a replacement.
        self.cmd_rx.close();
        self.summarise_malformed();
        self.summarise_refusals();
        let closing = self.closing.take();
        // The deadline `keep_closing` set when the connection began to close.
        let deadline = self
            .deadlines
            .get(Timer::CloseFlush)
            .unwrap_or_else(|| Instant::now() + CLOSE_FLUSH_TIMEOUT);
        let drains = self.config.close_drains.clone();
        let peer = self.config.peer_addr;
        let flush = async {
            let mut link = closing?;
            let written = !link.out.is_flushing()
                || matches!(
                    tokio::time::timeout_at(deadline, link.close_step()).await,
                    Ok(CloseStep::Written(Ok(())))
                );
            if written {
                link.out.shut_down();
                // Nothing to wait for if the peer has already ended its side.
                if ready_now(link.reader.discard_until_closed()).is_none() {
                    drains.spawn(link, peer, deadline);
                }
            } else {
                link.out.abort();
            }
            Some(written)
        };
        // Events already queued go meanwhile: the consumer need not wait for
        // the flush to take them, nor the flush for the consumer.
        let (flushed, ()) = tokio::join!(flush, self.events.drain());
        if let Some(written) = flushed {
            self.closed(written);
        }
        if matches!(exit, Exit::Retired) {
            let delivery = match self.farewell {
                Farewell::Settled(delivery) => delivery,
                // Nothing says it was written.
                Farewell::Pending => NotificationDelivery::NotWritten,
            };
            self.events.push(SessionEvent::Retired(delivery));
            self.events.drain().await;
        }
    }

    /// The connection the caller's NOTIFICATION was queued on has closed,
    /// having written everything (`true`) or not.
    fn closed(&mut self, written: bool) {
        if self.farewell == Farewell::Pending {
            self.farewell = Farewell::Settled(if written {
                NotificationDelivery::Written
            } else {
                NotificationDelivery::NotWritten
            });
        }
    }

    /// Block until the next [`FsmInput`] arrives from any source.
    ///
    /// Each turn of the loop does at most one bounded piece of work: a batch of
    /// outbound UPDATEs, an overdue timer, or one ready input. Timers and input
    /// alternate (see [`Turns`]), so an overdue timer is serviced however much
    /// input is ready.
    ///
    /// Outbound UPDATEs queued via [`SessionInfo::updates`], writes and
    /// event delivery produce no `FsmInput`; the loop continues until a real
    /// FSM event arrives. A failed write returns `TcpFailed`.
    async fn wait_for_input(&mut self) -> FsmInput {
        // Return any immediate follow-up input before awaiting new events.
        // This fires TcpConnected right after pending_transport is activated
        // in execute(), bypassing the async connect-task path.
        if let Some(input) = self.pending_input.take() {
            return input;
        }

        loop {
            // The FSM has acted on the last input, so the timer for the next
            // attempt is armed.
            self.report_ended_attempt();
            if let Some(input) = self.pump_updates(None) {
                return input;
            }
            self.restart_send_hold_timer(false);
            if let Some(timer) = self.turns.next(&self.deadlines, Instant::now()) {
                // The peer's KEEPALIVE may be in the socket with the reactor
                // yet to report it (see `HoldGrace`). `yield_now` resumes
                // this task only after the reactor has turned, so the grace
                // read in `on_hold_timer` sees what has arrived.
                if timer == Timer::Hold && self.hold_grace.turn_reactor_first() {
                    tokio::task::yield_now().await;
                }
                if let Some(input) = self.on_timer(timer) {
                    return input;
                }
                continue;
            }

            let wake_at = self.deadlines.earliest();
            if let Some(at) = wake_at
                && self.wake.deadline() != at
            {
                self.wake.as_mut().reset(at);
            }
            // While events are held for the consumer, leave the peer's data in
            // the socket: TCP flow control pushes the wait back to the sender.
            let reading = !self.events.is_blocked();
            let blocked_events = self.events.is_blocked().then(|| self.events.sender());
            let writer_idle = !self.link.as_ref().is_some_and(|l| l.out.is_flushing());
            let (reader, out) = match &mut self.link {
                Some(link) => (Some(&mut link.reader), Some(&mut link.out)),
                None => (None, None),
            };
            let closing = self.closing.as_mut();
            // A staged candidate is read only until its OPEN has validated,
            // which settles what becomes of it (see
            // `try_resolve_pending_candidate`). Its writer carries our OPEN
            // (see `stage_collision_candidate`).
            let (candidate_reader, candidate_out) = match &mut self.pending_collision_candidate {
                Some(c) => (
                    c.open.is_none().then_some(&mut c.link.reader),
                    Some(&mut c.link.out),
                ),
                None => (None, None),
            };

            tokio::select! {
                biased;

                cmd = self.cmd_rx.recv() => {
                    if let Some(input) = self.handle_command(cmd) {
                        return input;
                    }
                }

                result = flush_pending(out) => {
                    if let Err(e) = result {
                        return self.write_error(&e);
                    }
                }

                step = close_step(closing) => match step {
                    // Written: the connection stays until the peer ends its
                    // side, so that nothing of its is left unread when it is
                    // dropped (RFC 1122 §4.2.2.13).
                    CloseStep::Written(Ok(())) => self.closed(true),
                    CloseStep::Written(Err(_)) => {
                        self.closed(false);
                        self.closing = None;
                        self.deadlines.cancel(Timer::CloseFlush);
                    }
                    CloseStep::Ended => {
                        self.closing = None;
                        self.deadlines.cancel(Timer::CloseFlush);
                    }
                },

                permit = reserve(blocked_events), if !reading => {
                    self.events.deliver(permit);
                }

                result = recv_connect(&mut self.connect_task) => {
                    self.connect_task = None;
                    if let Some(input) = self.handle_dial_result(result) {
                        return input;
                    }
                }

                msg = recv_message(reader), if reading => {
                    return self.handle_primary_message(msg);
                }

                // A staged collision candidate (see `handle_incoming_connection`)
                // sent its first message. Doesn't itself return an `FsmInput`
                // to this select loop — any resulting FSM transitions are
                // driven synchronously inside `handle_collision_candidate_message`
                // / `try_resolve_pending_candidate`, since adopting a candidate
                // can mean feeding the FSM two follow-up inputs in sequence
                // (TcpConnected, then the candidate's own OPEN), which the
                // single-slot `pending_input` bypass can't queue.
                msg = recv_message(candidate_reader) => {
                    self.handle_collision_candidate_message(msg);
                }

                result = flush_pending(candidate_out) => {
                    if result.is_err() {
                        tracing::debug!(
                            peer = %self.config.peer_addr,
                            "could not write to a collision candidate; dropping it"
                        );
                        self.pending_collision_candidate = None;
                        self.deadlines.cancel(Timer::CandidateOpen);
                    }
                }

                // Only polled while the writer is idle, so a peer that is not
                // reading fills this channel instead of the session's memory.
                Some(update) = recv_update(self.update_rx.as_mut()), if writer_idle => {
                    if let Some(input) = self.pump_updates(Some(update)) {
                        return input;
                    }
                }

                // Nothing else ready: the next turn services the timer.
                () = &mut self.wake, if wake_at.is_some() => {}
            }
        }
    }

    /// Apply one command. `None` means the command channel is closed.
    fn handle_command(&mut self, cmd: Option<SessionCommand>) -> Option<FsmInput> {
        match cmd {
            Some(SessionCommand::Start) => {
                // The administrative intervention that ends RFC 4486 §4's
                // retry bound. Outside Idle the start is ignored, and so is
                // the session's history.
                if self.fsm.state() == crate::fsm::State::Idle {
                    self.damping.manual_start();
                    self.retries_exhausted = false;
                    self.failure_log.start_over();
                }
                Some(FsmInput::ManualStart)
            }
            Some(SessionCommand::Stop) => Some(FsmInput::ManualStop),
            // Handle dropped → treat as operator stop, then end the task.
            None => {
                self.exit = Some(Exit::Abandoned);
                Some(FsmInput::ManualStop)
            }
            Some(SessionCommand::Retire) => {
                self.exit = Some(Exit::Retired);
                Some(FsmInput::ManualStop)
            }
            Some(SessionCommand::Notification(msg)) => Some(FsmInput::NotificationToSend(msg)),
            Some(SessionCommand::HardStop(msg)) => Some(FsmInput::NotificationToSend(
                self.fsm.hard_reset_if_negotiated(msg),
            )),
            Some(SessionCommand::StopForRestart(msg)) => {
                let input = self.fsm.stop_for_restart(msg);
                if matches!(input, FsmInput::CloseWithoutNotification) {
                    tracing::info!(
                        peer = %self.config.peer_addr,
                        "closing without a NOTIFICATION: Graceful Restart without the \"N\" bit, \
                         so the peer keeps our routes as stale (RFC 4724 §4.2)"
                    );
                }
                Some(input)
            }
            Some(SessionCommand::AutomaticStop {
                session,
                notification,
            }) => {
                // This task closes the queue as the session it names ends, so
                // an open one means that session is Established now.
                if session.0.is_closed() {
                    tracing::debug!(
                        peer = %self.config.peer_addr,
                        state = ?self.fsm.state(),
                        error = ?notification.error,
                        "ignoring a reset meant for a session that has ended"
                    );
                    return None;
                }
                Some(FsmInput::AutomaticStop(notification))
            }
            // `None` when the incoming connection is rejected or staged.
            Some(SessionCommand::IncomingConnection(stream)) => {
                self.handle_incoming_connection(stream)
            }
            Some(SessionCommand::RouteRefresh(rr)) => {
                if self.fsm.is_established() && !self.send_message(BgpMessage::RouteRefresh(rr)) {
                    // What the FSM is to hear of it, as in `write_failed`.
                    return Some(self.failed_send.take().unwrap_or(FsmInput::TcpFailed));
                }
                None
            }
            Some(SessionCommand::SetReconnectCapabilities(caps)) => {
                self.fsm.set_reconnect_capabilities(caps);
                None
            }
            Some(SessionCommand::SetCapabilities(caps)) => {
                if !self.fsm.set_first_capabilities(caps) {
                    tracing::warn!(
                        state = ?self.fsm.state(),
                        "capabilities for the first OPEN given after the session started; \
                         ignored"
                    );
                }
                None
            }
        }
    }

    /// Queue `msg` and write what can be written now. `false` if the connection
    /// failed (and has been dropped).
    fn send_message(&mut self, msg: BgpMessage) -> bool {
        let Some(link) = &mut self.link else {
            return true;
        };
        let closing = if let BgpMessage::Notification(n) = &msg {
            log_notification_sent(
                self.config.peer_addr.ip(),
                n,
                Connection::Session(self.fsm.state()),
            );
            true
        } else {
            false
        };
        let written = match link.out.queue(msg) {
            Ok(_) => link.out.try_flush().unwrap_or(Ok(())),
            Err(e) => {
                tracing::error!(peer = %self.config.peer_addr, error = %e, "could not queue a message");
                Err(e)
            }
        };
        let Err(e) = written else {
            return true;
        };
        // This side was closing the connection anyway, and has logged why.
        if closing {
            self.drop_connection();
        } else {
            self.failed_send = Some(self.write_error(&e));
        }
        false
    }

    /// Move one batch of the daemon's UPDATEs into the write buffer, if the
    /// writer is idle. `first` is an UPDATE already taken from the channel.
    ///
    /// UPDATEs are only sent in Established. The queue exists only then, and
    /// is closed, with whatever it still holds, by the session leaving it.
    fn pump_updates(&mut self, first: Option<UpdateMessage>) -> Option<FsmInput> {
        let established = self.fsm.is_established();
        let Some(link) = self.link.as_mut().filter(|_| established) else {
            // Defensive: the queue is closed when Established ends.
            self.update_rx = None;
            return None;
        };
        // `first` was received while the writer was idle, so it is never
        // dropped here.
        if first.is_none() && link.out.is_flushing() {
            return None;
        }
        let mut queued = 0;
        let mut next = first.or_else(|| try_recv_update(self.update_rx.as_mut()));
        while let Some(update) = next {
            let bytes = match link.out.queue(BgpMessage::Update(update)) {
                Ok(bytes) => bytes,
                // Dropping only this UPDATE would leave the peer's view wrong
                // for as long as the session lasted.
                Err(e) => {
                    tracing::error!(
                        peer = %self.config.peer_addr,
                        error = %e,
                        "could not queue an UPDATE"
                    );
                    return Some(self.write_error(&e));
                }
            };
            queued += bytes;
            next = if self.write_batch.has_room(queued) {
                try_recv_update(self.update_rx.as_mut())
            } else {
                None
            };
        }
        if queued == 0 {
            return None;
        }
        if let Some(Err(e)) = link.out.try_flush() {
            return Some(self.write_error(&e));
        }
        // RFC 4271 §8.2.2 Established: "Each time the local system sends a
        // KEEPALIVE or UPDATE message, it restarts its KeepaliveTimer, unless
        // the negotiated HoldTime value is zero."
        if let Some(interval) = self.keepalive_interval
            && self.deadlines.get(Timer::Keepalive).is_some()
        {
            self.arm_keepalive_timer(interval);
        }
        None
    }

    /// Arms the `KeepaliveTimer` with `interval` less a new jitter.
    ///
    /// Not called with a negotiated `HoldTime` of zero: "periodic KEEPALIVE
    /// messages MUST NOT be sent" then (RFC 4271 §4.4), so the FSM never
    /// starts the timer.
    fn arm_keepalive_timer(&mut self, interval: Duration) {
        let floor = if crate::mutants::active(crate::mutants::Mutant::KeepaliveJitterHasNoFloor) {
            Duration::ZERO
        } else {
            MIN_KEEPALIVE_INTERVAL
        };
        let wait = self.jitter.apply(interval, floor);
        self.deadlines.arm(Timer::Keepalive, Instant::now() + wait);
    }

    /// Arms the `ConnectRetryTimer` with the configured time less a new jitter.
    fn arm_connect_retry_timer(&mut self) {
        let wait = self
            .jitter
            .apply(self.config.connect_retry_time, MIN_CONNECT_RETRY_TIME);
        self.deadlines
            .arm(Timer::ConnectRetry, Instant::now() + wait);
    }

    /// Arms the `HoldTimer` with exactly `hold_time`: RFC 4271 §10 asks for no
    /// jitter on it, and the peer relies on the negotiated value (§6.5).
    fn arm_hold_timer(&mut self, hold_time: Duration) {
        let wait = if crate::mutants::active(crate::mutants::Mutant::JitterOnHoldTimer) {
            self.jitter.apply(hold_time, Duration::ZERO)
        } else {
            hold_time
        };
        self.deadlines.arm(Timer::Hold, Instant::now() + wait);
        self.hold_grace.reset();
    }

    /// RFC 9687 §4.3: "Each time the local system sends a BGP message, it
    /// restarts the `SendHoldTimer`". Sent means transmitted to the peer
    /// (§4.1: the connection is dropped "because no BGP messages can be
    /// transmitted to its peer"). Where the transport can tell, that is when
    /// the peer's TCP has acknowledged the message's last byte; otherwise it
    /// is when the message is written (ADR-067). A KEEPALIVE that the local
    /// socket accepts behind a zero window has not been sent.
    ///
    /// The transport is asked after every write, and with `look` even if
    /// nothing was written (the timer's own paths). While a message is
    /// outstanding it is also asked every [`PROGRESS_CHECK`], or
    /// [`SEND_HOLD_CHECKS`]th of the `SendHoldTime` if that is sooner, so that
    /// an acknowledgement is seen within that long.
    ///
    /// Returns whether a message was sent since the transport was last asked.
    /// Every path from a write to here is synchronous, so "now" is at most
    /// one check interval after it was acknowledged.
    fn restart_send_hold_timer(&mut self, look: bool) -> bool {
        let Some(link) = self.link.as_mut() else {
            return false;
        };
        let written = link.out.take_sent();
        if !written && !look {
            return false;
        }
        let (sent, outstanding) = match link.out.acknowledged() {
            Some(ack) => (ack.newly > 0, ack.outstanding),
            None => (written, false),
        };
        let now = Instant::now();
        link.out.progress().looked(sent, outstanding, now);
        if sent && let Some(interval) = self.send_hold_interval {
            self.deadlines.arm(Timer::SendHold, now + interval);
        }
        // Without a SendHoldTimer too (a negotiated HoldTime of zero): the
        // progress is still reported.
        if !outstanding {
            self.deadlines.cancel(Timer::SendHoldCheck);
        } else if self.deadlines.get(Timer::SendHoldCheck).is_none() {
            let wait = self.send_hold_interval.map_or(PROGRESS_CHECK, |hold| {
                PROGRESS_CHECK.min(hold / SEND_HOLD_CHECKS)
            });
            self.deadlines.arm(Timer::SendHoldCheck, now + wait);
        }
        sent
    }

    /// Service one overdue timer.
    fn on_timer(&mut self, timer: Timer) -> Option<FsmInput> {
        match timer {
            Timer::SendHold => {
                // The connection may have become writable since the last turn.
                // A message that goes out now restarts the timer, whether or
                // not others are still waiting behind it. A write error is met
                // again by the flush in `wait_for_input`.
                if let Some(link) = &mut self.link {
                    let _ = link.out.try_flush();
                }
                // And the peer may have acknowledged a message since the last
                // look: that one was sent.
                if self.restart_send_hold_timer(true) {
                    return None;
                }
                self.deadlines.cancel(Timer::SendHold);
                self.deadlines.cancel(Timer::SendHoldCheck);
                // RFC 9687 §5: "an error MUST be logged in the local system,
                // indicating the \"Send Hold Timer Expired\" Error Code."
                tracing::error!(
                    peer = %self.config.peer_addr,
                    error_code = 8,
                    send_hold_time = ?self.send_hold_interval,
                    "Send Hold Timer Expired: no BGP message could be sent to the peer; \
                     closing the session"
                );
                metrics::counter!(
                    "ironbgp_session_send_hold_expired_total",
                    "peer" => self.config.peer_addr.ip().to_string()
                )
                .increment(1);
                Some(FsmInput::SendHoldTimerExpired)
            }
            Timer::SendHoldCheck => {
                self.deadlines.cancel(Timer::SendHoldCheck);
                self.restart_send_hold_timer(true);
                None
            }
            Timer::Keepalive => {
                if let Some(deadline) = self.deadlines.get(Timer::Keepalive) {
                    record_keepalive_lateness(self.config.peer_addr.ip(), deadline);
                }
                self.deadlines.cancel(Timer::Keepalive);
                Some(FsmInput::KeepaliveTimerExpired)
            }
            Timer::Hold => Some(self.on_hold_timer()),
            Timer::ConnectRetry => {
                self.deadlines.cancel(Timer::ConnectRetry);
                Some(FsmInput::ConnectRetryTimerExpired)
            }
            Timer::IdleHold => {
                self.deadlines.cancel(Timer::IdleHold);
                Some(FsmInput::IdleHoldTimerExpired)
            }
            Timer::CandidateOpen => {
                tracing::debug!(
                    peer = %self.config.peer_addr,
                    "collision candidate timed out waiting for its OPEN; dropping it"
                );
                // RFC 4271 §8.2.2 OpenSent, Event 10: "sends a NOTIFICATION
                // message with the error code Hold Timer Expired".
                if let Some(candidate) = self.pending_collision_candidate.take() {
                    let in_full = self.refuse(Refusal::OpenTimeout);
                    self.close_candidate(
                        candidate,
                        NotificationMessage {
                            error: NotificationError::HoldTimerExpired,
                            data: vec![],
                        },
                        in_full,
                    );
                }
                self.deadlines.cancel(Timer::CandidateOpen);
                None
            }
            Timer::CloseFlush => {
                // One that has written everything and is only waiting for the
                // peer is dropped as it is: what it sent may still arrive.
                if let Some(mut link) = self.closing.take()
                    && link.out.is_flushing()
                {
                    link.out.abort();
                    self.closed(false);
                }
                self.deadlines.cancel(Timer::CloseFlush);
                None
            }
            Timer::MalformedSummary => {
                self.summarise_malformed();
                None
            }
            Timer::RefusalSummary => {
                self.summarise_refusals();
                None
            }
        }
    }

    /// Logs the malformed path attributes that no line has told of yet.
    fn summarise_malformed(&mut self) {
        self.deadlines.cancel(Timer::MalformedSummary);
        self.malformed_log
            .summarise(self.config.peer_addr.ip(), Instant::now());
    }

    /// Counts a connection that did not become the session's, and returns
    /// whether its lines are logged in full.
    fn refuse(&mut self, refusal: Refusal) -> bool {
        let in_full = self
            .refusal_log
            .record(self.config.peer_addr.ip(), refusal, Instant::now());
        if let Some(due) = self.refusal_log.summary_due() {
            self.deadlines.arm(Timer::RefusalSummary, due);
        }
        in_full
    }

    /// Logs the refused connections that no line has told of yet.
    fn summarise_refusals(&mut self) {
        self.deadlines.cancel(Timer::RefusalSummary);
        self.refusal_log
            .summarise(self.config.peer_addr.ip(), Instant::now());
    }

    /// The `HoldTimer` is overdue.
    ///
    /// The peer's KEEPALIVE or UPDATE may already have arrived and be waiting
    /// unread, because the task was behind or had stopped reading for the
    /// consumer. Such a message restarts the timer, so read what is ready
    /// first, within [`HoldGrace`]. The timer stays due until it is restarted
    /// or expires.
    fn on_hold_timer(&mut self) -> FsmInput {
        if self.hold_grace.take()
            && let Some(link) = &mut self.link
            && let Some(msg) = ready_now(link.reader.recv())
        {
            // A closed or broken connection adds no UPDATE to the backlog.
            if !matches!(msg, Some(Ok(_)))
                || !self.event_backlog_limit.is_reached_by(self.events.held())
            {
                return self.handle_primary_message(msg);
            }
            // The peer is alive but the consumer has taken nothing for as long
            // as it takes to fill the backlog. Reading more would grow it
            // without bound.
            if self.fsm.is_established() {
                tracing::error!(
                    peer = %self.config.peer_addr,
                    held = self.events.held(),
                    "session events are not being consumed; resetting the session"
                );
                metrics::counter!(
                    "ironbgp_session_event_backlog_resets_total",
                    "peer" => self.config.peer_addr.ip().to_string()
                )
                .increment(1);
                return FsmInput::AutomaticStop(NotificationMessage {
                    error: NotificationError::Cease(CeaseError::OutOfResources),
                    data: vec![],
                });
            }
        }
        self.deadlines.cancel(Timer::Hold);
        FsmInput::HoldTimerExpired
    }

    /// RFC 4271 §6.8 connection collision detection / RFC 4724 §4.2 GR
    /// override — entry point.
    ///
    /// Called when the daemon's listener accepts an inbound TCP connection
    /// from this peer. In `Idle` it is closed: RFC 4271 §8.2.2, "In this state,
    /// BGP FSM refuses all incoming BGP connections for this peer." While
    /// connecting (`Connect`/`Active`) there's no existing connection to
    /// protect, so it is adopted immediately. When there IS one
    /// (`OpenSent`/`OpenConfirm`, or `Established` with Graceful Restart
    /// negotiated), the incoming connection is *staged*, not decided on the
    /// spot: RFC 4271 §6.8's own procedure operates on "the BGP Identifier
    /// of the remote system as specified in the [new] OPEN message," which
    /// isn't known yet at TCP-accept time. See `resolve_collision_candidate`
    /// for the actual decision, made once that OPEN is read.
    ///
    /// Returns `Some(FsmInput)` only for the immediate-adopt case; the
    /// staged case always returns `None` here (the eventual decision surfaces
    /// asynchronously through `wait_for_input`'s `pending_collision_candidate`
    /// arm).
    fn handle_incoming_connection(&mut self, stream: TcpStream) -> Option<FsmInput> {
        use crate::fsm::State;

        // Before anything is read from or written to the connection. The
        // listening socket sent the SYN-ACK with TTL 255 (`listener`'s
        // `bind_socket`), and the accepted socket inherits that 255; from here
        // on the session's own TTL replaces it (the OS default for iBGP), and
        // with GTSM the kernel drops low-TTL segments from now on. Segments that
        // arrived before this call are not checked (ADR-065). A connection
        // whose TTL cannot be set is not used.
        if let Err(e) = ttl::apply(
            &stream,
            ttl::family_of(self.config.peer_addr.ip()),
            self.config.ttl,
        ) {
            if self.refuse(Refusal::Ttl) {
                tracing::error!(
                    peer = %self.config.peer_addr,
                    ttl = %self.config.ttl,
                    error = %e,
                    "rejecting incoming connection: the session's TTL could not be set on it"
                );
            }
            drop(stream);
            return None;
        }

        // Only one staged candidate at a time. A further incoming connection
        // arriving while one is already being validated is rejected outright
        // rather than juggling multiple unconfirmed candidates.
        if self.pending_collision_candidate.is_some() {
            tracing::debug!(
                peer = %self.config.peer_addr,
                "rejecting incoming connection: a collision candidate is already staged"
            );
            drop(stream);
            return None;
        }

        match self.fsm.state() {
            // Stopped, or waiting to restart: refuse (RFC 4271 §8.2.2 Idle).
            // Closed without a NOTIFICATION, as no OPEN has been exchanged.
            State::Idle => {
                tracing::debug!(
                    peer = %self.config.peer_addr,
                    "rejecting incoming connection: session is Idle"
                );
                drop(stream);
                None
            }

            // No established connection yet — accept the incoming one directly.
            //
            // An outbound dial may still be in flight (`connect_task`, from
            // Connect). It is deliberately left running: RFC 4271 §8.2.2
            // OpenSent says that if Tcp_CR_Acked (Event 16) is then received,
            // "a second TCP connection may be in progress. This second TCP
            // connection is tracked per Connection Collision processing
            // (Section 6.8) until an OPEN message is received." The adopted
            // connection stays `self.link`; `handle_dial_result` stages a late
            // dial as a §6.8 candidate and never lets it replace this one
            // (issue #364).
            State::Connect | State::Active => {
                self.local_addr = stream.local_addr().ok().map(|a| a.ip());
                self.transport_identity = connection_identity(&stream, ConnectionOrigin::Inbound);
                if let Some(factory) = &self.connect_factory {
                    self.link = Some(Link::new(factory(stream)));
                }
                Some(FsmInput::TcpConnected)
            }

            // A connection already exists that this candidate might collide
            // with (OpenSent/OpenConfirm) or might be a GR reconnect for
            // (Established). Stage it — wrap it via the same connect_factory
            // used for a direct accept, but hold it separately from
            // `self.link` until its OPEN is read and validated.
            State::OpenSent | State::OpenConfirm => {
                self.stage_collision_candidate(
                    stream,
                    ConnectionOrigin::Inbound,
                    CollisionPurpose::Collision,
                );
                None
            }
            State::Established if self.fsm.peer_has_graceful_restart() => {
                self.stage_collision_candidate(
                    stream,
                    ConnectionOrigin::Inbound,
                    CollisionPurpose::GracefulRestart,
                );
                None
            }

            // Already established, no Graceful Restart — reject the incoming
            // connection outright. RFC 4271 §6.8: "a connection collision
            // with an existing BGP connection that is in the Established
            // state causes closing of the newly created connection" — no
            // BGP-Identifier comparison applies here at all, so there's
            // nothing to stage or read.
            State::Established => {
                let in_full = self.refuse(Refusal::AlreadyEstablished);
                warn_or_debug!(
                    in_full,
                    peer = %self.config.peer_addr,
                    "BGP collision: already established, rejecting duplicate incoming connection"
                );
                drop(stream);
                None
            }
        }
    }

    /// Handles the end of this session's outbound dial (`connect_task`).
    ///
    /// In Idle, Connect or Active the FSM has no connection, and the dial is
    /// the session's connection attempt: success is RFC 4271 Event 16
    /// (`Tcp_CR_Acked`) and returns `TcpConnected`; failure is Event 18 and
    /// returns `TcpFailed`. (A `link` can be left over in those states — a
    /// candidate adopted after the primary failed into Idle, #165 —
    /// but the FSM never sent an OPEN on it, so it is not the session's
    /// connection, and the dial replaces it as before.)
    ///
    /// In `OpenSent`, `OpenConfirm` or Established the FSM already has a
    /// connection: an inbound one was adopted while the dial was in flight
    /// (issue #364). That connection is *the*
    /// session's connection — RFC 4271 §8.2.2 Connect/Active, Event 17: the
    /// local system "completes BGP initialization", "sends an OPEN message to
    /// its peer" and "changes its state to `OpenSent`" on it — so the dial's
    /// outcome must never replace or fail it:
    ///
    /// - A failed dial is the failure of a second attempt, not of the live
    ///   connection, so no `TcpFailed` reaches the FSM.
    /// - A successful dial is a second connection. In `OpenSent`: "If a
    ///   `TcpConnection_Valid` (Event 14), `Tcp_CR_Acked` (Event 16), or a
    ///   `TcpConnectionConfirmed` event (Event 17) is received, a second TCP
    ///   connection may be in progress. This second TCP connection is tracked
    ///   per Connection Collision processing (Section 6.8) until an OPEN
    ///   message is received." In `OpenConfirm`: "the success of a TCP
    ///   connection (Event 16 or Event 17) while in `OpenConfirm`, the local
    ///   system needs to track the second connection." So it is staged as a
    ///   §6.8 candidate exactly like an inbound one, and §6.8 decides which
    ///   connection survives once the BGP Identifiers are known.
    /// - In Established, §6.8: "Unless allowed via configuration, a connection
    ///   collision with an existing BGP connection that is in the Established
    ///   state causes closing of the newly created connection." The dial is
    ///   closed. (The RFC 4724 §4.2 override is for the *peer* reconnecting
    ///   after a restart; our own stale dial is not that.)
    ///
    /// A staged late dial gets our OPEN at once, like an inbound candidate
    /// (see `stage_collision_candidate`), so the §6.8 decision never waits on
    /// an OPEN that the peer's own candidate is withholding. A connection
    /// closed here, without being staged, has had no OPEN sent on it, so it
    /// is closed without a NOTIFICATION: RFC 4271 §8.1.1
    /// `SendNOTIFICATIONwithoutOPEN` is not supported, and "Without this
    /// optional session attribute, the BGP connection assumes that an OPEN
    /// message must be sent by a peer prior to the peer sending a NOTIFICATION
    /// message."
    fn handle_dial_result(&mut self, result: io::Result<TcpStream>) -> Option<FsmInput> {
        use crate::fsm::State;

        if matches!(
            self.fsm.state(),
            State::Idle | State::Connect | State::Active
        ) {
            return Some(match result {
                Ok(stream) => {
                    self.local_addr = stream.local_addr().ok().map(|a| a.ip());
                    self.transport_identity =
                        connection_identity(&stream, ConnectionOrigin::Outbound);
                    // connect_task is only spawned when connect_factory is Some.
                    self.link = Some(Link::new(self.connect_factory.as_ref().unwrap()(stream)));
                    FsmInput::TcpConnected
                }
                Err(e) => {
                    self.connection_failed(format!("could not connect: {e}"));
                    FsmInput::TcpFailed
                }
            });
        }

        let stream = match result {
            Ok(stream) => stream,
            Err(e) => {
                tracing::debug!(
                    peer = %self.config.peer_addr,
                    error = %e,
                    "outbound dial failed after an inbound connection was adopted; \
                     keeping the adopted connection"
                );
                return None;
            }
        };

        match self.fsm.state() {
            State::OpenSent | State::OpenConfirm if self.pending_collision_candidate.is_none() => {
                tracing::debug!(
                    peer = %self.config.peer_addr,
                    "outbound dial completed after an inbound connection was adopted; \
                     tracking it as a collision candidate (RFC 4271 §6.8)"
                );
                self.stage_collision_candidate(
                    stream,
                    ConnectionOrigin::Outbound,
                    CollisionPurpose::Collision,
                );
            }
            state => {
                // Established (§6.8 closes the new connection), or a candidate
                // already staged (only one at a time, as for inbound ones).
                tracing::debug!(
                    peer = %self.config.peer_addr,
                    fsm_state = ?state,
                    "outbound dial completed after an inbound connection was adopted; \
                     closing it and keeping the adopted connection"
                );
                drop(stream);
            }
        }
        None
    }

    /// Starts the outbound TCP connection to the peer.
    fn start_dial(&self) -> JoinHandle<io::Result<TcpStream>> {
        #[cfg(test)]
        if let Some(dials) = &self.test_dials {
            let (done, result) = tokio::sync::oneshot::channel();
            let _ = dials.send(done);
            return tokio::spawn(async move {
                result
                    .await
                    .unwrap_or_else(|_| Err(io::Error::other("test dial abandoned")))
            });
        }
        let addr = self.config.peer_addr;
        let md5_auth = self.config.tcp_md5.clone();
        let ttl = self.config.ttl;
        tokio::spawn(async move {
            tcp_connect(&tcp_md5::KernelTcpMd5, addr, md5_auth.as_ref(), ttl).await
        })
    }

    /// Wraps `stream` via `connect_factory` and stores it as
    /// `pending_collision_candidate`, starting the OPEN-wait deadline. A
    /// no-op (drops `stream`) if no `connect_factory` is configured
    /// (injected-transport/test mode without one set up), or if the
    /// identity can't be determined (conservatively refuse to stage
    /// something we can't ever prove is a genuine reversed pair). `origin`
    /// is `Inbound` for a connection from `SessionCommand::IncomingConnection`
    /// and `Outbound` for this session's own dial completing late (see
    /// `handle_dial_result`).
    ///
    /// `purpose` is fixed here, at staging time, from the primary's state at
    /// this exact moment — see `CollisionPurpose` for why it must not be
    /// re-derived later from whatever the primary's state has become by the
    /// time the candidate is actually resolved.
    ///
    /// A `Collision`-purpose candidate is sent our OPEN here, before anything
    /// is read from it (issues #364 review, #366). RFC 4271 §8.2.1: "For each
    /// incoming connection, a state machine MUST be instantiated", and "Each
    /// FSM corresponds to exactly one TCP connection". That machine is in
    /// Connect or Active, where Event 16 or 17 has the local system "send[]
    /// an OPEN message to its peer" (§8.2.2), and §6.8 picks the survivor
    /// "Upon receipt of an OPEN message". Holding the OPEN back until the
    /// candidate is adopted deadlocks two speakers that each track the other's
    /// connection as a candidate: each primary waits for an OPEN only the
    /// other side's adoption would send. The OPEN is the one already sent on
    /// the primary (`Fsm::current_open`); if the candidate is adopted, the FSM
    /// does not send it again (`try_resolve_pending_candidate`).
    ///
    /// A `GracefulRestart`-purpose candidate is staged while the primary is
    /// Established, so there is no current OPEN to repeat: the next one is
    /// built from the reconnect capabilities only when the FSM restarts on
    /// adoption. It also cannot deadlock: RFC 4724 §4.2's reconnecting peer
    /// holds this connection as its own primary, which has already sent its
    /// OPEN, and adoption answers that OPEN with ours.
    fn stage_collision_candidate(
        &mut self,
        stream: TcpStream,
        origin: ConnectionOrigin,
        purpose: CollisionPurpose,
    ) {
        let Some(identity) = connection_identity(&stream, origin) else {
            return;
        };
        let Some(factory) = &self.connect_factory else {
            return;
        };
        let mut link = Link::new(factory(stream));
        let sent_open = match purpose {
            CollisionPurpose::Collision => {
                let Some(open) = self.fsm.current_open() else {
                    return;
                };
                // Written now if the socket takes it, otherwise by the
                // candidate's own flush in `wait_for_input`.
                let sent = link.out.queue(BgpMessage::Open(open.clone())).is_ok()
                    && !matches!(link.out.try_flush(), Some(Err(_)));
                if !sent {
                    tracing::debug!(
                        peer = %self.config.peer_addr,
                        "could not send our OPEN on a collision candidate; dropping it"
                    );
                    return;
                }
                // The candidate is in OpenSent now: our OPEN on it advertised
                // what it may be sent (`receive_limit`).
                link.reader.set_receive_limit(receive_limit(
                    crate::fsm::State::OpenSent,
                    &open.capabilities,
                ));
                Some(open)
            }
            CollisionPurpose::GracefulRestart => None,
        };
        self.pending_collision_candidate = Some(CollisionCandidate {
            link,
            identity,
            open: None,
            purpose,
            sent_open,
            failure_counted: false,
        });
        self.deadlines.arm(
            Timer::CandidateOpen,
            Instant::now() + self.collision_candidate_open_timeout,
        );
    }

    /// Notes the NOTIFICATION with which the peer closes a collision candidate:
    /// the same line as the session's own connection (ADR-079), marked as the
    /// candidate's.
    fn log_candidate_notification(&self, notification: &NotificationMessage, in_full: bool) {
        log_notification_received(
            self.config.peer_addr.ip(),
            notification,
            Connection::CollisionCandidate { in_full },
        );
        log_shutdown_communication(self.config.peer_addr, notification, in_full);
        tracing::debug!(
            peer = %self.config.peer_addr,
            notification = ?notification,
            "collision candidate closed with a NOTIFICATION; dropping it"
        );
    }

    /// Answers a candidate whose OPEN failed validation with `notification`
    /// and drops it. A fresh connection has an empty send buffer; if it still
    /// cannot take the NOTIFICATION at once, it is dropped without waiting.
    fn reject_candidate_open(
        &self,
        mut candidate: CollisionCandidate<T>,
        notification: NotificationMessage,
        in_full: bool,
    ) {
        log_notification_sent(
            self.config.peer_addr.ip(),
            &notification,
            Connection::CollisionCandidate { in_full },
        );
        if candidate
            .link
            .out
            .queue(BgpMessage::Notification(notification))
            .is_ok()
        {
            let _ = candidate.link.out.try_flush();
        }
    }

    /// The peer is closing `candidate` itself, with `n` in place of an OPEN. A
    /// candidate that has our OPEN is in `OpenSent`, where RFC 4271 §8.2.2
    /// answers a version error (Event 24) with nothing and any other
    /// NOTIFICATION (Event 25) with an FSM Error, as the session's own
    /// connection does (`Fsm::on_open_sent`). `close_candidate` sends nothing
    /// to one that has not had our OPEN.
    fn close_notified_candidate(
        &mut self,
        candidate: CollisionCandidate<T>,
        n: NotificationMessage,
    ) {
        let in_full = self.refuse(Refusal::PeerNotification);
        self.log_candidate_notification(&n, in_full);
        if let Some(sent) = &candidate.sent_open {
            self.fsm.note_candidate_refusal(sent, &n);
        }
        if refuses_retry(&n) && candidate.purpose == CollisionPurpose::Collision {
            self.count_candidate_refusal(candidate.failure_counted);
        }
        if crate::fsm::is_version_error(&n) {
            drop(candidate);
        } else {
            self.close_candidate(
                candidate,
                NotificationMessage {
                    error: NotificationError::FsmErrorOpenSent,
                    data: vec![BgpMessage::Notification(n).type_code()],
                },
                in_full,
            );
        }
    }

    /// The peer has refused the attempt on a collision candidate. RFC 4486 §4
    /// bounds the attempts it refuses (#647), and this one counts whether the
    /// session's own connection fails before the refusal or after it.
    /// `failure_counted` is the candidate's: damping has counted the attempt
    /// it belongs to as a failure.
    fn count_candidate_refusal(&mut self, failure_counted: bool) {
        use crate::fsm::State;

        if failure_counted {
            if !self.damping.failed_attempt_was_refused() && self.fsm.state() == State::Idle {
                self.deadlines.cancel(Timer::IdleHold);
                self.retries_exhausted = true;
            }
        } else if matches!(
            self.fsm.state(),
            // In Connect and Active the attempt goes on: a connection that
            // fails in OpenSent takes the session to Active, to dial again.
            State::Connect | State::Active | State::OpenSent | State::OpenConfirm
        ) {
            self.damping.refused_on_the_other_connection();
        }
    }

    /// Handles the first message read from a staged collision candidate
    /// (called from `wait_for_input`'s select loop once
    /// `pending_collision_candidate` produces one — only fires while
    /// `open` is still `None`, i.e. before the candidate has proven itself;
    /// see `wait_for_input`).
    ///
    /// Validates the OPEN (RFC 4271 §6.2 — version, BGP Identifier, peer
    /// AS, hold time; RFC 5492 §3 required capabilities; RFC 9234 §5.1 Role
    /// compatibility) and the reversed-pair endpoint check (RFC 4271 §6.8)
    /// immediately — both are already fully knowable and don't depend on
    /// anything the primary connection might still be waiting on. Anything
    /// other than a valid OPEN from a genuine reversed pair means the
    /// candidate is dropped here and now; the existing connection (if any)
    /// is never touched.
    ///
    /// A candidate that clears both checks isn't necessarily *decided* yet
    /// — seeing `try_resolve_pending_candidate`.
    fn handle_collision_candidate_message(
        &mut self,
        msg: Option<Result<BgpMessage, FramingError>>,
    ) {
        let Some(mut candidate) = self.pending_collision_candidate.take() else {
            return;
        };
        self.deadlines.cancel(Timer::CandidateOpen);

        let open = match msg {
            Some(Ok(BgpMessage::Open(open))) => open,
            Some(Ok(BgpMessage::Notification(n))) => {
                self.close_notified_candidate(candidate, n);
                return;
            }
            Some(Ok(other)) => {
                tracing::debug!(
                    peer = %self.config.peer_addr,
                    message = ?other,
                    "collision candidate's first message was not an OPEN; dropping it"
                );
                // RFC 4271 §8.2.2 OpenSent, "any other event": "sends the
                // NOTIFICATION with the Error Code Finite State Machine
                // Error"; RFC 6608 §4, subcode 1, data the message type.
                let in_full = self.refuse(Refusal::Open);
                self.close_candidate(
                    candidate,
                    NotificationMessage {
                        error: NotificationError::FsmErrorOpenSent,
                        data: vec![other.type_code()],
                    },
                    in_full,
                );
                return;
            }
            Some(Err(e)) => {
                self.close_unreadable_candidate(candidate, &e);
                return;
            }
            None => {
                tracing::debug!(
                    peer = %self.config.peer_addr,
                    "collision candidate closed before sending an OPEN; dropping it"
                );
                drop(candidate);
                return;
            }
        };

        let in_full = self.refusal_log.has_room(Instant::now());
        if let Err((error, data)) = self.fsm.validate_open(&open, in_full) {
            let in_full = self.refuse(Refusal::Open);
            warn_or_debug!(
                in_full,
                peer = %self.config.peer_addr,
                candidate_bgp_id = %open.bgp_id,
                error = ?error,
                "rejecting collision candidate: OPEN failed validation; \
                 existing connection (if any) left undisturbed"
            );
            self.reject_candidate_open(candidate, NotificationMessage { error, data }, in_full);
            return;
        }

        // RFC 4271 §6.8's own collision definition only applies to a
        // genuine reversed pair. This check doesn't depend on any
        // FSM-state-specific logic, so it comes before
        // `try_resolve_pending_candidate`. Skipped entirely for a GR-purpose
        // candidate (not a simultaneous-dial scenario at all — see that
        // function's doc comment).
        //
        // Gated on `candidate.purpose` (fixed at staging time), not on
        // `self.fsm.state()` right now — the primary may have already moved
        // on from OpenSent/OpenConfirm to Established by the time this
        // candidate's OPEN arrives, and re-deriving "is this a collision
        // candidate" from the *current* state would wrongly skip the check
        // for what was, in fact, staged as a genuine §6.8 collision
        // candidate. See `CollisionPurpose`.
        //
        // The one exception: the connection it was staged against has
        // already failed, and the FSM is in Idle, Connect or Active with no
        // connection at all. §6.8: "a connection collision cannot be detected
        // with connections that are in Idle, Connect, or Active states".
        // There is nothing left to collide with, and the candidate (which
        // already has our OPEN) is a connection with a state machine of its
        // own (§8.2.1); `try_resolve_pending_candidate` decides whether the
        // session carries on over it. Comparing it with the identity of a
        // connection that is gone would reject it whatever that decision.
        let primary_gone =
            matches!(
                self.fsm.state(),
                crate::fsm::State::Idle | crate::fsm::State::Connect | crate::fsm::State::Active
            ) && !crate::mutants::active(crate::mutants::Mutant::CandidatePairedWithFailedPrimary);
        let needs_reversed_pair = candidate.purpose == CollisionPurpose::Collision && !primary_gone;
        if needs_reversed_pair
            && !self
                .transport_identity
                .is_some_and(|e| e.is_reversed_pair_with(candidate.identity))
        {
            let in_full = self.refuse(Refusal::Collision);
            warn_or_debug!(
                in_full,
                peer = %self.config.peer_addr,
                candidate_bgp_id = %open.bgp_id,
                candidate_identity = ?candidate.identity,
                existing_identity = ?self.transport_identity,
                "rejecting collision candidate: not a reversed-direction TCP \
                 pair per RFC 4271 §6.8"
            );
            // Not a collision, so not "Connection Collision Resolution". RFC
            // 4486 §4: a speaker that decides "to disallow a BGP connection
            // ... after the speaker accepts a transport protocol connection"
            // SHOULD send Cease / "Connection Rejected".
            self.close_candidate(candidate, cease(CeaseError::ConnectionRejected), in_full);
            return;
        }

        candidate.open = Some(open);
        self.pending_collision_candidate = Some(candidate);
        #[cfg(test)]
        if let Some(validated) = &self.test_candidate_validated {
            let _ = validated.send(self.fsm.state());
        }
        self.try_resolve_pending_candidate();
    }

    /// Close a candidate whose first message could not be read.
    ///
    /// Our OPEN is out and this was the first thing back, so a decode error
    /// gets what it would on the session's own connection in `OpenSent`.
    fn close_unreadable_candidate(&mut self, candidate: CollisionCandidate<T>, e: &FramingError) {
        tracing::debug!(
            peer = %self.config.peer_addr,
            error = %e,
            "could not read the collision candidate's OPEN; dropping it"
        );
        if let FramingError::Codec(failure) = e
            && let Some(notification) = failure.reply_in_open_sent()
        {
            let in_full = self.refuse(Refusal::Open);
            self.close_candidate(candidate, notification, in_full);
        }
    }

    /// Attempts to resolve a staged, already-validated collision candidate
    /// (`pending_collision_candidate.open.is_some()`) against the *current*
    /// primary-connection state. Called right after a candidate clears
    /// validation, and after every `FsmInput` `run()` processes. A no-op
    /// when there's no candidate or it hasn't validated an OPEN yet.
    ///
    /// RFC 4271 §6.8's collision-resolution procedure only triggers when an
    /// existing connection's peer BGP Identifier equals the *new*
    /// connection's, as carried in its own OPEN message. In `OpenSent` that
    /// is not known, and §6.8 doesn't sanction examining such a connection
    /// except "if [the implementation] knows the BGP Identifier of the peer
    /// by means outside of the protocol", which this one has no way to do.
    /// So neither connection is closed: the candidate goes on, as its own
    /// state machine would (§8.2.2 `OpenSent`, Event 19), and the primary
    /// becomes the candidate until its own OPEN arrives
    /// (`swap_with_candidate`, #791).
    ///
    /// Also applies the identical identity gap fix to the RFC 4724 §4.2 GR
    /// override, which previously had no identity check at all — any second
    /// incoming connection while Established-with-GR unconditionally
    /// displaced the live session.
    ///
    /// Every branch below is additionally gated on `candidate.purpose`
    /// (fixed at staging time — see `CollisionPurpose`), never solely on
    /// `self.fsm.state()` as it stands *now*. A candidate staged as an RFC
    /// 4271 §6.8 collision candidate (while the primary was still
    /// `OpenSent`/`OpenConfirm`) must never be adopted via the RFC 4724
    /// §4.2 GR path just because the primary went on to negotiate GR and
    /// reach `Established` while the candidate was still pending — that
    /// would displace a healthy, just-established primary based on stale
    /// context from before it ever finished its own handshake.
    ///
    /// A candidate adopted after the primary failed goes through the FSM's
    /// own transitions: from Idle by Event 5 into Active (issue #165), then
    /// Event 17 into `OpenSent` and its OPEN into `OpenConfirm`. It is
    /// Established only when its KEEPALIVE arrives, like any connection.
    fn try_resolve_pending_candidate(&mut self) {
        use crate::fsm::State;

        let Some(candidate) = &self.pending_collision_candidate else {
            return;
        };
        let Some(open) = candidate.open.clone() else {
            return;
        };
        let purpose = candidate.purpose;
        let origin = candidate.identity.origin;

        if purpose == CollisionPurpose::Collision
            && self.fsm.state() == State::OpenSent
            && !crate::mutants::active(crate::mutants::Mutant::SecondConnectionWaitsInOpenSent)
        {
            self.swap_with_candidate();
            return;
        }

        // `None` defers the decision.
        let Some(decision) = self.candidate_decision(purpose, origin, &open) else {
            return;
        };

        let candidate = self
            .pending_collision_candidate
            .take()
            .expect("checked Some above; state() calls above don't touch this field");

        if let Err(notification) = decision {
            let in_full = self.refuse(Refusal::Collision);
            warn_or_debug!(
                in_full,
                peer = %self.config.peer_addr,
                candidate_bgp_id = %open.bgp_id,
                fsm_state = ?self.fsm.state(),
                notification = ?notification.error,
                "closing collision candidate: it lost the RFC 4271 §6.8 collision, \
                 its BGP Identifier does not match the existing connection's peer, \
                 or the existing connection has moved on"
            );
            self.close_candidate(candidate, notification, in_full);
            return;
        }

        match self.fsm.state() {
            // In `OpenSent` a `Collision` candidate has changed places above
            // and any other is refused, so none is adopted.
            State::OpenSent => unreachable!(
                "try_resolve_pending_candidate: adopting is unreachable while OpenSent"
            ),
            State::OpenConfirm => {
                tracing::info!(
                    peer = %self.config.peer_addr,
                    local_bgp_id = %self.config.local_bgp_id,
                    candidate_bgp_id = %open.bgp_id,
                    "BGP collision: adopting validated candidate connection, closing existing"
                );
                let outputs = self.fsm.process(FsmInput::CollisionDetected);
                // The FSM has given this connection up. That the Cease could
                // not be written on it is no failure of the candidate's.
                let _ = self.execute(outputs);
            }
            State::Established => {
                tracing::info!(
                    peer = %self.config.peer_addr,
                    candidate_bgp_id = %open.bgp_id,
                    "BGP collision: the peer's Graceful Restart capability lists a family \
                     (RFC 4724 §5); adopting the validated incoming connection over the \
                     presumed-dead Established session"
                );
                count_gr_collision_override(self.config.peer_addr.ip());
                // execute() reads self.termination_reason when it forwards
                // FsmOutput::SessionTerminated — set it explicitly rather than
                // relying on whatever the field last held, since this call
                // bypasses run()'s normal set-before-process step. RFC 4724
                // §4.2 treats an undetected old-connection death as the same
                // "unclean" case the daemon's GR helper-mode entry already
                // keys on (TerminationReason::Unclean).
                self.termination_reason = TerminationReason::Unclean;
                let outputs = self.fsm.process(FsmInput::CollisionDetected);
                // Sends nothing (RFC 4724 §5), so no send can fail.
                let _ = self.execute(outputs);
            }
            // The session's connection failed and took it to Idle (issue
            // #165). RFC 4271 §8.2.2 Idle ignores Events 17 and 19 ("Any
            // other event (Events 9-12, 15-28) received in the Idle state does
            // not cause change in the state of the local system"), so the
            // TcpConnected and OPEN fed below would be dropped, leaving the
            // candidate installed but unanswered. The candidate is a
            // connection with its own state machine (§8.2.1), which the
            // failure of the other connection did not touch; the session
            // carries on over it by the only way out of Idle that does not
            // dial: Event 5, `AutomaticStart_with_PassiveTcpEstablishment`,
            // into Active. `candidate_decision` only lets this happen while an
            // automatic restart is pending.
            State::Idle
                if !crate::mutants::active(crate::mutants::Mutant::HalfOpenAdoptionInIdle) =>
            {
                tracing::info!(
                    peer = %self.config.peer_addr,
                    candidate_bgp_id = %open.bgp_id,
                    "the session's connection failed; carrying on over the validated \
                     collision candidate"
                );
                let outputs = self.fsm.process(FsmInput::AutomaticStartPassive);
                // Sends nothing, so no send can fail.
                let _ = self.execute(outputs);
                if self.fsm.state() == State::Idle {
                    // The FSM would not start (RFC 7607 §2, a local AS of 0):
                    // Idle still refuses the connection.
                    let in_full = self.refuse(Refusal::Collision);
                    self.close_candidate(candidate, cease(CeaseError::ConnectionRejected), in_full);
                    return;
                }
            }
            State::Idle | State::Connect | State::Active => {
                // Nothing to tear down.
            }
        }

        self.adopt_candidate(candidate, open);
    }

    /// The candidate's OPEN is valid and the session's own connection, in
    /// `OpenSent`, has not had one: the two change places (#791).
    ///
    /// RFC 4271 §8.2.2 `OpenSent`, Event 19: the candidate's machine "sends a
    /// KEEPALIVE message" and "changes its state to `OpenConfirm`". §6.8 has
    /// "connections that are in the `OpenConfirm` state" to examine, and there
    /// is none, so nothing is closed yet. Our OPEN has gone out on both
    /// connections, so both are in `OpenSent`, and the one state machine can
    /// stand for either: it follows the connection that moves on. The other
    /// waits for its OPEN as the candidate, and if that comes, §6.8 is decided
    /// then (see `candidate_decision`).
    ///
    /// Does nothing if there are no two such connections to exchange.
    fn swap_with_candidate(&mut self) {
        let (Some(link), Some(candidate), Some(identity)) = (
            self.link.as_mut(),
            self.pending_collision_candidate.as_mut(),
            self.transport_identity,
        ) else {
            return;
        };
        let Some(open) = candidate.open.take() else {
            return;
        };
        std::mem::swap(link, &mut candidate.link);
        self.transport_identity = Some(candidate.identity);
        self.local_addr = Some(candidate.identity.local);
        candidate.identity = identity;
        let sent_on_ours = self.fsm.current_open();
        if let Some(sent) = std::mem::replace(&mut candidate.sent_open, sent_on_ours) {
            self.fsm.current_open_was(&sent);
        }
        // As when a candidate is adopted: an earlier connection that failed
        // while this one waited was the loss of a duplicate.
        if std::mem::take(&mut candidate.failure_counted) {
            self.damping.attempt_goes_on();
        }
        // The HoldTimer that connection has been running since our OPEN still
        // ends the wait for the peer's (§8.2.2 `OpenSent`, Event 10). Read
        // before the FSM restarts the timer for the other connection.
        let limit = Instant::now() + self.collision_candidate_open_timeout;
        let until = self
            .deadlines
            .get(Timer::Hold)
            .map_or(limit, |hold| hold.min(limit));
        self.deadlines.arm(Timer::CandidateOpen, until);
        tracing::info!(
            peer = %self.config.peer_addr,
            peer_bgp_id = %open.bgp_id,
            "the peer's OPEN came on a second connection first; carrying on over that one"
        );
        let outputs = self
            .fsm
            .process(FsmInput::MessageReceived(BgpMessage::Open(open)));
        if !self.execute(outputs) {
            self.write_failed();
        }
    }

    /// Makes `candidate`, whose OPEN is `open`, the session's connection. The
    /// FSM is in Active or Connect.
    fn adopt_candidate(&mut self, candidate: CollisionCandidate<T>, open: OpenMessage) {
        self.retries_exhausted = false;
        if candidate.failure_counted {
            self.damping.attempt_goes_on();
        }
        let sent_open = candidate.sent_open;
        self.link = Some(candidate.link);
        self.transport_identity = Some(candidate.identity);
        self.local_addr = Some(candidate.identity.local);
        // Drive both follow-up transitions synchronously here rather than
        // via the wait_for_input()/pending_input bypass (which only holds
        // one queued input): TcpConnected (Active/whatever-state -> OpenSent,
        // sends our OPEN), then the candidate's already-validated OPEN
        // (OpenSent -> OpenConfirm, sends our KEEPALIVE) — it was already
        // consumed reading it off the wire, so it can't be read again.
        //
        // A candidate staged with our OPEN already has it: the peer has seen
        // one OPEN on this connection, and a second would be an unexpected
        // message there (RFC 6608 §4). The FSM builds the same message
        // (`Fsm::current_open`), so that one is withheld. Told of it, because
        // the next OPEN could otherwise differ in its capabilities (RFC 5492
        // §3): the peer refused them on the other connection, or this one was
        // sent without them.
        if let Some(sent) = &sent_open {
            self.fsm.next_open_was_sent(sent);
        }
        let mut outputs = self.fsm.process(FsmInput::TcpConnected);
        if let Some(sent) = &sent_open {
            outputs.retain(|output| match output {
                FsmOutput::SendMessage(BgpMessage::Open(o)) if o == sent => false,
                FsmOutput::SendMessage(BgpMessage::Open(_)) => {
                    tracing::warn!(
                        peer = %self.config.peer_addr,
                        "the OPEN for an adopted collision candidate differs from the one \
                         already sent on it; sending it as well"
                    );
                    true
                }
                _ => true,
            });
        }
        let open_sent = self.execute(outputs);
        // The peer's OPEN had arrived before ours could fail, so the FSM hears
        // of it first, and of the failure in OpenConfirm either way.
        let outputs = self
            .fsm
            .process(FsmInput::MessageReceived(BgpMessage::Open(open)));
        let keepalive_sent = self.execute(outputs);
        if !(open_sent && keepalive_sent) {
            self.write_failed();
        }
    }

    /// The decision `try_resolve_pending_candidate` acts on, for a validated
    /// candidate whose OPEN is `open`: `None` to wait, `Ok` to adopt it, or
    /// `Err` with the NOTIFICATION that closes it.
    fn candidate_decision(
        &self,
        purpose: CollisionPurpose,
        origin: ConnectionOrigin,
        open: &OpenMessage,
    ) -> Option<Result<(), NotificationMessage>> {
        use crate::fsm::State;

        // `Ok` adopts the candidate; `Err` closes it with that NOTIFICATION
        // (sent only if our OPEN went out on it, see `close_candidate`).
        let collision_lost = || cease(CeaseError::ConnectionCollisionResolution);
        let rejected = || cease(CeaseError::ConnectionRejected);
        let decision = match self.fsm.state() {
            // Not reached outside a negative control: such a candidate has
            // changed places with the primary (`swap_with_candidate`).
            // A GR-purpose candidate has no business seeing
            // OpenSent (GR candidates are only ever staged while
            // Established) — stale context from a primary that has since
            // cycled all the way back through a fresh reconnect; drop it.
            State::OpenSent if purpose == CollisionPurpose::Collision => return None,

            // The existing connection's peer ID IS known — RFC 4271 §6.8
            // only applies when it equals the candidate's. If it doesn't,
            // this isn't a genuine collision with the existing connection;
            // reject the candidate rather than letting an unexpected
            // identity influence it. Not reachable for a GR-purpose
            // candidate (staged only while Established) except via the same
            // stale-context path as the OpenSent arm above.
            //
            // A candidate that loses is closed "by sending the NOTIFICATION
            // message with the Error Code Cease" (§6.8), subcode "Connection
            // Collision Resolution" (RFC 4486 §4). One whose identifier does
            // not match was not in a collision: Cease / "Connection Rejected"
            // (RFC 4486 §4, a connection disallowed "after the speaker
            // accepts a transport protocol connection").
            State::OpenConfirm if purpose == CollisionPurpose::Collision => {
                match self.fsm.peer_bgp_id() {
                    Some(existing_id) if existing_id == open.bgp_id => {
                        let (local_as, remote_as) = self.fsm.collision_as_numbers(open);
                        let local = (self.config.local_bgp_id, local_as);
                        let remote = (open.bgp_id, remote_as);
                        if candidate_wins_collision(origin, local, remote) {
                            Ok(())
                        } else {
                            Err(collision_lost())
                        }
                    }
                    Some(_) => Err(rejected()),
                    None => return None, // Shouldn't happen in OpenConfirm; wait rather than guess.
                }
            }

            // RFC 4724 §4.2 override: only a reconnection *by the same peer*
            // may silently displace the live session. Not gated on the
            // reversed-pair check — GR reconnection ("old TCP died, same
            // peer dialed in again") isn't RFC 4271 §6.8's simultaneous-dial
            // scenario and has no such requirement. Requires the candidate
            // to have actually been staged as a GR reconnect — a
            // Collision-purpose candidate reaching this arm means the
            // primary completed its handshake while the candidate was still
            // pending; that candidate keeps its original §6.8 meaning and
            // must not be reinterpreted as a GR reconnect just because GR
            // happened to be negotiated on the primary's new session.
            State::Established
                if purpose == CollisionPurpose::GracefulRestart
                    && self.fsm.peer_has_graceful_restart() =>
            {
                if self.fsm.peer_bgp_id() == Some(open.bgp_id) {
                    Ok(())
                } else {
                    Err(rejected())
                }
            }

            // The connection this candidate was staged against (or that
            // overtook it, `swap_with_candidate`) is already gone —
            // nothing left to protect. Adopt it directly, same as a fresh
            // accepted connection. (A deliberate teardown is handled
            // earlier, in `run()`, by evicting the candidate outright
            // before this function ever sees it — so reaching this arm
            // always means a genuine primary failure.)
            //
            // In Idle (issue #165) only while the session is to start again
            // by itself (`IdleHoldTimer` armed): the candidate then completes
            // its own handshake (see `try_resolve_pending_candidate`). Or while
            // this candidate is what is left of the last attempt RFC 4486 §4's
            // bound allows (`retries_exhausted`, #647): it is no further retry.
            // With no automatic restart pending otherwise — an OPEN rejection
            // the FSM does not retry — the session stays down, and Idle
            // "refuses all incoming BGP connections for this peer" (RFC 4271
            // §8.2.2). A candidate disallowed after its transport connection
            // was accepted gets Cease / Connection Rejected (RFC 4486 §4).
            State::Idle
                if self.deadlines.get(Timer::IdleHold).is_none()
                    && !(self.retries_exhausted && purpose == CollisionPurpose::Collision)
                    && !crate::mutants::active(crate::mutants::Mutant::HeldDownSessionRevived) =>
            {
                Err(rejected())
            }
            State::Idle | State::Connect | State::Active
                if crate::mutants::active(
                    crate::mutants::Mutant::CandidateNotAdoptedAfterPrimaryFails,
                ) =>
            {
                Err(rejected())
            }
            State::Idle | State::Connect | State::Active => Ok(()),

            // Every other combination is stale context: a GR-purpose
            // candidate seeing OpenSent/OpenConfirm (the primary cycled all
            // the way back through a fresh reconnect since staging), a
            // Collision-purpose candidate seeing OpenConfirm with a
            // mismatched peer ID, or Established with either a
            // Collision-purpose candidate (the primary completed its
            // handshake while this candidate was still pending — it keeps
            // its original §6.8 meaning, not a GR reconnect) or a
            // GR-purpose candidate whose GR negotiation no longer holds.
            // Drop it rather than risk disrupting an unrelated, healthy
            // connection. A Collision-purpose candidate from the Established
            // peer itself is §6.8's "connection collision with an existing
            // BGP connection that is in the Established state", which "causes
            // closing of the newly created connection". One with another
            // identifier was not in a collision.
            State::Established
                if purpose == CollisionPurpose::Collision
                    && self.fsm.peer_bgp_id() == Some(open.bgp_id) =>
            {
                Err(collision_lost())
            }
            State::OpenSent | State::OpenConfirm | State::Established => Err(rejected()),
        };
        Some(decision)
    }

    /// Execute a batch of FSM outputs. Never blocks. Returns `false` if a TCP
    /// send failed; the caller then calls [`Self::write_failed`], unless the
    /// FSM has given that connection up already.
    ///
    /// A failed send drops the connection but does not abandon the batch. The
    /// FSM has already changed state, so the outputs that follow (timers,
    /// `SessionTerminated`) will not be produced again: from `Idle` the
    /// `TcpFailed` fed back is ignored. Later sends find no transport and are
    /// skipped.
    fn execute(&mut self, outputs: Vec<FsmOutput>) -> bool {
        let mut all_sent = true;
        for output in outputs {
            match output {
                FsmOutput::InitiateTcpConnect => {
                    if let Some(t) = self.pending_transport.take() {
                        // Injected-transport path: activate immediately and queue
                        // TcpConnected so the FSM advances on the next loop tick.
                        // No real TcpStream here, so no endpoints to capture —
                        // harmless, since this test/mock-only path never stages
                        // a real collision candidate to compare against. The
                        // transport says what its local address is, if any.
                        self.local_addr = t.local_addr();
                        self.link = Some(Link::new(t));
                        self.pending_input = Some(FsmInput::TcpConnected);
                    } else if self.connect_factory.is_some() {
                        // RFC 4271 §8.2.2 Connect, Event 9: "drops the TCP
                        // connection, ... initiates a TCP connection". A dial
                        // still in flight from the previous attempt is
                        // aborted, not left to complete unobserved.
                        if let Some(stale) = self.connect_task.take() {
                            stale.abort();
                        }
                        self.connect_task = Some(self.start_dial());
                    } else {
                        // Injected-transport mode with no transport remaining — signal
                        // failure so the FSM can back off rather than hanging forever.
                        self.pending_input = Some(FsmInput::TcpFailed);
                    }
                }
                FsmOutput::CloseTcpConnection => {
                    self.close_connection();
                }
                FsmOutput::SendMessage(msg) => {
                    all_sent &= self.send_message(msg);
                }
                FsmOutput::StartHoldTimer(d) => {
                    self.arm_hold_timer(d);
                }
                FsmOutput::StopHoldTimer => {
                    self.deadlines.cancel(Timer::Hold);
                }
                FsmOutput::StartKeepaliveTimer(d) => {
                    self.keepalive_interval = Some(d);
                    self.arm_keepalive_timer(d);
                }
                FsmOutput::StopKeepaliveTimer => {
                    self.deadlines.cancel(Timer::Keepalive);
                }
                FsmOutput::StartSendHoldTimer(d) => {
                    self.send_hold_interval = Some(d);
                    self.deadlines.arm(Timer::SendHold, Instant::now() + d);
                }
                FsmOutput::StopSendHoldTimer => {
                    self.send_hold_interval = None;
                    self.deadlines.cancel(Timer::SendHold);
                    self.deadlines.cancel(Timer::SendHoldCheck);
                }
                FsmOutput::StartConnectRetryTimer(_) => self.arm_connect_retry_timer(),
                FsmOutput::StopConnectRetryTimer => {
                    self.deadlines.cancel(Timer::ConnectRetry);
                }
                FsmOutput::StartIdleHoldTimer => self.start_idle_hold_timer(),
                FsmOutput::StopIdleHoldTimer => {
                    self.deadlines.cancel(Timer::IdleHold);
                }
                FsmOutput::SessionEstablished(mut info) => {
                    self.damping.established(Instant::now());
                    self.failure_log.start_over();
                    #[cfg(feature = "lab-mutants")]
                    crate::lab_mutant::established();
                    // What the OPEN on this connection said, which is not
                    // necessarily what the session was configured with.
                    let local = self.fsm.local_capabilities();
                    // RFC 8654 §3, §4: advertising Extended Message states
                    // what the advertiser can receive, so each direction
                    // follows the receiver's advertisement alone. What is
                    // received has followed ours since our OPEN went out
                    // (`receive_limit`, set at the end of `execute`). What is
                    // sent waits until now: "MAY send ... only if the BGP
                    // Extended Message Capability was received from that
                    // peer". Before Established only OPEN, KEEPALIVE and
                    // NOTIFICATION are sent, and a NOTIFICATION cut to 4,096
                    // octets is within what any peer accepts (§5).
                    let send_limit = MessageSizeLimit::advertised_by(&info.peer_capabilities);
                    // RFC 6793 §4: the AS-number width of AS_PATH / AGGREGATOR
                    // is a bilateral decision — advertised to *and* received
                    // from the peer. Decided here, once; the codec only
                    // ever receives the result.
                    let asn_width = AsnWidth::negotiate(local, &info.peer_capabilities);
                    if let Some(link) = &mut self.link {
                        link.out.set_send_limit(send_limit);
                        link.reader.set_asn_width(asn_width);
                        link.out.set_asn_width(asn_width);
                        // RFC 7606 §7.5, §7.9, §7.10 depend on it.
                        link.reader.set_peer_type(info.peer_type);
                    }
                    info.local_addr = self.local_addr;
                    // Asked of the connection the session now runs on, so a
                    // collision can't leave the other one's OPENs here.
                    info.connection = self.link.as_ref().and_then(Link::record);
                    info.updates = Some(self.open_updates());
                    self.events.push(SessionEvent::Established(info));
                }
                FsmOutput::SessionTerminated => {
                    // Closes the queue: what it holds was for this session.
                    self.update_rx = None;
                    self.events
                        .push(SessionEvent::Terminated(self.termination_reason.clone()));
                }
                FsmOutput::RouteUpdate(update) => {
                    self.events.push(SessionEvent::RouteUpdate(update));
                }
                FsmOutput::RouteRefreshRequested(afi_safi) => {
                    self.events.push(SessionEvent::RouteRefresh(afi_safi));
                }
            }
        }
        // Every FSM transition passes through here before the next message
        // is read, so the limit is in place for the first one read in the
        // state just entered.
        if let Some(link) = &mut self.link {
            link.reader.set_receive_limit(receive_limit(
                self.fsm.state(),
                self.fsm.local_capabilities(),
            ));
        }
        all_sent
    }

    /// Opens the UPDATE queue of the session that has just reached Established.
    ///
    /// The queue is this session's own: nothing queued for an earlier one can
    /// reach it, however far behind the consumer is (#373). So is the count,
    /// which is the connection's: whatever writes this session's UPDATEs, now
    /// or while closing, adds to it and to no other session's.
    fn open_updates(&mut self) -> SessionUpdates {
        let (updates, update_rx) = mpsc::channel(UPDATE_CHANNEL);
        self.update_rx = Some(update_rx);
        SessionUpdates {
            sender: UpdateSender(updates),
            written: self
                .link
                .as_ref()
                .map(|link| link.out.updates_written().clone())
                .unwrap_or_default(),
            progress: self
                .link
                .as_ref()
                .map(|link| link.out.progress().clone())
                .unwrap_or_default(),
        }
    }

    /// Tells the FSM how a message of its own came to be unsent: the
    /// connection failed (Event 18), or the peer had ended the session first
    /// ([`Self::write_error`]). If this side was closing the connection, the
    /// FSM is done with it and the reason already set stands.
    fn write_failed(&mut self) {
        let input = self.failed_send.take().unwrap_or(FsmInput::TcpFailed);
        if self.fsm.is_established()
            && let Some(n) = received_notification(&input)
        {
            self.termination_reason = TerminationReason::Notification(n.clone());
        }
        self.refused_by_peer = is_refusal(&input);
        let outputs = self.fsm.process(input);
        // No state answers either with a message, so no send can fail.
        let _ = self.execute(outputs);
        self.refused_by_peer = false;
    }

    /// Arm the `IdleHoldTimer` for the next automatic restart, or leave the
    /// session in Idle if RFC 4486 §4's bound on consecutive retries is
    /// reached.
    fn start_idle_hold_timer(&mut self) {
        let now = Instant::now();
        // The lab judge's negative control for the corrected peer (#164,
        // #283): the session stops retrying (`crate::lab_mutant`).
        #[cfg(feature = "lab-mutants")]
        if !crate::lab_mutant::automatic_restart_allowed() {
            self.deadlines.cancel(Timer::IdleHold);
            tracing::warn!(
                peer = %self.config.peer_addr,
                "LAB MUTANT: no automatic restart; the session stays Idle"
            );
            return;
        }
        if let Some(hold) = self.damping.idle_hold(now, self.refused_by_peer) {
            tracing::debug!(
                peer = %self.config.peer_addr,
                idle_hold = ?hold,
                "session is Idle; restarting after the IdleHoldTime"
            );
            self.deadlines.arm(Timer::IdleHold, now + hold);
        } else {
            self.deadlines.cancel(Timer::IdleHold);
            self.retries_exhausted = true;
        }
        // A Graceful Restart candidate is no duplicate: it was made to replace
        // an Established session, whose end counts as always.
        if let Some(candidate) = &mut self.pending_collision_candidate
            && candidate.purpose == CollisionPurpose::Collision
        {
            candidate.failure_counted = true;
        }
    }

    /// Logs what there is to say of an attempt that is over.
    fn report_ended_attempt(&mut self) {
        self.report_failure();
        self.report_retries_stopped();
    }

    /// Says that RFC 4486 §4's bound has stopped the session, once the attempt
    /// that reached it is over: while a collision candidate waits, the attempt
    /// may still establish over that one, and the peer has not refused it.
    fn report_retries_stopped(&mut self) {
        if !self.retries_exhausted || self.pending_collision_candidate.is_some() {
            return;
        }
        self.retries_exhausted = false;
        tracing::error!(
            peer = %self.config.peer_addr,
            limit = ?self.config.idle_hold.cease_retry_limit,
            "the peer keeps refusing the session with a Cease; no more automatic \
             restarts until the session is started again (RFC 4486 §4)"
        );
        metrics::counter!(
            "ironbgp_session_automatic_restarts_stopped_total",
            "peer" => self.config.peer_addr.ip().to_string()
        )
        .increment(1);
    }

    /// Turns one decoded (or failed-to-decode) message from the primary
    /// connection into an FSM input.
    fn handle_primary_message(
        &mut self,
        msg: Option<Result<BgpMessage, FramingError>>,
    ) -> FsmInput {
        match msg {
            Some(Ok(BgpMessage::Notification(n))) => {
                log_notification_received(
                    self.config.peer_addr.ip(),
                    &n,
                    Connection::Session(self.fsm.state()),
                );
                log_shutdown_communication(self.config.peer_addr, &n, true);
                FsmInput::MessageReceived(BgpMessage::Notification(n))
            }
            // A malformed UPDATE is *not* acted on here. The transport only
            // classifies it (pure, no I/O) and hands the result to the FSM,
            // which applies RFC 4271 §8.2.2's per-state rules first and only
            // then — in Established — lets the RFC 7606 recovery take effect.
            // There is deliberately no path from here to the event channel.
            Some(Ok(BgpMessage::MalformedUpdate(m))) => {
                self.malformed_log
                    .report(self.config.peer_addr.ip(), &m, Instant::now());
                if let Some(due) = self.malformed_log.summary_due() {
                    self.deadlines.arm(Timer::MalformedSummary, due);
                }
                FsmInput::MalformedUpdate(UpdateRecovery::classify(*m))
            }
            Some(Ok(m)) => FsmInput::MessageReceived(m),
            // RFC 4271 §6: a message that does not decode is a protocol
            // error with its own FSM events, not a failed connection. The FSM
            // picks the NOTIFICATION for the state it is in.
            Some(Err(FramingError::Codec(failure))) => {
                tracing::warn!(
                    peer = %self.config.peer_addr,
                    error = %failure,
                    class = ?failure.class(),
                    "received a message that does not decode"
                );
                FsmInput::DecodeFailed(failure)
            }
            Some(Err(FramingError::Io(e))) => {
                // Before Established, `connection_failed` has it logged.
                if self.fsm.is_established() {
                    tracing::warn!(peer = %self.config.peer_addr, error = %e, "error reading from the peer");
                }
                self.connection_failed(format!("error reading from the peer: {e}"));
                self.drop_connection();
                FsmInput::TcpFailed
            }
            None => {
                self.connection_failed("the peer closed the connection".to_owned());
                self.drop_connection();
                FsmInput::TcpFailed
            }
        }
    }

    /// Drops the connection because writing to the peer failed with `e`, and
    /// returns what the FSM is to hear of it: `TcpFailed`, unless a
    /// NOTIFICATION has arrived and waits unread. The peer closes the
    /// connection behind one, which is then why the write failed, and the
    /// NOTIFICATION is what ended the session (RFC 4724 §4, #219). Whatever
    /// else is unread is lost with the connection.
    fn write_error(&mut self, e: &io::Error) -> FsmInput {
        let unread = self
            .link
            .as_mut()
            .and_then(|link| unread_notification(&mut link.reader));
        let input = if let Some(notification) = unread {
            tracing::debug!(
                peer = %self.config.peer_addr,
                error = %e,
                "error writing to the peer, which had sent a NOTIFICATION"
            );
            self.handle_primary_message(Some(notification))
        } else {
            self.note_write_error(e);
            FsmInput::TcpFailed
        };
        self.drop_connection();
        input
    }

    /// Reports that writing to the peer failed, as a read error is reported: in
    /// Established with a WARN, since the daemon's `session down` does not say
    /// why, and before it by [`Self::connection_failed`].
    fn note_write_error(&mut self, e: &io::Error) {
        if self.fsm.is_established() {
            tracing::warn!(peer = %self.config.peer_addr, error = %e, "error writing to the peer");
        }
        self.connection_failed(format!("error writing to the peer: {e}"));
    }

    /// Notes that the session's connection, or its attempt at one, has failed
    /// for `cause`, to be logged by [`Self::report_failure`]. Call it before
    /// the FSM hears of the failure: the state logged is the one it failed in.
    ///
    /// Does nothing in Established, where the daemon logs `session down`.
    fn connection_failed(&mut self, cause: String) {
        if !self.fsm.is_established() {
            self.failed = Some(Failure {
                state: self.fsm.state(),
                cause,
            });
        }
    }

    /// Logs the failure [`Self::connection_failed`] noted, if any: at INFO if
    /// [`FailureLog::record`] says so, otherwise at DEBUG.
    ///
    /// While a collision candidate is staged, the peer may have closed the
    /// connection because it chose the other one (RFC 4271 §6.8). So the
    /// failure waits until the candidate is dropped, or the session starts
    /// another attempt, and is forgotten if the session carries on over the
    /// candidate.
    fn report_failure(&mut self) {
        use crate::fsm::State;

        if self.failed.is_none() {
            return;
        }
        let state = self.fsm.state();
        if self.link.is_some() {
            self.failed = None;
            return;
        }
        if self.pending_collision_candidate.is_some() && state != State::Connect {
            return;
        }
        let Some(failure) = self.failed.take() else {
            return;
        };
        let now = Instant::now();
        let timer = match state {
            State::Idle => self.deadlines.get(Timer::IdleHold),
            State::Active => self.deadlines.get(Timer::ConnectRetry),
            _ => None,
        };
        let next_attempt = match timer {
            Some(at) => next_attempt_in(at.saturating_duration_since(now)),
            None if state == State::Connect => "under way".to_owned(),
            None => "not scheduled".to_owned(),
        };
        let peer = self.config.peer_addr.ip();
        let Failure {
            state: fsm_state,
            cause,
        } = failure.clone();
        if self.failure_log.record(now, failure) {
            tracing::info!(
                target: SESSION_LOG_TARGET,
                %peer,
                ?fsm_state,
                cause,
                next_attempt,
                failures = self.failure_log.failures(),
                "connection to the peer failed"
            );
        } else {
            tracing::debug!(
                target: SESSION_LOG_TARGET,
                %peer,
                ?fsm_state,
                cause,
                next_attempt,
                failures = self.failure_log.failures(),
                "connection to the peer failed"
            );
        }
    }

    /// Close the connection after letting it take what is already queued,
    /// normally a NOTIFICATION. What it cannot take at once it takes in the
    /// background, and then it waits for the peer to end the connection, for
    /// at most [`CLOSE_FLUSH_TIMEOUT`] in all (see [`Link::close_step`]),
    /// unless this teardown must not wait (`abort_on_close`).
    ///
    /// Dropped while the peer's data is still unread, the connection would
    /// be reset, and whatever the kernel had not sent yet, the NOTIFICATION
    /// among it, discarded (RFC 1122 §4.2.2.13). RFC 4271 §6 and §8.2.2
    /// have the NOTIFICATION sent; RFC 9687 §4.3 excuses it only for
    /// `SendHoldTimer_Expires`, where it may not delay the close.
    fn close_connection(&mut self) {
        if let Some(mut link) = self.link.take() {
            let flushed = if link.out.is_flushing() {
                link.out.try_flush()
            } else {
                Some(Ok(()))
            };
            match flushed {
                Some(Ok(())) if !self.abort_on_close => {
                    self.closed(true);
                    link.out.shut_down();
                    self.keep_closing(link);
                }
                Some(result) => self.closed(result.is_ok()),
                None if self.abort_on_close => {
                    link.out.abort();
                    self.closed(false);
                }
                None => self.keep_closing(link),
            }
        }
        self.drop_connection();
    }

    /// Finish closing `link` in the background (see [`Link::close_step`]),
    /// for at most [`CLOSE_FLUSH_TIMEOUT`].
    fn keep_closing(&mut self, link: Link<T>) {
        // Whatever the older one was closing for, this one's NOTIFICATION is
        // the latest. One that has written everything is only waiting for
        // its peer and is dropped as it is.
        if let Some(mut older) = self.closing.replace(link)
            && older.out.is_flushing()
        {
            older.out.abort();
        }
        self.deadlines
            .arm(Timer::CloseFlush, Instant::now() + CLOSE_FLUSH_TIMEOUT);
    }

    /// Closes a staged candidate the session does not keep, first sending
    /// `notification` if our OPEN went out on it. A candidate that never had
    /// our OPEN is closed without one: RFC 4271 §8.1.1
    /// `SendNOTIFICATIONwithoutOPEN` is not supported, and "Without this
    /// optional session attribute, the BGP connection assumes that an OPEN
    /// message must be sent by a peer prior to the peer sending a NOTIFICATION
    /// message."
    ///
    /// What cannot be written at once is finished in the background, like the
    /// session's own closing connection (`close_connection`), bounded by
    /// [`CLOSE_FLUSH_TIMEOUT`].
    ///
    /// Not `in_full`, the NOTIFICATION's line is at DEBUG (see
    /// [`Self::refuse`]).
    fn close_candidate(
        &mut self,
        candidate: CollisionCandidate<T>,
        notification: NotificationMessage,
        in_full: bool,
    ) {
        self.deadlines.cancel(Timer::CandidateOpen);
        if candidate.sent_open.is_none() {
            return;
        }
        log_notification_sent(
            self.config.peer_addr.ip(),
            &notification,
            Connection::CollisionCandidate { in_full },
        );
        let mut link = candidate.link;
        if link
            .out
            .queue(BgpMessage::Notification(notification))
            .is_err()
        {
            return;
        }
        if link.out.try_flush().is_none() {
            // A connection still closing with the caller's NOTIFICATION on it
            // keeps its flush: `Retired` reports what became of that one, and
            // cutting it off for the candidate's Cease would let a later
            // flush of the candidate be reported as its delivery.
            if self.farewell == Farewell::Pending && self.closing.is_some() {
                link.out.abort();
                return;
            }
            self.keep_closing(link);
        } else if self.closing.is_none() {
            link.out.shut_down();
            self.keep_closing(link);
        }
    }

    /// Drop the connection (if still held) and any dial in progress.
    fn drop_connection(&mut self) {
        if self.link.is_some() {
            // Not closed by this side: whatever it held was not written.
            self.closed(false);
        }
        self.link = None;
        self.transport_identity = None;
        if let Some(t) = self.connect_task.take() {
            t.abort();
        }
    }
}

/// Whether a validated collision candidate replaces the existing connection.
///
/// Each speaker is given as its (BGP Identifier, AS number) pair, the AS from
/// [`Fsm::collision_as_numbers`](crate::fsm::Fsm::collision_as_numbers).
///
/// RFC 4271 §6.8: "The convention is to compare the BGP Identifiers of the
/// peers involved in the collision and to retain only the connection
/// initiated by the BGP speaker with the higher-valued BGP Identifier."
/// Comparison is "done by converting them to host byte order and treating
/// them as 4-octet unsigned integers", which is `Ipv4Addr`'s ordering.
///
/// RFC 6286 §2.3 extends it to equal identifiers, which §2.2 allows only
/// between external peers: "If the BGP Identifiers of the peers involved in
/// the connection collision are identical, then the connection initiated by
/// the BGP speaker with the larger AS number is preserved." Both rules
/// together order the pairs lexicographically, identifier first.
///
/// The numbered steps 2 and 3 of §6.8 are written for the usual case, where
/// the new connection is "the BGP connection initiated by the remote system";
/// for an inbound candidate this is step 2, adopt when local < remote. A
/// candidate can also be this session's own late dial (issue #364), which the
/// local system initiated, so the convention keeps it when local > remote.
/// Equal pairs (the same identifier and AS, which `validate_open` refuses as
/// an internal peer's duplicate identifier) keep the existing connection, as
/// §6.8 step 3 ("Otherwise") does.
fn candidate_wins_collision(
    origin: ConnectionOrigin,
    local: (Ipv4Addr, u32),
    remote: (Ipv4Addr, u32),
) -> bool {
    match origin {
        ConnectionOrigin::Inbound => local < remote,
        ConnectionOrigin::Outbound => local > remote,
    }
}

/// The NOTIFICATION `input` brings from the peer, if any, though only part of
/// it could be read (RFC 4724 §4 asks only that one was received).
fn received_notification(input: &FsmInput) -> Option<&NotificationMessage> {
    match input {
        FsmInput::MessageReceived(BgpMessage::Notification(n)) => Some(n),
        FsmInput::DecodeFailed(failure) => match failure.class() {
            DecodeFailureClass::Notification(n) => Some(n),
            _ => None,
        },
        _ => None,
    }
}

/// Whether `input` is a NOTIFICATION that counts towards RFC 4486 §4's bound.
fn is_refusal(input: &FsmInput) -> bool {
    matches!(
        input,
        FsmInput::MessageReceived(BgpMessage::Notification(n)) if refuses_retry(n)
    )
}

/// The most messages [`unread_notification`] looks through.
///
/// A connection whose write failed is normally dead: its reads end by
/// themselves, after what the kernel's receive buffer holds. This stops a
/// peer that can still send, and does so without pause, from holding the
/// session's task. At 19 octets or more each it is over 19 MiB, more than
/// Linux buffers by default (6 MiB, `net.ipv4.tcp_rmem`). Beyond it the
/// session ends as if the connection had failed.
const MAX_UNREAD_MESSAGES: usize = 1 << 20;

/// The NOTIFICATION, whole or malformed, among the messages that have arrived
/// on a connection about to be dropped. Reads without waiting, and discards
/// the messages before it.
fn unread_notification<R: BgpReader>(reader: &mut R) -> Option<Result<BgpMessage, FramingError>> {
    for _ in 0..MAX_UNREAD_MESSAGES {
        match reader.recv_arrived()?? {
            Ok(BgpMessage::Notification(n)) => return Some(Ok(BgpMessage::Notification(n))),
            Ok(_) => {}
            Err(FramingError::Codec(failure))
                if matches!(failure.class(), DecodeFailureClass::Notification(_)) =>
            {
                return Some(Err(FramingError::Codec(failure)));
            }
            // Nothing behind this can be read.
            Err(_) => return None,
        }
    }
    None
}

/// The reason for a teardown nobody asked for, from the NOTIFICATION among the
/// FSM's `outputs`, if it generates one.
fn local_reason(outputs: &[FsmOutput]) -> TerminationReason {
    outputs
        .iter()
        .find_map(|output| match output {
            FsmOutput::SendMessage(BgpMessage::Notification(n)) => Some(n.clone()),
            _ => None,
        })
        .map_or(
            TerminationReason::Unclean,
            TerminationReason::NotificationSent,
        )
}

// ── TCP connect helper ────────────────────────────────────────────────────────

/// When the next attempt is due, to a tenth of a second: the timer was armed
/// for a round value a moment ago.
fn next_attempt_in(left: Duration) -> String {
    let tenths = (left + Duration::from_millis(50)).as_millis() / 100;
    if tenths.is_multiple_of(10) {
        format!("in {}s", tenths / 10)
    } else {
        format!("in {}.{}s", tenths / 10, tenths % 10)
    }
}

/// Connect to `addr`, with `session_ttl` and, when `tcp_md5` is set, the TCP
/// MD5 key on the socket first.
///
/// Both go on the socket before the SYN is sent, so the SYN carries the TTL
/// and the SYN-ACK is already subject to the minimum. A TTL that cannot be
/// applied fails the connect before any packet leaves ([`ttl::apply`]). The
/// key goes on through `port`, and [`tcp_md5::protect_socket`] applies the
/// enforcement policy: under
/// [`Md5Enforcement::Required`](tcp_md5::Md5Enforcement::Required) a key the
/// host cannot enforce fails the connect before any packet leaves.
async fn tcp_connect<P: tcp_md5::TcpMd5Port + ?Sized>(
    port: &P,
    addr: SocketAddr,
    tcp_md5: Option<&tcp_md5::TcpMd5Auth>,
    session_ttl: ttl::SessionTtl,
) -> io::Result<TcpStream> {
    use std::os::fd::AsFd;
    use tokio::net::TcpSocket;

    let socket = if addr.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    if let Err(e) = ttl::apply(&socket, ttl::family_of(addr.ip()), session_ttl) {
        // This host's fault, not the peer's, so at ERROR; the session logs the
        // failed attempt as well.
        tracing::error!(peer = %addr, ttl = %session_ttl, error = %e,
            "not connecting: the session's TTL could not be set");
        return Err(e);
    }
    if let Some(auth) = tcp_md5 {
        let _protection = tcp_md5::protect_socket(port, socket.as_fd(), addr.ip(), auth)?;
    }
    socket.connect(addr).await
}

// ── Free async helpers ────────────────────────────────────────────────────────

/// How far past its deadline a timer is being serviced. Zero if serviced
/// early or exactly on time (`saturating_duration_since`).
fn timer_lateness(now: Instant, deadline: Instant) -> std::time::Duration {
    now.saturating_duration_since(deadline)
}

/// Records `ironbgp_session_keepalive_lateness_seconds{peer}`: the gap
/// between when the keepalive timer was due and when the session loop
/// actually got to service it. Near zero while the task is being scheduled
/// normally: the loop waits on nothing that can delay a due timer.
fn record_keepalive_lateness(peer: IpAddr, deadline: Instant) {
    metrics::histogram!(
        "ironbgp_session_keepalive_lateness_seconds",
        "peer" => peer.to_string()
    )
    .record(timer_lateness(Instant::now(), deadline).as_secs_f64());
}

/// Resolves when the pending connect task completes, or never if `None`.
async fn recv_connect(
    task: &mut Option<JoinHandle<io::Result<TcpStream>>>,
) -> io::Result<TcpStream> {
    match task {
        Some(h) => h.await.unwrap_or_else(|e| Err(io::Error::other(e))),
        None => std::future::pending().await,
    }
}

/// Resolves when the event channel `tx` has room, or never if `None`.
async fn reserve(
    tx: Option<mpsc::Sender<SessionEvent>>,
) -> Result<mpsc::OwnedPermit<SessionEvent>, mpsc::error::SendError<()>> {
    match tx {
        Some(tx) => tx.reserve_owned().await,
        None => std::future::pending().await,
    }
}

/// Resolves with the next decoded message from `reader`, or never if there is
/// none.
/// The next UPDATE from the Established session's queue; pending while there
/// is none.
async fn recv_update(rx: Option<&mut mpsc::Receiver<UpdateMessage>>) -> Option<UpdateMessage> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

fn try_recv_update(rx: Option<&mut mpsc::Receiver<UpdateMessage>>) -> Option<UpdateMessage> {
    rx.and_then(|rx| rx.try_recv().ok())
}

async fn recv_message<R: BgpReader>(
    reader: Option<&mut R>,
) -> Option<Result<BgpMessage, FramingError>> {
    match reader {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

/// Resolves when `out` has written at least one more message, or never if
/// there is nothing to write.
async fn flush_pending<W: BgpWriter>(out: Option<&mut Outbound<W>>) -> io::Result<()> {
    match out {
        Some(o) if o.is_flushing() => o.flush_some().await,
        _ => std::future::pending().await,
    }
}

/// Takes the closing connection one step (see [`Link::close_step`]), or
/// never resolves if there is none.
async fn close_step<T: BgpTransport>(link: Option<&mut Link<T>>) -> CloseStep {
    match link {
        Some(link) => link.close_step().await,
        None => std::future::pending().await,
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    mod collision_failures;
    mod error_paths;
    pub(super) mod failed_connection_log;
    mod gr_collision_override;
    mod link_port;
    mod malformed_update_log;
    mod recovery_damping;
    mod refusal_limit;
    mod refused_connection_log;
    mod second_connection;
    mod session_log;
    mod timer_jitter;
    mod unread_notification;
    mod updates_written;

    use std::io;
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::mpsc;

    use std::net::Ipv4Addr as StdIpv4Addr;

    use super::{
        BgpReader, BgpTransport, BgpWriter, COLLISION_CANDIDATE_OPEN_TIMEOUT, ConnectionIdentity,
        ConnectionOrigin, DEFAULT_CONNECT_RETRY_TIME, FramedBgpTransport, Link,
        MIN_CONNECT_RETRY_TIME, MessagesWritten, Session, SessionCommand, SessionConfig,
        SessionEvent, SessionHandle, SpawnedSessionHandle, TerminationReason, spawn,
        spawn_observing_candidates_and_states, spawn_with, spawn_with_collision_timeout,
    };
    use crate::framing::FramingError;
    use ironbgp_types::Nlri;

    use super::schedule::Timer;
    use crate::fsm::FsmInput;
    use crate::message::{
        AttributeDecodeError, AttributeErrorPolicy, BgpMessage, Capability, CeaseError, CodecError,
        DecodeFailure, MalformedUpdate, MsgHeaderError, NotificationError, NotificationMessage,
        OpenMessage, OpenMsgError, PathAttribute, UpdateMessage, UpdateMsgError,
    };
    use crate::mutants::{Mutant, activate};

    // ── MockTransport ─────────────────────────────────────────────────────────

    struct MockTransport {
        recv_rx: mpsc::UnboundedReceiver<Result<BgpMessage, FramingError>>,
        send_tx: mpsc::UnboundedSender<BgpMessage>,
        fail_send: Arc<AtomicBool>,
    }

    struct MockPeer {
        recv_tx: mpsc::UnboundedSender<Result<BgpMessage, FramingError>>,
        send_rx: mpsc::UnboundedReceiver<BgpMessage>,
        fail_send: Arc<AtomicBool>,
    }

    impl MockTransport {
        fn pair() -> (Self, MockPeer) {
            let (recv_tx, recv_rx) = mpsc::unbounded_channel();
            let (send_tx, send_rx) = mpsc::unbounded_channel();
            let fail_send = Arc::new(AtomicBool::new(false));
            (
                MockTransport {
                    recv_rx,
                    send_tx,
                    fail_send: Arc::clone(&fail_send),
                },
                MockPeer {
                    recv_tx,
                    send_rx,
                    fail_send,
                },
            )
        }
    }

    struct MockReader(mpsc::UnboundedReceiver<Result<BgpMessage, FramingError>>);

    struct MockWriter {
        send_tx: mpsc::UnboundedSender<BgpMessage>,
        fail_send: Arc<AtomicBool>,
        unreported: usize,
    }

    impl BgpTransport for MockTransport {
        type Reader = MockReader;
        type Writer = MockWriter;

        fn into_split(self) -> (MockReader, MockWriter) {
            (
                MockReader(self.recv_rx),
                MockWriter {
                    send_tx: self.send_tx,
                    fail_send: self.fail_send,
                    unreported: 0,
                },
            )
        }
    }

    impl BgpReader for MockReader {
        async fn recv(&mut self) -> Option<Result<BgpMessage, FramingError>> {
            self.0.recv().await
        }
    }

    impl BgpWriter for MockWriter {
        fn queue(&mut self, msg: BgpMessage) -> io::Result<usize> {
            if self.fail_send.load(Ordering::SeqCst) {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "mock: send failed",
                ));
            }
            let _ = self.send_tx.send(msg);
            self.unreported += 1;
            Ok(1)
        }

        async fn flush(&mut self) -> io::Result<MessagesWritten> {
            Ok(MessagesWritten(std::mem::take(&mut self.unreported)))
        }
    }

    // ── A peer that takes one message at a time ──────────────────────────────

    /// Takes `room` more messages, one per `flush`, then blocks.
    #[derive(Default)]
    struct Trickle {
        queued: usize,
        room: usize,
    }

    impl BgpWriter for Trickle {
        fn queue(&mut self, _: BgpMessage) -> io::Result<usize> {
            self.queued += 1;
            Ok(1)
        }

        async fn flush(&mut self) -> io::Result<MessagesWritten> {
            if self.queued == 0 {
                return Ok(MessagesWritten(0));
            }
            if self.room == 0 {
                std::future::pending::<()>().await;
            }
            self.queued -= 1;
            self.room -= 1;
            Ok(MessagesWritten(1))
        }
    }

    struct TrickleTransport(Trickle);

    impl BgpTransport for TrickleTransport {
        type Reader = MockReader;
        type Writer = Trickle;

        fn into_split(self) -> (MockReader, Trickle) {
            (MockReader(mpsc::unbounded_channel().1), self.0)
        }
    }

    /// RFC 9687 §4.3 on the timer's own path: the deadline is due, and the
    /// connection turns out to take one of the two waiting messages. That one
    /// is sent, so it restarts the timer. When nothing can be sent, it expires.
    #[tokio::test(start_paused = true)]
    async fn due_send_hold_timer_is_restarted_by_one_message_of_several() {
        let period = Duration::from_secs(480);
        let (mut session, _handle) = Session::<TrickleTransport>::new(test_config());
        let mut link = Link::new(TrickleTransport(Trickle { queued: 0, room: 1 }));
        for _ in 0..2 {
            link.out.queue(BgpMessage::Update(announcement())).unwrap();
        }
        session.link = Some(link);
        session.send_hold_interval = Some(period);
        let now = tokio::time::Instant::now();
        session.deadlines.arm(Timer::SendHold, now);

        assert!(session.on_timer(Timer::SendHold).is_none());
        assert_eq!(session.deadlines.get(Timer::SendHold), Some(now + period));

        assert!(matches!(
            session.on_timer(Timer::SendHold),
            Some(FsmInput::SendHoldTimerExpired)
        ));
    }

    // ── A peer whose acknowledgements the test controls ──────────────────────

    /// Writes every message at once; the peer acknowledges them when the test
    /// says so (ADR-067).
    #[derive(Clone, Default)]
    struct Acking(Arc<std::sync::Mutex<AckState>>);

    #[derive(Default)]
    struct AckState {
        queued: usize,
        written: usize,
        acknowledged: usize,
        reported: usize,
    }

    impl Acking {
        fn acknowledge(&self, messages: usize) {
            let mut s = self.0.lock().unwrap();
            s.acknowledged = (s.acknowledged + messages).min(s.written);
        }
    }

    impl BgpWriter for Acking {
        fn queue(&mut self, _: BgpMessage) -> io::Result<usize> {
            self.0.lock().unwrap().queued += 1;
            Ok(1)
        }

        async fn flush(&mut self) -> io::Result<MessagesWritten> {
            let mut s = self.0.lock().unwrap();
            let n = std::mem::take(&mut s.queued);
            s.written += n;
            Ok(MessagesWritten(n))
        }

        fn acknowledged(&mut self) -> Option<super::Acknowledged> {
            let mut s = self.0.lock().unwrap();
            let newly = s.acknowledged - s.reported;
            s.reported = s.acknowledged;
            Some(super::Acknowledged {
                newly,
                outstanding: s.written > s.acknowledged || s.queued > 0,
            })
        }
    }

    struct AckingTransport(Acking);

    impl BgpTransport for AckingTransport {
        type Reader = MockReader;
        type Writer = Acking;

        fn into_split(self) -> (MockReader, Acking) {
            (MockReader(mpsc::unbounded_channel().1), self.0)
        }
    }

    /// A session whose `SendHoldTimer` runs with `period`, last restarted
    /// now, with one KEEPALIVE written to the peer and not acknowledged.
    fn acking_session(
        period: Duration,
    ) -> (Session<AckingTransport>, Acking, SpawnedSessionHandle) {
        let (mut session, handle) = Session::<AckingTransport>::new(test_config());
        let peer = Acking::default();
        let mut link = Link::new(AckingTransport(peer.clone()));
        link.out.queue(BgpMessage::Keepalive).unwrap();
        session.link = Some(link);
        session.send_hold_interval = Some(period);
        session
            .deadlines
            .arm(Timer::SendHold, tokio::time::Instant::now() + period);
        let flushed = session.link.as_mut().unwrap().out.try_flush();
        assert!(matches!(flushed, Some(Ok(()))));
        (session, peer, handle)
    }

    /// RFC 9687 §4.1, §4.3 and ADR-067: a message the local socket took is
    /// not yet sent. Writing it neither restarts the timer nor stops it; the
    /// peer's acknowledgement, seen at the next check, restarts it.
    #[tokio::test(start_paused = true)]
    async fn a_written_message_restarts_the_send_hold_timer_once_acknowledged() {
        let period = Duration::from_secs(480);
        let start = tokio::time::Instant::now();
        let (mut session, peer, _handle) = acking_session(period);

        assert!(
            !session.restart_send_hold_timer(false),
            "written is not sent"
        );
        assert_eq!(session.deadlines.get(Timer::SendHold), Some(start + period));
        let wait = super::PROGRESS_CHECK;
        let check = start + wait;
        assert_eq!(session.deadlines.get(Timer::SendHoldCheck), Some(check));

        // Unacknowledged at the check: nothing changes, and it looks again.
        tokio::time::advance(wait).await;
        assert!(session.on_timer(Timer::SendHoldCheck).is_none());
        assert_eq!(session.deadlines.get(Timer::SendHold), Some(start + period));
        assert_eq!(
            session.deadlines.get(Timer::SendHoldCheck),
            Some(check + wait)
        );

        // Acknowledged: the next check restarts the timer, and stops looking.
        peer.acknowledge(1);
        tokio::time::advance(wait).await;
        let seen = tokio::time::Instant::now();
        assert!(session.on_timer(Timer::SendHoldCheck).is_none());
        assert_eq!(session.deadlines.get(Timer::SendHold), Some(seen + period));
        assert_eq!(session.deadlines.get(Timer::SendHoldCheck), None);
    }

    /// ADR-067's bound where it is the shorter: a short `SendHoldTime` is still
    /// looked at eight times.
    #[tokio::test(start_paused = true)]
    async fn a_short_send_hold_time_is_looked_at_eight_times() {
        let period = Duration::from_secs(8);
        let start = tokio::time::Instant::now();
        let (mut session, _peer, _handle) = acking_session(period);
        session.restart_send_hold_timer(false);
        assert_eq!(
            session.deadlines.get(Timer::SendHoldCheck),
            Some(start + Duration::from_secs(1))
        );
    }

    /// The peer is silent since the first look that found something
    /// outstanding, then since the last that found an acknowledgement, and not
    /// at all once everything is acknowledged. Without a `SendHoldTimer` too.
    #[tokio::test(start_paused = true)]
    async fn silence_runs_from_the_last_acknowledgement() {
        for hold in [Some(Duration::from_secs(480)), None] {
            let (mut session, peer, _handle) = acking_session(Duration::from_secs(480));
            session.send_hold_interval = hold;
            let progress = session.link.as_ref().unwrap().out.progress().clone();
            assert_eq!(progress.silent_since(), None);
            let link = session.link.as_mut().unwrap();
            link.out.queue(BgpMessage::Keepalive).unwrap();
            assert!(matches!(link.out.try_flush(), Some(Ok(()))));

            let first = tokio::time::Instant::now();
            session.restart_send_hold_timer(false);
            let look = async |session: &mut Session<AckingTransport>| {
                let due = session.deadlines.get(Timer::SendHoldCheck).expect("looks");
                tokio::time::advance(due - tokio::time::Instant::now()).await;
                assert!(session.on_timer(Timer::SendHoldCheck).is_none());
                tokio::time::Instant::now()
            };
            look(&mut session).await;
            assert_eq!(progress.silent_since(), Some(first), "{hold:?}");
            peer.acknowledge(1);
            let seen = look(&mut session).await;
            look(&mut session).await;
            assert_eq!(progress.silent_since(), Some(seen), "{hold:?}");
            peer.acknowledge(1);
            look(&mut session).await;
            assert_eq!(progress.silent_since(), None, "{hold:?}");
            assert_eq!(session.deadlines.get(Timer::SendHoldCheck), None);
        }
    }

    /// The deadline's own look: a message acknowledged since the last check
    /// was sent within `SendHoldTime`, so the timer restarts instead of
    /// expiring. This is what keeps a slow peer that still reads up.
    #[tokio::test(start_paused = true)]
    async fn an_acknowledgement_found_at_the_deadline_restarts_the_timer() {
        let period = Duration::from_secs(480);
        let (mut session, peer, _handle) = acking_session(period);
        session.restart_send_hold_timer(false);
        session.deadlines.cancel(Timer::SendHoldCheck);

        tokio::time::advance(period).await;
        peer.acknowledge(1);
        assert!(session.on_timer(Timer::SendHold).is_none());
        assert_eq!(
            session.deadlines.get(Timer::SendHold),
            Some(tokio::time::Instant::now() + period)
        );
    }

    /// Written but never acknowledged: the timer expires at its deadline,
    /// however many more messages the local socket takes meanwhile.
    #[tokio::test(start_paused = true)]
    async fn written_but_unacknowledged_messages_let_the_timer_expire() {
        let period = Duration::from_secs(480);
        let start = tokio::time::Instant::now();
        let (mut session, _peer, _handle) = acking_session(period);
        for _ in 0..16 {
            tokio::time::advance(period / 16).await;
            let link = session.link.as_mut().unwrap();
            link.out.queue(BgpMessage::Keepalive).unwrap();
            assert!(matches!(link.out.try_flush(), Some(Ok(()))));
            assert!(!session.restart_send_hold_timer(false));
        }
        assert_eq!(session.deadlines.get(Timer::SendHold), Some(start + period));
        assert!(matches!(
            session.on_timer(Timer::SendHold),
            Some(FsmInput::SendHoldTimerExpired)
        ));
        assert_eq!(session.deadlines.get(Timer::SendHoldCheck), None);
    }

    fn announcement() -> UpdateMessage {
        UpdateMessage {
            withdrawn: vec![],
            attributes: vec![],
            announced: vec![Nlri::new(Ipv4Addr::new(192, 0, 2, 0), 24).expect("valid /24")],
        }
    }

    // ── Test helpers ──────────────────────────────────────────────────────────

    fn test_config() -> SessionConfig {
        SessionConfig {
            ttl: crate::transport::ttl::SessionTtl::OsDefault,
            close_drains: crate::transport::CloseDrains::default(),
            local_as: 65001,
            local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
            hold_time: 90,
            capabilities: vec![Capability::FourByteAsn(65001)],
            required_capabilities: vec![],
            peer_as: Some(65002),
            confederation_member: false,
            public_as: 65001,
            // peer_addr is unused when a transport is injected via spawn_with.
            peer_addr: "127.0.0.1:0".parse().unwrap(),
            tcp_md5: None,
            idle_hold: crate::fsm::IdleHoldPolicy::default(),
            connect_retry_time: DEFAULT_CONNECT_RETRY_TIME,
            send_hold_time: crate::fsm::SendHoldTime::default(),
        }
    }

    /// The error the codec reports for a message of `message_type` that
    /// failed with `error`.
    fn codec_error(message_type: u8, error: CodecError) -> FramingError {
        let mut header = [0xFF; 19];
        header[18] = message_type;
        if error == CodecError::InvalidMarker {
            header[0] = 0;
        }
        DecodeFailure::classify(&header, error).into()
    }

    fn peer_open() -> BgpMessage {
        BgpMessage::Open(OpenMessage {
            version: 4,
            my_as: 65002,
            hold_time: 90,
            bgp_id: Ipv4Addr::new(10, 0, 0, 2),
            capabilities: vec![Capability::FourByteAsn(65002)],
        })
    }

    /// Drive the session through a full OPEN/KEEPALIVE handshake and wait for
    /// the `Established` event. The caller must have already called
    /// `spawn_with` and NOT yet called `start`.
    /// Returns the Established session's UPDATE queue.
    async fn drive_to_established(
        handle: &mut SpawnedSessionHandle,
        peer: &mut MockPeer,
    ) -> mpsc::Sender<UpdateMessage> {
        handle.start().await;
        complete_handshake(handle, peer, peer_open()).await
    }

    /// The handshake half of `drive_to_established`, for a session that has
    /// already been started.
    async fn complete_handshake(
        handle: &mut SpawnedSessionHandle,
        peer: &mut MockPeer,
        open: BgpMessage,
    ) -> mpsc::Sender<UpdateMessage> {
        let msg = tokio::time::timeout(Duration::from_secs(1), peer.send_rx.recv())
            .await
            .expect("timed out waiting for OPEN from session")
            .expect("mock channel closed before OPEN");
        assert!(
            matches!(msg, BgpMessage::Open(_)),
            "expected OPEN from session, got {msg:?}"
        );

        peer.recv_tx.send(Ok(open)).unwrap();

        let msg = tokio::time::timeout(Duration::from_secs(1), peer.send_rx.recv())
            .await
            .expect("timed out waiting for KEEPALIVE from session")
            .expect("mock channel closed before KEEPALIVE");
        assert!(
            matches!(msg, BgpMessage::Keepalive),
            "expected KEEPALIVE from session, got {msg:?}"
        );

        peer.recv_tx.send(Ok(BgpMessage::Keepalive)).unwrap();

        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for Established")
            .expect("session exited before Established");
        let SessionEvent::Established(info) = event else {
            panic!("expected Established, got {event:?}");
        };
        info.updates
            .expect("a spawned session has a queue")
            .sender
            .0
    }

    // ── Collision-candidate test helpers ────────────────────────────────────
    //
    // Unlike the rest of this module, the collision tests below use the
    // production `spawn()` entry point (`Session<FramedBgpTransport>`) with
    // real TCP loopback sockets on *both* the existing and candidate sides,
    // rather than `MockTransport`. This is required, not just preferred:
    // `spawn_with`'s `MockTransport` harness never sets `connect_factory`
    // (see `spawn_with`), so `stage_collision_candidate` — which needs a
    // `connect_factory` to wrap an incoming `TcpStream` into `T` — is
    // structurally unable to stage anything under it. A real socket pair is
    // the only way to exercise the staged-candidate code path at all.

    /// Spawns a real (`spawn()`-based) session whose outbound dial lands on
    /// a test-controlled `TcpListener`, drives it to `OpenConfirm` with the
    /// peer's OPEN carrying `peer_bgp_id`, and returns the handle plus a
    /// `FramedBgpTransport` for driving that "existing" peer side further.
    /// The peer's own KEEPALIVE is deliberately withheld so the session
    /// stays in `OpenConfirm`.
    async fn spawn_to_open_confirm(
        peer_bgp_id: Ipv4Addr,
    ) -> (SpawnedSessionHandle, FramedBgpTransport) {
        spawn_to_open_confirm_with_timeout(peer_bgp_id, COLLISION_CANDIDATE_OPEN_TIMEOUT).await
    }

    /// Same as `spawn_to_open_confirm`, but overrides the candidate
    /// OPEN-wait deadline — see `spawn_with_collision_timeout`.
    async fn spawn_to_open_confirm_with_timeout(
        peer_bgp_id: Ipv4Addr,
        collision_candidate_open_timeout: Duration,
    ) -> (SpawnedSessionHandle, FramedBgpTransport) {
        spawn_to_open_confirm_with(peer_bgp_id, collision_candidate_open_timeout, test_config())
            .await
    }

    /// Same as `spawn_to_open_confirm_with_timeout`, for a session configured
    /// as `config` (its `peer_addr` is replaced).
    async fn spawn_to_open_confirm_with(
        peer_bgp_id: Ipv4Addr,
        collision_candidate_open_timeout: Duration,
        mut config: SessionConfig,
    ) -> (SpawnedSessionHandle, FramedBgpTransport) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        config.peer_addr = listener.local_addr().unwrap();

        let handle = spawn_with_collision_timeout(config, collision_candidate_open_timeout);
        handle.start().await;

        let (stream, _) = listener.accept().await.unwrap();
        let mut peer = FramedBgpTransport::from_stream(stream);

        let sent_open = tokio::time::timeout(Duration::from_secs(1), peer.recv())
            .await
            .expect("timed out waiting for OPEN")
            .expect("closed before OPEN")
            .expect("decode error on session's OPEN");
        assert!(
            matches!(sent_open, BgpMessage::Open(_)),
            "expected OPEN from session, got {sent_open:?}"
        );

        let mut open = peer_open();
        if let BgpMessage::Open(ref mut o) = open {
            o.bgp_id = peer_bgp_id;
        }
        peer.send(open).await.unwrap();

        let ka = tokio::time::timeout(Duration::from_secs(1), peer.recv())
            .await
            .expect("timed out waiting for KEEPALIVE")
            .expect("closed before KEEPALIVE")
            .expect("decode error on session's KEEPALIVE");
        assert!(
            matches!(ka, BgpMessage::Keepalive),
            "expected KEEPALIVE (OpenConfirm entry) from session, got {ka:?}"
        );

        (handle, peer)
    }

    /// Real TCP loopback pair for injecting a "candidate" incoming
    /// connection: the first element is handed to
    /// `SessionCommand::IncomingConnection`; the second is a
    /// `FramedBgpTransport` the test uses to act as the candidate's remote
    /// peer (send its OPEN, read what the session sends back, etc).
    async fn candidate_pair() -> (TcpStream, FramedBgpTransport) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (incoming, accepted) = tokio::join!(TcpStream::connect(addr), listener.accept());
        let (accepted_stream, _) = accepted.unwrap();
        (
            incoming.unwrap(),
            FramedBgpTransport::from_stream(accepted_stream),
        )
    }

    /// A staged RFC 4271 §6.8 collision candidate is sent our OPEN before
    /// anything is read from it. §8.2.1: "For each incoming connection, a
    /// state machine MUST be instantiated"; §8.2.2 Connect/Active, Event 16
    /// or 17: the local system "sends an OPEN message to its peer".
    async fn expect_our_open_on_candidate(candidate_peer: &mut FramedBgpTransport) {
        let msg = tokio::time::timeout(Duration::from_secs(1), candidate_peer.recv())
            .await
            .expect("timed out waiting for our OPEN on the candidate")
            .expect("candidate closed before our OPEN")
            .expect("decode error");
        assert!(
            matches!(msg, BgpMessage::Open(ref o) if o.bgp_id == test_config().local_bgp_id),
            "RFC 4271 §8.2.2 Event 16/17: the candidate gets our OPEN, got {msg:?}"
        );
    }

    /// After our OPEN, a candidate the session does not keep gets `error` and
    /// is then closed.
    async fn expect_candidate_closed_with(
        candidate_peer: &mut FramedBgpTransport,
        error: NotificationError,
    ) {
        let msg = tokio::time::timeout(Duration::from_secs(1), candidate_peer.recv())
            .await
            .expect("timed out waiting for the candidate's NOTIFICATION")
            .expect("candidate closed before its NOTIFICATION")
            .expect("decode error");
        assert!(
            matches!(msg, BgpMessage::Notification(ref n) if n.error == error),
            "expected a NOTIFICATION with {error:?} on the candidate, got {msg:?}"
        );
        let closed = tokio::time::timeout(Duration::from_secs(1), candidate_peer.recv())
            .await
            .expect("timed out waiting for the candidate to close");
        assert!(
            closed.is_none(),
            "the candidate must close after its NOTIFICATION, got {closed:?}"
        );
    }

    /// Stages a candidate on a session in `OpenConfirm`, sends `bytes` on it
    /// as its first message, and returns what it gets back before the close.
    async fn candidate_reply_to(bytes: &[u8]) -> Option<BgpMessage> {
        candidate_reply_with(test_config(), bytes).await
    }

    /// Same as `candidate_reply_to`, for a session configured as `config`.
    async fn candidate_reply_with(config: SessionConfig, bytes: &[u8]) -> Option<BgpMessage> {
        let existing_peer_id = Ipv4Addr::new(10, 0, 0, 2);
        let (mut handle, mut existing_peer) =
            spawn_to_open_confirm_with(existing_peer_id, COLLISION_CANDIDATE_OPEN_TIMEOUT, config)
                .await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (incoming, accepted) = tokio::join!(
            TcpStream::connect(listener.local_addr().unwrap()),
            listener.accept()
        );
        let mut raw = accepted.unwrap().0;
        handle
            .incoming_sender()
            .send(SessionCommand::IncomingConnection(incoming.unwrap()))
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut raw, bytes)
            .await
            .unwrap();
        let mut candidate_peer = FramedBgpTransport::from_stream(raw);
        expect_our_open_on_candidate(&mut candidate_peer).await;

        let mut replies = Vec::new();
        while let Some(msg) = tokio::time::timeout(Duration::from_secs(1), candidate_peer.recv())
            .await
            .expect("the candidate was left open")
        {
            replies.push(msg.expect("decode error"));
        }
        assert!(replies.len() <= 1, "{replies:?}");

        // RFC 4271 §6.8: the existing connection is not disturbed.
        existing_peer.send(BgpMessage::Keepalive).await.unwrap();
        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for Established");
        assert!(
            matches!(event, Some(SessionEvent::Established(_))),
            "{event:?}"
        );
        replies.pop()
    }

    /// A header with the all-ones Marker, the given Length and Type, then `body`.
    fn raw_message(length: u16, message_type: u8, body: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0xFF; 16];
        bytes.extend(length.to_be_bytes());
        bytes.push(message_type);
        bytes.extend(body);
        bytes
    }

    /// A candidate is in `OpenSent`: our OPEN is on it. Its decode errors are
    /// answered as RFC 4271 §8.2.2 `OpenSent` and §6 say.
    #[tokio::test]
    async fn candidate_decode_errors_are_answered_as_in_open_sent() {
        let notification = |error, data: &[u8]| {
            Some(BgpMessage::Notification(NotificationMessage {
                error,
                data: data.to_vec(),
            }))
        };

        // §6.2: version 3, with the fallback version 4 as Data.
        let version_3 = raw_message(29, 1, &[3, 0xFD, 0xEA, 0, 90, 10, 0, 0, 2, 0]);
        assert_eq!(
            candidate_reply_to(&version_3).await,
            notification(
                NotificationError::OpenMessage(OpenMsgError::UnsupportedVersionNumber),
                &[0, 4],
            )
        );
        // Event 28 before Established: FSM Error, data the UPDATE type.
        let bad_update = raw_message(23, 2, &[0, 9, 0, 0]);
        assert_eq!(
            candidate_reply_to(&bad_update).await,
            notification(NotificationError::FsmErrorOpenSent, &[2])
        );
        // §6.4: a NOTIFICATION too short to read is not answered.
        assert_eq!(candidate_reply_to(&raw_message(20, 3, &[6])).await, None);
    }

    /// The limit in every state, with and without the capability in our OPEN.
    /// RFC 8654 §6 raises it "if the receiver has advertised" the capability;
    /// RFC 4271 §8.2.2 sends the OPEN on entering `OpenSent`, so before that
    /// (Idle, Connect, Active) nothing is advertised and §5 applies: "MUST NOT
    /// accept a BGP Extended Message". Over TCP the states before `OpenSent`
    /// cannot be probed (`DelayOpen` is not supported, so a connection goes
    /// to `OpenSent` at once); `tests/extended_message.rs` probes the rest.
    #[test]
    fn rfc8654_the_receive_limit_is_raised_once_our_open_is_sent() {
        use super::receive_limit;
        use crate::fsm::State;
        use crate::message::MessageSizeLimit;
        let with = [Capability::FourByteAsn(65001), Capability::ExtendedMessage];
        let without = [Capability::FourByteAsn(65001)];
        for (state, sent_open) in [
            (State::Idle, false),
            (State::Connect, false),
            (State::Active, false),
            (State::OpenSent, true),
            (State::OpenConfirm, true),
            (State::Established, true),
        ] {
            let raised = if sent_open {
                MessageSizeLimit::Extended
            } else {
                MessageSizeLimit::Standard
            };
            assert_eq!(receive_limit(state, &with), raised, "{state:?}");
            assert_eq!(
                receive_limit(state, &without),
                MessageSizeLimit::Standard,
                "{state:?}"
            );
        }
    }

    /// RFC 8654 §6: "if the receiver has advertised the BGP Extended Message
    /// Capability, this document raises that limit to 65,535". Our OPEN on a
    /// candidate advertises it, so an UPDATE of 4,097 octets on the candidate
    /// is unexpected in `OpenSent` (RFC 6608 §4: 5/1, Data the type), not too
    /// long. Without the capability it is Bad Message Length, Data the length
    /// (RFC 4271 §6.1). #545.
    #[tokio::test]
    async fn a_candidates_receive_limit_follows_the_open_sent_on_it() {
        // ORIGIN, AS_PATH, NEXT_HOP and an unrecognised optional transitive
        // attribute padding the UPDATE to 4,097 octets.
        let mut attributes = vec![0x40, 1, 1, 0, 0x40, 2, 6, 2, 1, 0, 0, 0xFD, 0xEA];
        attributes.extend([0x40, 3, 4, 192, 0, 2, 1]);
        let padding = 4097 - 19 - 2 - 2 - attributes.len() - 4;
        attributes.extend([0xD0, 200]);
        attributes.extend(u16::try_from(padding).unwrap().to_be_bytes());
        attributes.resize(attributes.len() + padding, 0);
        let mut body = vec![0, 0];
        body.extend(u16::try_from(attributes.len()).unwrap().to_be_bytes());
        body.extend(attributes);
        let update = raw_message(4097, 2, &body);
        assert_eq!(update.len(), 4097);

        for extended in [true, false] {
            let mut config = test_config();
            if extended {
                config.capabilities.push(Capability::ExtendedMessage);
            }
            let (error, data) = if extended {
                (NotificationError::FsmErrorOpenSent, vec![2])
            } else {
                (
                    NotificationError::MessageHeader(
                        crate::message::MsgHeaderError::BadMessageLength,
                    ),
                    4097u16.to_be_bytes().to_vec(),
                )
            };
            assert_eq!(
                candidate_reply_with(config, &update).await,
                Some(BgpMessage::Notification(NotificationMessage {
                    error,
                    data
                })),
                "extended={extended}"
            );
        }
    }

    /// A Graceful Restart capability listing IPv4 unicast: received "with one
    /// or more AFIs/SAFIs", which RFC 4724 §5's Established-state collision
    /// override requires (#531).
    fn gr_listing_ipv4() -> Capability {
        Capability::GracefulRestart {
            restart_flags: 0,
            restart_time: 120,
            families: vec![crate::message::GracefulRestartFamily {
                afi_safi: ironbgp_types::AfiSafi::IPV4_UNICAST,
                forwarding_preserved: false,
            }],
        }
    }

    /// Drives a real-TCP `existing_peer` connection through a full OPEN/
    /// KEEPALIVE handshake advertising Graceful Restart, and asserts the
    /// session reaches `Established` with GR negotiated. Shared by tests
    /// that need a genuinely Established+GR primary to stage a
    /// `CollisionPurpose::GracefulRestart` candidate against.
    async fn establish_with_gr(
        peer_bgp_id: Ipv4Addr,
        existing_peer: &mut FramedBgpTransport,
        handle: &mut SpawnedSessionHandle,
    ) {
        let _sent_open = tokio::time::timeout(Duration::from_secs(1), existing_peer.recv())
            .await
            .expect("timed out waiting for OPEN")
            .expect("closed before OPEN")
            .expect("decode error");

        let mut gr_open = peer_open();
        if let BgpMessage::Open(ref mut open) = gr_open {
            open.bgp_id = peer_bgp_id;
            open.capabilities.push(gr_listing_ipv4());
        }
        existing_peer.send(gr_open).await.unwrap();

        let _ka = tokio::time::timeout(Duration::from_secs(1), existing_peer.recv())
            .await
            .expect("timed out waiting for KEEPALIVE")
            .expect("closed before KEEPALIVE")
            .expect("decode error");
        existing_peer.send(BgpMessage::Keepalive).await.unwrap();

        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for initial Established")
            .expect("session channel closed before Established");
        assert!(matches!(event, SessionEvent::Established(_)));
    }

    /// Extract the inner `UpdateMessage` from a `RouteUpdate` event.
    /// Panics with a clear message if the event is a different variant.
    fn expect_route_update(event: SessionEvent) -> UpdateMessage {
        let SessionEvent::RouteUpdate(u) = event else {
            panic!("expected RouteUpdate, got {event:?}")
        };
        u
    }

    #[test]
    #[should_panic(expected = "expected RouteUpdate")]
    fn test_expect_route_update_panics_on_wrong_variant() {
        expect_route_update(SessionEvent::Terminated(TerminationReason::Unclean));
    }

    // ── Tests ─────────────────────────────────────────────────────────────────

    /// When the transport rejects the very first send (the OPEN message),
    /// `execute` returns `false` and `run` feeds `TcpFailed` back to the FSM.
    /// The session transitions to Active and starts its retry timer — no events
    /// are emitted because the session was never Established.
    #[tokio::test]
    async fn test_send_failure_in_execute_triggers_tcp_failed_recovery() {
        let (mock, peer) = MockTransport::pair();
        peer.fail_send.store(true, Ordering::SeqCst);

        let mut handle = spawn_with(test_config(), mock);
        handle.start().await;

        // Let the session process: ManualStart → InitiateTcpConnect (injection)
        // → pending_input(TcpConnected) → SendMessage(OPEN) → send fails
        // → execute returns false → run feeds TcpFailed → FSM recovers.
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }

        // The session silently retries; it was never Established so no events.
        let result = tokio::time::timeout(Duration::from_millis(50), handle.next_event()).await;
        assert!(
            result.is_err(),
            "expected no events from a session that failed before Established"
        );
    }

    /// When a queued outbound UPDATE fails to write after the session is
    /// Established, the write failure in `wait_for_input`'s UPDATE arm feeds
    /// `TcpFailed` to the FSM, which tears down the session and emits
    /// `Terminated`.
    #[tokio::test]
    async fn test_outbound_update_write_failure_emits_terminated() {
        let (mock, mut peer) = MockTransport::pair();
        let mut handle = spawn_with(test_config(), mock);

        let update_tx = drive_to_established(&mut handle, &mut peer).await;

        // Make all subsequent sends fail and queue an outbound UPDATE.
        peer.fail_send.store(true, Ordering::SeqCst);
        update_tx
            .send(UpdateMessage {
                withdrawn: vec![],
                attributes: vec![],
                announced: vec![],
            })
            .await
            .unwrap();

        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for Terminated")
            .expect("session exited unexpectedly");
        assert!(
            matches!(event, SessionEvent::Terminated(_)),
            "expected Terminated after UPDATE write failure, got {event:?}"
        );
    }

    // ── Failed NOTIFICATION writes ──────────────────────────────────────────
    //
    // RFC 4271 §8.2.2 lists sending the NOTIFICATION as one action alongside
    // deleting the routes, dropping the TCP connection and changing state to
    // Idle; none of the others depends on the write succeeding.

    /// A [`MockTransport`] that fails every NOTIFICATION write and nothing
    /// else, so a keepalive cannot be what ends the session.
    struct NotificationWriteFails(MockTransport);

    struct NotificationWriterFails(MockWriter);

    impl BgpTransport for NotificationWriteFails {
        type Reader = MockReader;
        type Writer = NotificationWriterFails;

        fn into_split(self) -> (MockReader, NotificationWriterFails) {
            let (reader, writer) = self.0.into_split();
            (reader, NotificationWriterFails(writer))
        }
    }

    impl BgpWriter for NotificationWriterFails {
        fn queue(&mut self, msg: BgpMessage) -> io::Result<usize> {
            if matches!(msg, BgpMessage::Notification(_)) {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "mock: send failed",
                ));
            }
            self.0.queue(msg)
        }

        async fn flush(&mut self) -> io::Result<MessagesWritten> {
            self.0.flush().await
        }
    }

    const SHORT_RETRY: Duration = Duration::from_millis(200);

    /// A session that dials a loopback listener and wraps each connection in a
    /// fresh [`NotificationWriteFails`]. Every dial yields one `MockPeer`, which
    /// is how a test sees whether the session reconnected.
    async fn spawn_with_failing_notifications(
        hold_time: u16,
    ) -> (
        SpawnedSessionHandle,
        mpsc::UnboundedReceiver<MockPeer>,
        TcpListener,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = test_config();
        config.hold_time = hold_time;
        config.peer_addr = listener.local_addr().unwrap();
        config.connect_retry_time = SHORT_RETRY;

        let (peers_tx, peers_rx) = mpsc::unbounded_channel();
        let (mut session, handle) = Session::<NotificationWriteFails>::new(config);
        session.connect_factory = Some(Box::new(move |_stream| {
            let (mock, peer) = MockTransport::pair();
            let _ = peers_tx.send(peer);
            NotificationWriteFails(mock)
        }));
        tokio::spawn(session.run());
        (handle, peers_rx, listener)
    }

    async fn next_peer(peers: &mut mpsc::UnboundedReceiver<MockPeer>) -> MockPeer {
        tokio::time::timeout(Duration::from_secs(2), peers.recv())
            .await
            .expect("timed out waiting for the session to dial")
            .expect("session task ended")
    }

    async fn expect_terminated(
        handle: &mut SpawnedSessionHandle,
        within: Duration,
    ) -> TerminationReason {
        match tokio::time::timeout(within, handle.next_event()).await {
            Ok(Some(SessionEvent::Terminated(reason))) => reason,
            other => panic!("expected Terminated, got {other:?}"),
        }
    }

    /// RFC 4271 §8.2.2 Established, Event 8 (`AutomaticStop`).
    #[tokio::test]
    async fn failed_notification_write_on_automatic_stop_still_terminates_and_reconnects() {
        let (mut handle, mut peers, _listener) = spawn_with_failing_notifications(90).await;
        handle.start().await;
        let mut peer = next_peer(&mut peers).await;
        let updates = complete_handshake(&mut handle, &mut peer, peer_open()).await;

        handle
            .stop_sender()
            .send(SessionCommand::AutomaticStop {
                session: super::UpdateSender(updates),
                notification: NotificationMessage {
                    error: NotificationError::Cease(CeaseError::OutOfResources),
                    data: vec![],
                },
            })
            .await
            .unwrap();

        // RFC 8538 §4 turns on this side "generating" the NOTIFICATION, which
        // it did whether or not the write succeeded.
        assert_eq!(
            expect_terminated(&mut handle, Duration::from_secs(1)).await,
            TerminationReason::NotificationSent(NotificationMessage {
                error: NotificationError::Cease(CeaseError::OutOfResources),
                data: vec![],
            })
        );
        next_peer(&mut peers).await;
    }

    /// RFC 4271 §8.2.2 Established, Event 10 (`HoldTimer_Expires`).
    #[tokio::test]
    async fn failed_notification_write_on_hold_expiry_still_terminates_and_reconnects() {
        let (mut handle, mut peers, _listener) = spawn_with_failing_notifications(3).await;
        handle.start().await;
        let mut peer = next_peer(&mut peers).await;
        complete_handshake(&mut handle, &mut peer, peer_open()).await;

        // The peer says nothing more, so the 3 s hold timer expires.
        assert_eq!(
            expect_terminated(&mut handle, Duration::from_secs(5)).await,
            TerminationReason::NotificationSent(NotificationMessage {
                error: NotificationError::HoldTimerExpired,
                data: vec![],
            })
        );
        next_peer(&mut peers).await;
    }

    /// RFC 4271 §6.1: a message header error is answered with a NOTIFICATION,
    /// so the loss is one this side's NOTIFICATION caused (RFC 4724 §4), not a
    /// bare TCP failure — although the FSM only hears `TcpFailed`.
    #[tokio::test]
    async fn header_error_is_reported_as_a_sent_notification() {
        let (mock, mut peer) = MockTransport::pair();
        let mut handle = spawn_with(test_config(), mock);
        drive_to_established(&mut handle, &mut peer).await;

        peer.recv_tx
            .send(Err(codec_error(4, CodecError::InvalidMarker)))
            .unwrap();

        assert_eq!(
            expect_terminated(&mut handle, Duration::from_secs(1)).await,
            TerminationReason::NotificationSent(NotificationMessage {
                error: NotificationError::MessageHeader(MsgHeaderError::ConnectionNotSynchronized),
                data: vec![],
            })
        );
    }

    /// RFC 4271 §6.6 / RFC 6608: an unexpected message in Established draws a
    /// Finite State Machine Error NOTIFICATION.
    #[tokio::test]
    async fn unexpected_message_is_reported_as_a_sent_notification() {
        let (mock, mut peer) = MockTransport::pair();
        let mut handle = spawn_with(test_config(), mock);
        drive_to_established(&mut handle, &mut peer).await;

        peer.recv_tx.send(Ok(peer_open())).unwrap();

        assert_eq!(
            expect_terminated(&mut handle, Duration::from_secs(1)).await,
            TerminationReason::NotificationSent(NotificationMessage {
                error: NotificationError::FsmErrorEstablished,
                data: vec![1],
            })
        );
    }

    /// #373: each Established session has its own UPDATE queue. Once the
    /// session ends, its queue is closed, so whatever was put on it is never
    /// sent and a producer that still holds it is told (`Closed`, not `Full`);
    /// the next session gets a new one.
    #[tokio::test]
    async fn each_session_has_its_own_update_queue_closed_when_it_ends() {
        let (mut handle, mut peers, _listener) = spawn_with_failing_notifications(90).await;
        handle.start().await;
        let mut peer = next_peer(&mut peers).await;
        let first = complete_handshake(&mut handle, &mut peer, peer_open()).await;

        drop(peer.recv_tx);
        assert_eq!(
            expect_terminated(&mut handle, Duration::from_secs(1)).await,
            TerminationReason::Unclean
        );
        let stale = UpdateMessage {
            withdrawn: vec![],
            attributes: vec![],
            announced: vec![],
        };
        assert!(
            matches!(
                first.try_send(stale),
                Err(mpsc::error::TrySendError::Closed(_))
            ),
            "the ended session's queue still takes UPDATEs"
        );

        let mut peer = next_peer(&mut peers).await;
        let second = complete_handshake(&mut handle, &mut peer, peer_open()).await;
        assert!(
            !second.same_channel(&first),
            "the new session reuses the old queue"
        );
        assert!(!second.is_closed());
    }

    /// RFC 4724 §4.2: a TCP session that ends with no NOTIFICATION.
    #[tokio::test]
    async fn closed_connection_is_reported_as_unclean() {
        let (mock, mut peer) = MockTransport::pair();
        let mut handle = spawn_with(test_config(), mock);
        drive_to_established(&mut handle, &mut peer).await;

        drop(peer.recv_tx);

        assert_eq!(
            expect_terminated(&mut handle, Duration::from_secs(1)).await,
            TerminationReason::Unclean
        );
    }

    /// RFC 4271 §8.2.2 Established, Event 2 (`ManualStop`), and the same stop
    /// carrying a caller's NOTIFICATION: Idle, with no reconnect.
    #[tokio::test]
    async fn failed_notification_write_on_stop_still_terminates_and_stays_down() {
        let max_prefix = SessionCommand::Notification(NotificationMessage {
            error: NotificationError::Cease(CeaseError::MaximumNumberOfPrefixesReached),
            data: vec![],
        });
        for command in [SessionCommand::Stop, max_prefix] {
            let (mut handle, mut peers, _listener) = spawn_with_failing_notifications(90).await;
            handle.start().await;
            let mut peer = next_peer(&mut peers).await;
            complete_handshake(&mut handle, &mut peer, peer_open()).await;

            handle.stop_sender().send(command).await.unwrap();

            let reason = expect_terminated(&mut handle, Duration::from_secs(1)).await;
            assert!(
                matches!(reason, TerminationReason::OperatorStop(_)),
                "{reason:?}"
            );
            assert!(
                tokio::time::timeout(MIN_CONNECT_RETRY_TIME * 2, peers.recv())
                    .await
                    .is_err(),
                "a stopped session dialled again"
            );
        }
    }

    /// RFC 4271 §8.2.2 `OpenSent`, Event 10. The session never reached
    /// Established, so there is no `Terminated`, but the reconnect this
    /// implementation schedules on hold expiry must survive the failed write.
    #[tokio::test]
    async fn failed_notification_write_in_open_sent_still_reconnects() {
        let (handle, mut peers, _listener) = spawn_with_failing_notifications(90).await;
        handle.start().await;
        let mut peer = next_peer(&mut peers).await;
        let sent = tokio::time::timeout(Duration::from_secs(1), peer.send_rx.recv())
            .await
            .expect("timed out waiting for OPEN");
        assert!(matches!(sent, Some(BgpMessage::Open(_))), "{sent:?}");

        // Skip the 4-minute OpenSent hold timer, then dial in real time.
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(241)).await;
        tokio::time::resume();

        next_peer(&mut peers).await;
    }

    /// `stop_sender` returns a live `Sender` that can enqueue a `Stop` command.
    ///
    /// The clone must share the underlying channel with `handle.cmd_tx` so that
    /// a `Stop` sent through it is received by the session task.
    #[tokio::test]
    async fn test_stop_sender_can_stop_session() {
        use crate::transport::SessionCommand;

        let (mock, mut peer) = MockTransport::pair();
        let mut handle = spawn_with(test_config(), mock);

        drive_to_established(&mut handle, &mut peer).await;

        // Obtain a stop sender and use it to send a Stop command.
        let stop_tx = handle.stop_sender();
        stop_tx.send(SessionCommand::Stop).await.unwrap();

        // The session should emit Terminated in response to Stop.
        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for event after Stop")
            .expect("session exited without emitting an event");
        assert!(
            matches!(event, SessionEvent::Terminated(_)),
            "expected Terminated after Stop command, got {event:?}"
        );
    }

    /// RFC 7606 treat-as-withdraw: a [`MalformedUpdate`] with `treat_as_withdraw=true`
    /// must keep the session alive and emit a [`SessionEvent::RouteUpdate`] whose
    /// withdrawn set contains every announced NLRI from the original message.
    #[tokio::test]
    async fn test_rfc7606_treat_as_withdraw_keeps_session_up_and_withdraws_nlri() {
        let (mock, mut peer) = MockTransport::pair();
        let mut handle = spawn_with(test_config(), mock);

        drive_to_established(&mut handle, &mut peer).await;

        // Build a MalformedUpdate: ORIGIN was bad (treat-as-withdraw), two
        // announced prefixes.  The decoder would produce this when it encounters
        // a malformed ORIGIN attribute alongside valid NLRI in an UPDATE.
        let prefix_a: Nlri<StdIpv4Addr> = Nlri::new(StdIpv4Addr::new(10, 1, 0, 0), 24).unwrap();
        let prefix_b: Nlri<StdIpv4Addr> = Nlri::new(StdIpv4Addr::new(10, 2, 0, 0), 24).unwrap();

        let malformed = BgpMessage::from(MalformedUpdate {
            update: UpdateMessage {
                withdrawn: vec![],
                attributes: vec![PathAttribute::Med(100)],
                announced: vec![prefix_a, prefix_b],
            },
            errors: vec![AttributeDecodeError {
                type_code: 1, // ORIGIN
                policy: AttributeErrorPolicy::TreatAsWithdraw,
                detail: "invalid origin value",
            }],
            treat_as_withdraw: true,
            session_reset: false,
            wire: vec![],
        });
        peer.recv_tx.send(Ok(malformed)).unwrap();

        // Session must not emit Terminated — it must stay up.
        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for RouteUpdate after malformed UPDATE")
            .expect("session exited unexpectedly");

        let u = expect_route_update(event);
        // treat-as-withdraw: announced list must be empty.
        assert!(
            u.announced.is_empty(),
            "treat-as-withdraw must clear announced, got {:?}",
            u.announced
        );
        // Both prefixes must appear in withdrawn.
        assert!(
            u.withdrawn.contains(&prefix_a),
            "withdrawn must contain {prefix_a:?}"
        );
        assert!(
            u.withdrawn.contains(&prefix_b),
            "withdrawn must contain {prefix_b:?}"
        );

        // Confirm the session is still alive: send a KEEPALIVE and verify the
        // session does NOT emit Terminated within a short window.
        peer.recv_tx.send(Ok(BgpMessage::Keepalive)).unwrap();
        let result = tokio::time::timeout(Duration::from_millis(100), handle.next_event()).await;
        assert!(
            result.is_err() || !matches!(result.unwrap(), Some(SessionEvent::Terminated(_))),
            "session must not terminate after a treat-as-withdraw malformed UPDATE"
        );
    }

    /// RFC 7606 §3(g)/(h): a [`MalformedUpdate`] with `session_reset=true`
    /// (a duplicated `MP_REACH_NLRI`/`MP_UNREACH_NLRI`) is the one per-attribute
    /// error that must actually reset the session — a Malformed Attribute
    /// List NOTIFICATION MUST be sent and the connection torn down, unlike
    /// every other RFC 7606 outcome which keeps the session up.
    ///
    /// Also asserts the specific `TerminationReason`, not just that some
    /// `Terminated` event fires: this is a locally-initiated protocol-error
    /// teardown, so it is reported with the NOTIFICATION this side sent, not as
    /// `Unclean`: RFC 4724 §4 keeps the normal BGP procedures for it, unless
    /// the RFC 8538 N bit was exchanged.
    #[tokio::test]
    async fn test_rfc7606_session_reset_sends_notification_and_terminates() {
        let (mock, mut peer) = MockTransport::pair();
        let mut handle = spawn_with(test_config(), mock);

        drive_to_established(&mut handle, &mut peer).await;

        let malformed = BgpMessage::from(MalformedUpdate {
            update: UpdateMessage {
                withdrawn: vec![],
                attributes: vec![],
                announced: vec![],
            },
            errors: vec![AttributeDecodeError {
                type_code: 14, // MP_REACH_NLRI
                policy: AttributeErrorPolicy::SessionReset {
                    error: NotificationError::UpdateMessage(UpdateMsgError::MalformedAttributeList),
                    data: vec![],
                },
                detail: "duplicate attribute type code",
            }],
            treat_as_withdraw: false,
            session_reset: true,
            wire: vec![],
        });
        peer.recv_tx.send(Ok(malformed)).unwrap();

        let notification = tokio::time::timeout(Duration::from_secs(1), peer.send_rx.recv())
            .await
            .expect("timed out waiting for the Malformed Attribute List NOTIFICATION")
            .expect("channel closed before the NOTIFICATION was sent");
        assert!(
            matches!(
                notification,
                BgpMessage::Notification(NotificationMessage {
                    error: NotificationError::UpdateMessage(UpdateMsgError::MalformedAttributeList),
                    ..
                })
            ),
            "expected UpdateMessage/MalformedAttributeList NOTIFICATION (RFC 7606 §3(g)), got {notification:?}"
        );

        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for Terminated")
            .expect("session exited without emitting an event");
        assert!(
            matches!(
                &event,
                SessionEvent::Terminated(TerminationReason::NotificationSent(n))
                    if n.error == NotificationError::UpdateMessage(UpdateMsgError::MalformedAttributeList)
            ),
            "expected Terminated(NotificationSent(MalformedAttributeList)), got {event:?}"
        );
    }

    /// RFC 4271 §6.3 (not amended by RFC 7606): an unrecognized well-known
    /// attribute is the *other* per-attribute error that escalates to a
    /// full session reset. Unlike the duplicate-MP_REACH_NLRI case above,
    /// this one carries a specific Data field (the offending attribute's
    /// type, length, and value) — proving `handle_malformed_update` uses
    /// the error's own carried `NotificationError`/data rather than always
    /// hardcoding Malformed Attribute List with no data.
    #[tokio::test]
    async fn test_unrecognized_well_known_attribute_sends_correct_notification_and_terminates() {
        let (mock, mut peer) = MockTransport::pair();
        let mut handle = spawn_with(test_config(), mock);

        drive_to_established(&mut handle, &mut peer).await;

        let malformed = BgpMessage::from(MalformedUpdate {
            update: UpdateMessage {
                withdrawn: vec![],
                attributes: vec![],
                announced: vec![],
            },
            errors: vec![AttributeDecodeError {
                type_code: 210,
                policy: AttributeErrorPolicy::SessionReset {
                    error: NotificationError::UpdateMessage(
                        UpdateMsgError::UnrecognizedWellKnownAttribute,
                    ),
                    data: vec![210, 3, 1, 2, 3],
                },
                detail: "unrecognized well-known attribute (Optional bit not set)",
            }],
            treat_as_withdraw: false,
            session_reset: true,
            wire: vec![],
        });
        peer.recv_tx.send(Ok(malformed)).unwrap();

        let notification = tokio::time::timeout(Duration::from_secs(1), peer.send_rx.recv())
            .await
            .expect("timed out waiting for the Unrecognized Well-known Attribute NOTIFICATION")
            .expect("channel closed before the NOTIFICATION was sent");
        assert_eq!(
            notification,
            BgpMessage::Notification(NotificationMessage {
                error: NotificationError::UpdateMessage(
                    UpdateMsgError::UnrecognizedWellKnownAttribute
                ),
                data: vec![210, 3, 1, 2, 3],
            }),
            "expected UpdateMessage/UnrecognizedWellKnownAttribute NOTIFICATION carrying \
             the offending attribute (type, length, value) in Data (RFC 4271 §6.3), \
             got {notification:?}"
        );

        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for Terminated")
            .expect("session exited without emitting an event");
        assert!(
            matches!(
                &event,
                SessionEvent::Terminated(TerminationReason::NotificationSent(n))
                    if n.error == NotificationError::UpdateMessage(UpdateMsgError::UnrecognizedWellKnownAttribute)
            ),
            "expected Terminated(NotificationSent(UnrecognizedWellKnownAttribute)), got {event:?}"
        );
    }

    /// [Codex — PR #41 follow-up] RFC 7606 §5.2 "Missing NLRI": an UPDATE
    /// with valid `ORIGIN`/`AS_PATH` but a malformed `NEXT_HOP` (§3(e)'s
    /// treat-as-withdraw policy) and no reachable NLRI at all must reset
    /// the session — not be silently forwarded as an ordinary
    /// treat-as-withdraw. ironbgpd's `process_update`'s missing-mandatory-
    /// attribute check (added for the original PR #31/#41 gap) only
    /// inspects the *already-transformed* message, and `make_treat_as_withdraw`
    /// strips `ORIGIN`/`AS_PATH`/`NEXT_HOP` unconditionally — so a decode-time
    /// attribute error (as opposed to an attribute simply being absent) on
    /// an NLRI-less UPDATE would reach the daemon looking exactly like an
    /// innocuous empty End-of-RIB, bypassing that check entirely. This
    /// must be caught here, in `handle_malformed_update`, while `m.errors`
    /// and the original (pre-transform) `m.update` are still available.
    #[tokio::test]
    async fn test_rfc7606_missing_nlri_with_treat_as_withdraw_error_resets_session() {
        use ironbgp_types::{AsPath, Asn, Origin};

        let (mock, mut peer) = MockTransport::pair();
        let mut handle = spawn_with(test_config(), mock);

        drive_to_established(&mut handle, &mut peer).await;

        let malformed = BgpMessage::from(MalformedUpdate {
            update: UpdateMessage {
                withdrawn: vec![],
                // ORIGIN and AS_PATH are both present and valid; NEXT_HOP
                // was malformed and has already been dropped by the
                // decoder. No traditional NLRI, no MP_REACH_NLRI at all.
                attributes: vec![
                    PathAttribute::Origin(Origin::Igp),
                    PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65002)])),
                ],
                announced: vec![],
            },
            errors: vec![AttributeDecodeError {
                type_code: 3, // NEXT_HOP
                policy: AttributeErrorPolicy::TreatAsWithdraw,
                detail: "invalid NEXT_HOP length",
            }],
            treat_as_withdraw: true,
            session_reset: false,
            wire: vec![],
        });
        peer.recv_tx.send(Ok(malformed)).unwrap();

        let notification = tokio::time::timeout(Duration::from_secs(1), peer.send_rx.recv())
            .await
            .expect("timed out waiting for the Malformed Attribute List NOTIFICATION")
            .expect("channel closed before the NOTIFICATION was sent");
        assert!(
            matches!(
                notification,
                BgpMessage::Notification(NotificationMessage {
                    error: NotificationError::UpdateMessage(UpdateMsgError::MalformedAttributeList),
                    ..
                })
            ),
            "expected UpdateMessage/MalformedAttributeList NOTIFICATION (RFC 7606 §5.2), \
             got {notification:?}"
        );

        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for Terminated")
            .expect("session exited without emitting an event");
        assert!(
            matches!(
                &event,
                SessionEvent::Terminated(TerminationReason::NotificationSent(n))
                    if n.error == NotificationError::UpdateMessage(UpdateMsgError::MalformedAttributeList)
            ),
            "expected Terminated(NotificationSent(MalformedAttributeList)), got {event:?}"
        );
    }

    /// [Codex — second follow-up] Companion to the test above, closing the
    /// exact gap Codex flagged in it: there, `ORIGIN`/`AS_PATH` were valid
    /// and survived decoding, which alone made `m.update.attributes`
    /// non-empty and masked whether the fix actually consulted `m.errors`
    /// at all. Here, the malformed `NEXT_HOP` is the message's *only*
    /// attribute — nothing survives decoding, so `m.update.attributes` is
    /// empty, indistinguishable from a legitimate empty End-of-RIB unless
    /// `is_nlri_less_with_attributes` also inspects `m.errors` for the
    /// attribute the decoder already stripped.
    #[tokio::test]
    async fn test_rfc7606_missing_nlri_with_only_malformed_attribute_resets_session() {
        let (mock, mut peer) = MockTransport::pair();
        let mut handle = spawn_with(test_config(), mock);

        drive_to_established(&mut handle, &mut peer).await;

        let malformed = BgpMessage::from(MalformedUpdate {
            update: UpdateMessage {
                withdrawn: vec![],
                // NEXT_HOP was the only attribute on the wire, and it was
                // malformed — the decoder has already removed it, so
                // nothing survives here. No traditional NLRI, no
                // MP_REACH_NLRI, no MP_UNREACH_NLRI at all.
                attributes: vec![],
                announced: vec![],
            },
            errors: vec![AttributeDecodeError {
                type_code: 3, // NEXT_HOP
                policy: AttributeErrorPolicy::TreatAsWithdraw,
                detail: "invalid NEXT_HOP length",
            }],
            treat_as_withdraw: true,
            session_reset: false,
            wire: vec![],
        });
        peer.recv_tx.send(Ok(malformed)).unwrap();

        let notification = tokio::time::timeout(Duration::from_secs(1), peer.send_rx.recv())
            .await
            .expect("timed out waiting for the Malformed Attribute List NOTIFICATION")
            .expect("channel closed before the NOTIFICATION was sent");
        assert!(
            matches!(
                notification,
                BgpMessage::Notification(NotificationMessage {
                    error: NotificationError::UpdateMessage(UpdateMsgError::MalformedAttributeList),
                    ..
                })
            ),
            "expected UpdateMessage/MalformedAttributeList NOTIFICATION (RFC 7606 §5.2), \
             got {notification:?}"
        );

        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for Terminated")
            .expect("session exited without emitting an event");
        assert!(
            matches!(
                &event,
                SessionEvent::Terminated(TerminationReason::NotificationSent(n))
                    if n.error == NotificationError::UpdateMessage(UpdateMsgError::MalformedAttributeList)
            ),
            "expected Terminated(NotificationSent(MalformedAttributeList)), got {event:?}"
        );
    }

    // ── RFC 4271 §6.1 Message Header Error NOTIFICATION ───────────────────────

    #[tokio::test]
    async fn test_invalid_marker_sends_message_header_notification() {
        let (mock, mut peer) = MockTransport::pair();
        let mut handle = spawn_with(test_config(), mock);

        drive_to_established(&mut handle, &mut peer).await;

        peer.recv_tx
            .send(Err(codec_error(4, CodecError::InvalidMarker)))
            .unwrap();

        let msg = tokio::time::timeout(Duration::from_secs(1), peer.send_rx.recv())
            .await
            .expect("timed out waiting for NOTIFICATION")
            .expect("mock channel closed before NOTIFICATION");
        assert_eq!(
            msg,
            BgpMessage::Notification(NotificationMessage {
                error: NotificationError::MessageHeader(MsgHeaderError::ConnectionNotSynchronized),
                data: vec![],
            }),
            "expected a Message Header Error / Connection Not Synchronized NOTIFICATION, got {msg:?}"
        );
    }

    #[tokio::test]
    async fn test_invalid_length_sends_message_header_notification_with_length_in_data() {
        let (mock, mut peer) = MockTransport::pair();
        let mut handle = spawn_with(test_config(), mock);

        drive_to_established(&mut handle, &mut peer).await;

        peer.recv_tx
            .send(Err(codec_error(4, CodecError::InvalidLength(5000))))
            .unwrap();

        let msg = tokio::time::timeout(Duration::from_secs(1), peer.send_rx.recv())
            .await
            .expect("timed out waiting for NOTIFICATION")
            .expect("mock channel closed before NOTIFICATION");
        assert_eq!(
            msg,
            BgpMessage::Notification(NotificationMessage {
                error: NotificationError::MessageHeader(MsgHeaderError::BadMessageLength),
                data: 5000u16.to_be_bytes().to_vec(),
            }),
            "expected a Message Header Error / Bad Message Length NOTIFICATION carrying the \
             erroneous length in data, got {msg:?}"
        );
    }

    #[tokio::test]
    async fn test_unknown_message_type_sends_message_header_notification_with_type_in_data() {
        let (mock, mut peer) = MockTransport::pair();
        let mut handle = spawn_with(test_config(), mock);

        drive_to_established(&mut handle, &mut peer).await;

        peer.recv_tx
            .send(Err(codec_error(99, CodecError::UnknownMessageType(99))))
            .unwrap();

        let msg = tokio::time::timeout(Duration::from_secs(1), peer.send_rx.recv())
            .await
            .expect("timed out waiting for NOTIFICATION")
            .expect("mock channel closed before NOTIFICATION");
        assert_eq!(
            msg,
            BgpMessage::Notification(NotificationMessage {
                error: NotificationError::MessageHeader(MsgHeaderError::BadMessageType),
                data: vec![99],
            }),
            "expected a Message Header Error / Bad Message Type NOTIFICATION carrying the \
             erroneous type byte in data, got {msg:?}"
        );
    }

    /// RFC 4271 §6.2: an OPEN optional parameter with an unrecognized
    /// Parameter Type must produce NOTIFICATION(OPEN Error, Unsupported
    /// Optional Parameter), not a silent connection drop.
    #[tokio::test]
    async fn test_unsupported_optional_parameter_sends_open_message_notification() {
        let (mock, mut peer) = MockTransport::pair();
        let handle = spawn_with(test_config(), mock);

        // In OpenSent, where an OPEN is awaited.
        handle.start().await;
        let ours = tokio::time::timeout(Duration::from_secs(1), peer.send_rx.recv()).await;
        assert!(matches!(ours, Ok(Some(BgpMessage::Open(_)))), "{ours:?}");

        peer.recv_tx
            .send(Err(codec_error(
                1,
                CodecError::UnsupportedOptionalParameter { param_type: 42 },
            )))
            .unwrap();

        let msg = tokio::time::timeout(Duration::from_secs(1), peer.send_rx.recv())
            .await
            .expect("timed out waiting for NOTIFICATION")
            .expect("mock channel closed before NOTIFICATION");
        assert_eq!(
            msg,
            BgpMessage::Notification(NotificationMessage {
                error: NotificationError::OpenMessage(OpenMsgError::UnsupportedOptionalParameter),
                data: vec![],
            }),
            "expected an OPEN Message Error / Unsupported Optional Parameter \
             NOTIFICATION, got {msg:?}"
        );
    }

    /// RFC 7606 attribute-discard: a [`MalformedUpdate`] with `treat_as_withdraw=false`
    /// must keep the session alive and forward the cleaned UPDATE (bad attributes
    /// already stripped by the decoder) as a [`SessionEvent::RouteUpdate`].
    #[tokio::test]
    async fn test_rfc7606_attribute_discard_keeps_session_up_and_forwards_update() {
        use ironbgp_types::Origin;

        let (mock, mut peer) = MockTransport::pair();
        let mut handle = spawn_with(test_config(), mock);

        drive_to_established(&mut handle, &mut peer).await;

        // MED was malformed (attribute-discard).  The decoder strips it and
        // keeps ORIGIN.  The cleaned update still announces a prefix.
        let prefix: Nlri<StdIpv4Addr> = Nlri::new(StdIpv4Addr::new(192, 168, 1, 0), 24).unwrap();

        let malformed = BgpMessage::from(MalformedUpdate {
            update: UpdateMessage {
                withdrawn: vec![],
                // MED was bad and has been dropped; only ORIGIN and NEXT_HOP survive.
                attributes: vec![
                    PathAttribute::Origin(Origin::Igp),
                    PathAttribute::NextHop(StdIpv4Addr::new(10, 0, 0, 1)),
                ],
                announced: vec![prefix],
            },
            errors: vec![AttributeDecodeError {
                type_code: 4, // MED
                policy: AttributeErrorPolicy::AttributeDiscard,
                detail: "wrong length for MED",
            }],
            treat_as_withdraw: false,
            session_reset: false,
            wire: vec![],
        });
        peer.recv_tx.send(Ok(malformed)).unwrap();

        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for RouteUpdate after attribute-discard UPDATE")
            .expect("session exited unexpectedly");

        let u = expect_route_update(event);
        // attribute-discard: announcement must be preserved.
        assert!(
            u.announced.contains(&prefix),
            "announced must contain {prefix:?} after attribute-discard"
        );
        // No spurious withdrawals.
        assert!(
            u.withdrawn.is_empty(),
            "withdrawn must be empty after attribute-discard, got {:?}",
            u.withdrawn
        );

        // Confirm session is still alive.
        peer.recv_tx.send(Ok(BgpMessage::Keepalive)).unwrap();
        let result = tokio::time::timeout(Duration::from_millis(100), handle.next_event()).await;
        assert!(
            result.is_err() || !matches!(result.unwrap(), Some(SessionEvent::Terminated(_))),
            "session must not terminate after an attribute-discard malformed UPDATE"
        );
    }

    /// When `spawn_with` injects a transport that immediately fails (send error on OPEN),
    /// the FSM receives `TcpFailed` and queues a 120 s `ConnectRetryTimer`.  After advancing
    /// mock time past that deadline the timer fires, the FSM emits a second
    /// `InitiateTcpConnect`, and since there is no pending transport AND no connect
    /// factory (injected-transport mode), `pending_input` is set to `TcpFailed`,
    /// keeping the session in its retry backoff loop.
    #[tokio::test]
    async fn test_no_pending_transport_on_retry_sets_tcp_failed_input() {
        tokio::time::pause();

        let (mock, peer) = MockTransport::pair();
        // Fail the very first send so the FSM never establishes.
        peer.fail_send.store(true, Ordering::SeqCst);

        let mut handle = spawn_with(test_config(), mock);
        handle.start().await;

        // Let the session task run: ManualStart → InitiateTcpConnect (consumes the
        // injected transport) → TcpConnected → SendMessage(OPEN) fails →
        // execute returns false → TcpFailed → FSM schedules ConnectRetryTimer(120 s).
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }

        // Advance past the 120 s retry deadline so ConnectRetryTimerExpired fires,
        // which triggers a second InitiateTcpConnect — now with no pending transport
        // and no connect factory (lines 455-459: pending_input = TcpFailed).
        tokio::time::advance(Duration::from_secs(121)).await;
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }

        // Session silently retries; it was never Established so no events.
        let result = tokio::time::timeout(Duration::from_millis(10), handle.next_event()).await;
        assert!(
            result.is_err(),
            "session should not emit events while retrying without a transport"
        );
    }

    /// `make_treat_as_withdraw` must convert `MpReachNlri` attributes into
    /// `MpUnreachNlri` (lines 567-570) so that IPv6 prefixes are also withdrawn.
    #[tokio::test]
    async fn test_treat_as_withdraw_converts_mp_reach_to_mp_unreach() {
        use crate::message::{MpReachNlri, Prefix};
        use ironbgp_types::{AfiSafi, NextHop, Nlri};
        use std::net::Ipv6Addr;

        let prefix_v6: Nlri<Ipv6Addr> = "2001:db8::/32".parse().unwrap();

        let (mock, mut peer) = MockTransport::pair();
        let mut handle = spawn_with(test_config(), mock);
        drive_to_established(&mut handle, &mut peer).await;

        let malformed = BgpMessage::from(MalformedUpdate {
            update: UpdateMessage {
                withdrawn: vec![],
                attributes: vec![PathAttribute::MpReachNlri(MpReachNlri {
                    afi_safi: AfiSafi::IPV6_UNICAST,
                    next_hop: NextHop::V6("2001:db8::1".parse().unwrap()),
                    prefixes: vec![Prefix::V6(prefix_v6)],
                })],
                announced: vec![],
            },
            errors: vec![AttributeDecodeError {
                type_code: 14, // MP_REACH_NLRI
                policy: AttributeErrorPolicy::TreatAsWithdraw,
                detail: "malformed mp_reach",
            }],
            treat_as_withdraw: true,
            session_reset: false,
            wire: vec![],
        });
        peer.recv_tx.send(Ok(malformed)).unwrap();

        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for RouteUpdate")
            .expect("session exited");

        let u = expect_route_update(event);
        let has_unreach = u.attributes.iter().any(
            |a| matches!(a, PathAttribute::MpUnreachNlri(m) if m.afi_safi == AfiSafi::IPV6_UNICAST),
        );
        assert!(
            has_unreach,
            "expected MpUnreachNlri in treat-as-withdraw result"
        );
    }

    /// `FramedBgpTransport::send` returns the socket's own `io::Error` when the
    /// write fails.
    ///
    /// The failure is induced by shutting down our own write half, which takes
    /// effect before `shutdown` returns. Closing the peer instead would not:
    /// writes keep succeeding until the peer's reset arrives, and no number of
    /// `yield_now` calls guarantees that it has.
    #[tokio::test]
    async fn test_framed_transport_send_io_error_is_forwarded() {
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (client_stream, server_accept) =
            tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
        let client_stream = client_stream.unwrap();
        // Kept open, so the local shutdown is the only thing that can fail the write.
        let (_server_stream, _addr) = server_accept.unwrap();

        let mut transport = FramedBgpTransport::from_stream(client_stream);
        transport.shutdown_write().await.unwrap();

        let err = transport
            .send(BgpMessage::Keepalive)
            .await
            .expect_err("send on a shut-down write half must fail");
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
        assert!(
            err.raw_os_error().is_some(),
            "expected the OS error itself, got {err:?}"
        );
    }

    /// RFC 4271 §6.8, collision resolution rule 2 (quoted verbatim from
    /// rfc-editor.org/rfc/rfc4271):
    ///
    /// > If the value of the local BGP Identifier is less than the remote
    /// > one, the local system closes the BGP connection that already
    /// > exists (the one that is already in the OpenConfirm state), and
    /// > accepts the BGP connection initiated by the remote system.
    ///
    /// `local_bgp_id` = 10.0.0.1 (`test_config()`), candidate's BGP ID
    /// (from its OPEN) = 10.0.0.2, matching the existing connection's
    /// already-known peer ID — a genuine same-peer collision. local < peer,
    /// so the existing connection must be closed and the candidate adopted.
    ///
    /// Unlike the pre-fix version of this test, this one completes a real
    /// second handshake over the adopted connection and confirms
    /// `Established` — possible now because `spawn()` gives the candidate a
    /// real `connect_factory`-wrapped transport, not a mock with nowhere to
    /// bridge a raw `TcpStream` into.
    #[tokio::test]
    async fn test_collision_candidate_matching_id_lower_local_adopts_incoming_end_to_end() {
        let candidate_bgp_id = Ipv4Addr::new(10, 0, 0, 2);
        let (mut handle, mut existing_peer) = spawn_to_open_confirm(candidate_bgp_id).await;

        let (incoming, mut candidate_peer) = candidate_pair().await;
        handle
            .incoming_sender()
            .send(SessionCommand::IncomingConnection(incoming))
            .await
            .unwrap();

        // Candidate's OPEN carries the SAME BGP ID as the existing
        // connection's already-known peer — this is what makes it a
        // genuine RFC 4271 §6.8 collision rather than an unrelated
        // connection that happens to share the peer's address.
        let mut candidate_open = peer_open();
        if let BgpMessage::Open(ref mut o) = candidate_open {
            o.bgp_id = candidate_bgp_id;
        }
        candidate_peer.send(candidate_open).await.unwrap();

        // The existing connection must see the Cease/ConnectionCollisionResolution
        // NOTIFICATION (RFC 4271 §8.2.2), then close.
        let notification = tokio::time::timeout(Duration::from_secs(1), existing_peer.recv())
            .await
            .expect("timed out waiting for the collision NOTIFICATION")
            .expect("existing connection closed before the NOTIFICATION")
            .expect("decode error on the collision NOTIFICATION");
        assert!(
            matches!(
                notification,
                BgpMessage::Notification(NotificationMessage {
                    error: NotificationError::Cease(CeaseError::ConnectionCollisionResolution),
                    ..
                })
            ),
            "expected Cease/ConnectionCollisionResolution NOTIFICATION (RFC 4271 §8.2.2), got {notification:?}"
        );
        let closed = tokio::time::timeout(Duration::from_secs(1), existing_peer.recv())
            .await
            .expect("timed out waiting for the old connection to close");
        assert!(
            closed.is_none(),
            "existing connection must be closed when adopting a validated \
             higher-ID candidate (RFC 4271 §6.8 rule 2), got {closed:?}"
        );

        // Complete the handshake over the newly-adopted candidate connection
        // and confirm the session actually re-establishes over it.
        let sent_open = tokio::time::timeout(Duration::from_secs(1), candidate_peer.recv())
            .await
            .expect("timed out waiting for OPEN on the adopted connection")
            .expect("adopted connection closed before OPEN")
            .expect("decode error");
        assert!(matches!(sent_open, BgpMessage::Open(_)));
        let ka = tokio::time::timeout(Duration::from_secs(1), candidate_peer.recv())
            .await
            .expect("timed out waiting for KEEPALIVE on the adopted connection")
            .expect("adopted connection closed before KEEPALIVE")
            .expect("decode error");
        assert!(matches!(ka, BgpMessage::Keepalive));
        candidate_peer.send(BgpMessage::Keepalive).await.unwrap();

        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for Established")
            .expect("session channel closed");
        assert!(
            matches!(event, SessionEvent::Established(_)),
            "expected Established over the adopted connection, got {event:?}"
        );
    }

    /// RFC 4271 §6.8, collision resolution rule 3 (same source as above):
    ///
    /// > Otherwise, the local system closes the newly created BGP
    /// > connection (the one associated with the newly received OPEN
    /// > message), and continues to use the existing one (the one that is
    /// > already in the OpenConfirm state).
    ///
    /// `local_bgp_id` = 10.0.0.1, candidate's BGP ID = 10.0.0.0 (lower than
    /// local), matching the existing connection's already-known peer ID —
    /// local > peer, so the existing connection must be kept (reaching
    /// `Established` over it) and the candidate's socket must actually
    /// close, not linger. The candidate had our OPEN (RFC 4271 §8.2.2,
    /// Event 17), so it is closed with Cease / Connection Collision
    /// Resolution (§6.8; RFC 4486 §4).
    #[tokio::test]
    async fn test_collision_candidate_matching_id_higher_local_keeps_existing_rejects_candidate() {
        let candidate_bgp_id = Ipv4Addr::new(10, 0, 0, 0);
        let (mut handle, mut existing_peer) = spawn_to_open_confirm(candidate_bgp_id).await;

        let (incoming, mut candidate_peer) = candidate_pair().await;
        handle
            .incoming_sender()
            .send(SessionCommand::IncomingConnection(incoming))
            .await
            .unwrap();

        let mut candidate_open = peer_open();
        if let BgpMessage::Open(ref mut o) = candidate_open {
            o.bgp_id = candidate_bgp_id;
        }
        candidate_peer.send(candidate_open).await.unwrap();

        // Existing connection must be entirely undisturbed: completing its
        // handshake still reaches Established.
        existing_peer.send(BgpMessage::Keepalive).await.unwrap();
        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for Established")
            .expect("session channel closed");
        assert!(
            matches!(event, SessionEvent::Established(_)),
            "expected Established over the kept existing connection \
             (RFC 4271 §6.8 rule 3), got {event:?}"
        );

        // The rejected candidate had our OPEN, so it is closed "by sending
        // the NOTIFICATION message with the Error Code Cease" (§6.8), subcode
        // Connection Collision Resolution (RFC 4486 §4).
        expect_our_open_on_candidate(&mut candidate_peer).await;
        expect_candidate_closed_with(
            &mut candidate_peer,
            NotificationError::Cease(CeaseError::ConnectionCollisionResolution),
        )
        .await;
    }

    /// The actual regression test for the gap Codex's review of this PR
    /// found: RFC 4271 §6.8's collision-resolution procedure only applies
    /// "when...there is a connection to a remote BGP speaker whose BGP
    /// Identifier equals the one in the [new] OPEN message." The pre-fix
    /// code skipped that precondition — it compared the local BGP ID
    /// against whatever the *existing* connection's peer ID already was,
    /// without ever confirming the candidate actually belonged to that same
    /// peer, so a second connection from the peer's configured address
    /// carrying a *different* BGP Identifier could still run the tiebreak
    /// and tear down a healthy connection.
    ///
    /// Existing connection's known peer ID is 10.0.0.2 (> local 10.0.0.1).
    /// The candidate sends an OPEN with a *different* ID, 10.0.0.9 — also >
    /// local, so the naive (pre-fix) tiebreak math would have said "adopt."
    /// The fix must reject the candidate anyway, since its identity doesn't
    /// match the connection it's supposedly colliding with, and leave the
    /// existing connection to reach `Established` untouched.
    #[tokio::test]
    async fn test_collision_candidate_mismatched_bgp_id_rejected_existing_survives() {
        let existing_peer_id = Ipv4Addr::new(10, 0, 0, 2);
        let mismatched_candidate_id = Ipv4Addr::new(10, 0, 0, 9);
        let (mut handle, mut existing_peer) = spawn_to_open_confirm(existing_peer_id).await;

        let (incoming, mut candidate_peer) = candidate_pair().await;
        handle
            .incoming_sender()
            .send(SessionCommand::IncomingConnection(incoming))
            .await
            .unwrap();

        let mut candidate_open = peer_open();
        if let BgpMessage::Open(ref mut o) = candidate_open {
            o.bgp_id = mismatched_candidate_id;
        }
        candidate_peer.send(candidate_open).await.unwrap();

        // The existing connection must survive completely undisturbed.
        existing_peer.send(BgpMessage::Keepalive).await.unwrap();
        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for Established")
            .expect("session channel closed");
        assert!(
            matches!(event, SessionEvent::Established(_)),
            "a candidate with a mismatched BGP Identifier must never influence \
             the existing connection, got {event:?}"
        );

        // The mismatched-identity candidate must be rejected. It had our
        // OPEN; it was not in a collision, so RFC 4486 §4's "Connection
        // Rejected" applies, not "Connection Collision Resolution".
        expect_our_open_on_candidate(&mut candidate_peer).await;
        expect_candidate_closed_with(
            &mut candidate_peer,
            NotificationError::Cease(CeaseError::ConnectionRejected),
        )
        .await;
    }

    /// Codex's review of this PR's first version found a second gap: RFC
    /// 4271 §6.8 defines a collision only for a *reversed-direction* pair
    /// (our own outbound dial versus an inbound candidate). Two connections
    /// accepted in the *same* direction — here, a second inbound connection
    /// arriving while an earlier *inbound* connection is still
    /// mid-handshake — must not be treated as a collision, even when their
    /// BGP Identifiers match and would otherwise trigger the tiebreak in
    /// the candidate's favor.
    #[tokio::test]
    async fn test_collision_candidate_rejected_when_existing_connection_is_also_inbound() {
        // Point the session at a port nothing is listening on so the
        // outbound dial is refused and the FSM lands in Active (mirrors the
        // technique `crates/ironbgp-session/tests/transport.rs`'s
        // `test_incoming_connection_in_active_accepted` uses).
        let refused_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let refused_addr = refused_listener.local_addr().unwrap();
        drop(refused_listener);

        let mut config = test_config();
        config.peer_addr = refused_addr;
        let (mut handle, _validated, mut states) = spawn_observing_candidates_and_states(config);
        handle.start().await;
        wait_for_fsm_state(&mut states, crate::fsm::State::Active).await;

        // First inbound connection: accepted directly (Active state — no
        // existing connection to protect). This is genuinely inbound.
        let existing_peer_id = Ipv4Addr::new(10, 0, 0, 2);
        let (first_incoming, mut existing_peer) = candidate_pair().await;
        handle
            .incoming_sender()
            .send(SessionCommand::IncomingConnection(first_incoming))
            .await
            .unwrap();

        // Immediate-accept path is unchanged: the session sends its OPEN first.
        let sent_open = tokio::time::timeout(Duration::from_secs(1), existing_peer.recv())
            .await
            .expect("timed out waiting for OPEN")
            .expect("closed before OPEN")
            .expect("decode error");
        assert!(matches!(sent_open, BgpMessage::Open(_)));

        let mut open = peer_open();
        if let BgpMessage::Open(ref mut o) = open {
            o.bgp_id = existing_peer_id;
        }
        existing_peer.send(open).await.unwrap();

        let ka = tokio::time::timeout(Duration::from_secs(1), existing_peer.recv())
            .await
            .expect("timed out waiting for KEEPALIVE")
            .expect("closed before KEEPALIVE")
            .expect("decode error");
        assert!(matches!(ka, BgpMessage::Keepalive));
        // Withhold our own KEEPALIVE — session stays in OpenConfirm.

        // Second inbound connection: a genuine same-direction extra
        // connection, with a MATCHING BGP ID chosen so the naive tiebreak
        // (ignoring direction) would say "adopt" (local 10.0.0.1 < 10.0.0.2).
        let (second_incoming, mut candidate_peer) = candidate_pair().await;
        handle
            .incoming_sender()
            .send(SessionCommand::IncomingConnection(second_incoming))
            .await
            .unwrap();
        let mut candidate_open = peer_open();
        if let BgpMessage::Open(ref mut o) = candidate_open {
            o.bgp_id = existing_peer_id;
        }
        candidate_peer.send(candidate_open).await.unwrap();

        // The first (existing, inbound) connection must survive completely
        // undisturbed.
        existing_peer.send(BgpMessage::Keepalive).await.unwrap();
        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for Established")
            .expect("session channel closed");
        assert!(
            matches!(event, SessionEvent::Established(_)),
            "a second inbound connection must never collide with an existing \
             inbound connection (not a reversed pair per RFC 4271 §6.8), got {event:?}"
        );

        // The second (same-direction) connection must be rejected: it had
        // our OPEN, and is not a collision, so Cease / Connection Rejected
        // (RFC 4486 §4).
        expect_our_open_on_candidate(&mut candidate_peer).await;
        expect_candidate_closed_with(
            &mut candidate_peer,
            NotificationError::Cease(CeaseError::ConnectionRejected),
        )
        .await;
    }

    /// Pure, socket-free unit test of `ConnectionIdentity::is_reversed_pair_with`
    /// covering all three cases Codex's second review flagged: a genuine
    /// collision (matching endpoints, opposite direction) must pass; two
    /// connections in the *same* direction (a second inbound arriving while
    /// an existing inbound connection is still mid-handshake) must fail
    /// even though their endpoints match; and Codex's specific multihomed
    /// counter-example — outbound dialed from local address A, an unrelated
    /// inbound connection landing on a *different* local address C — must
    /// fail even though direction is opposite, since the endpoints
    /// themselves don't actually reverse.
    #[test]
    fn test_connection_identity_reversed_pair() {
        let addr_a: IpAddr = "10.0.0.1".parse().unwrap();
        let addr_c: IpAddr = "10.0.0.3".parse().unwrap();
        let peer: IpAddr = "192.0.2.1".parse().unwrap();

        // Genuine collision: existing dialed out from A to peer; candidate
        // is peer dialing in, landing on that same local address A.
        let existing = ConnectionIdentity {
            local: addr_a,
            peer,
            origin: ConnectionOrigin::Outbound,
        };
        let candidate = ConnectionIdentity {
            local: addr_a,
            peer,
            origin: ConnectionOrigin::Inbound,
        };
        assert!(
            existing.is_reversed_pair_with(candidate),
            "matching endpoints with opposite direction must be a genuine \
             reversed pair"
        );

        // Same direction, matching endpoints: not a collision under RFC
        // 4271 §6.8's definition — no connection we dialed is involved.
        let existing_inbound = ConnectionIdentity {
            origin: ConnectionOrigin::Inbound,
            ..existing
        };
        assert!(
            !existing_inbound.is_reversed_pair_with(candidate),
            "two inbound connections from the same peer must not be treated \
             as a reversed pair, even with identical endpoints"
        );

        // Multihomed: outbound dialed from A, but the "candidate" landed on
        // a different local address C — opposite direction, but not
        // actually a reversed pair.
        let candidate_wrong_local = ConnectionIdentity {
            local: addr_c,
            ..candidate
        };
        assert!(
            !existing.is_reversed_pair_with(candidate_wrong_local),
            "opposite direction alone is not sufficient — endpoints must \
             also actually reverse (Codex's multihomed counter-example)"
        );
    }

    /// RFC 4271 §6.8 applies to a connection "whose BGP Identifier equals the
    /// one in the OPEN message". The second connection has the peer's OPEN
    /// first, with identifier 10.0.0.9, and goes on to `OpenConfirm` (§8.2.2
    /// `OpenSent`, Event 19). The first one's OPEN then says 10.0.0.2: no
    /// collision, so the identifiers are not compared and the connection that
    /// is ahead is not disturbed. The other is refused with Cease /
    /// Connection Rejected (RFC 4486 §4), not Connection Collision
    /// Resolution.
    #[tokio::test]
    async fn test_first_connection_with_another_id_is_rejected_once_the_second_is_ahead() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = test_config();
        config.peer_addr = listener.local_addr().unwrap();
        let mut handle = spawn(config);
        handle.start().await;

        let (stream, _) = listener.accept().await.unwrap();
        let mut first_peer = FramedBgpTransport::from_stream(stream);
        expect_our_open_on_candidate(&mut first_peer).await;

        let (incoming, mut second_peer) = candidate_pair().await;
        handle
            .incoming_sender()
            .send(SessionCommand::IncomingConnection(incoming))
            .await
            .unwrap();
        expect_our_open_on_candidate(&mut second_peer).await;
        let mut other_id = peer_open();
        if let BgpMessage::Open(ref mut o) = other_id {
            o.bgp_id = Ipv4Addr::new(10, 0, 0, 9);
        }
        second_peer.send(other_id).await.unwrap();
        let ka = tokio::time::timeout(Duration::from_secs(1), second_peer.recv())
            .await
            .expect("timed out waiting for KEEPALIVE")
            .expect("closed before KEEPALIVE")
            .expect("decode error");
        assert!(matches!(ka, BgpMessage::Keepalive), "{ka:?}");

        first_peer.send(peer_open()).await.unwrap();
        expect_candidate_closed_with(
            &mut first_peer,
            NotificationError::Cease(CeaseError::ConnectionRejected),
        )
        .await;

        second_peer.send(BgpMessage::Keepalive).await.unwrap();
        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for Established")
            .expect("session channel closed");
        assert!(
            matches!(event, SessionEvent::Established(ref info)
                if info.peer_bgp_id == Ipv4Addr::new(10, 0, 0, 9)),
            "{event:?}"
        );
    }

    /// Which comes first for the session (#197): the staged candidate's OPEN,
    /// or the failure of the primary connection it was staged against.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum PrimaryFails {
        AfterCandidateOpen,
        BeforeCandidateOpen,
    }

    /// Waits for the session to report `target` (`Session::test_fsm_states`).
    async fn wait_for_fsm_state(
        states: &mut mpsc::UnboundedReceiver<crate::fsm::State>,
        target: crate::fsm::State,
    ) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(state) = states.recv().await {
                if state == target {
                    return;
                }
            }
            panic!("session gone before reaching {target:?}");
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for the session to reach {target:?}"));
    }

    /// A collision candidate is staged while the primary (our outbound
    /// dial) is `OpenSent`, and the primary's peer then closes it. `order`
    /// fixes, by observation rather than by timing, which of the two the
    /// session handles first:
    ///
    /// - `AfterCandidateOpen`: the candidate's OPEN is validated while the
    ///   primary is still `OpenSent` (the validation hook reports the state),
    ///   and only then is the primary closed. The session has gone on over
    ///   the candidate by then (#791), and does not change state for it.
    /// - `BeforeCandidateOpen`: the primary is closed and the session reports
    ///   `Active` (RFC 4271 §8.2.2, `OpenSent`, Event 18: "changes its state to
    ///   Active") before the candidate's OPEN is sent.
    ///
    /// Returns once the candidate's OPEN is on its way and the primary is
    /// closed. The candidate peer has already read our OPEN.
    /// Nothing here waits for a fixed time; each timeout only bounds a wait
    /// for something the test then asserts happened.
    async fn stage_candidate_and_fail_primary(
        order: PrimaryFails,
    ) -> (
        SpawnedSessionHandle,
        FramedBgpTransport,
        mpsc::UnboundedReceiver<crate::fsm::State>,
    ) {
        use crate::fsm::State;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = test_config();
        config.peer_addr = listener.local_addr().unwrap();
        let (handle, mut validated, mut states) = spawn_observing_candidates_and_states(config);
        handle.start().await;

        let (stream, _) = listener.accept().await.unwrap();
        let mut existing_peer = FramedBgpTransport::from_stream(stream);
        let sent_open = tokio::time::timeout(Duration::from_secs(1), existing_peer.recv())
            .await
            .expect("timed out waiting for OPEN")
            .expect("closed before OPEN")
            .expect("decode error");
        assert!(matches!(sent_open, BgpMessage::Open(_)));
        wait_for_fsm_state(&mut states, State::OpenSent).await;

        let (incoming, mut candidate_peer) = candidate_pair().await;
        handle
            .incoming_sender()
            .send(SessionCommand::IncomingConnection(incoming))
            .await
            .unwrap();
        // Staged: it gets our OPEN before anything is read from it.
        expect_our_open_on_candidate(&mut candidate_peer).await;

        let mut candidate_open = peer_open();
        if let BgpMessage::Open(ref mut o) = candidate_open {
            o.bgp_id = Ipv4Addr::new(10, 0, 0, 9);
        }

        match order {
            PrimaryFails::AfterCandidateOpen => {
                candidate_peer.send(candidate_open).await.unwrap();
                let state = tokio::time::timeout(Duration::from_secs(5), validated.recv())
                    .await
                    .expect("timed out waiting for the candidate's OPEN to be validated")
                    .expect("session gone");
                assert_eq!(
                    state,
                    State::OpenSent,
                    "the candidate's OPEN must be validated while the primary is alive"
                );
                drop(existing_peer);
            }
            PrimaryFails::BeforeCandidateOpen => {
                drop(existing_peer);
                wait_for_fsm_state(&mut states, State::Active).await;
                assert!(
                    validated.try_recv().is_err(),
                    "no candidate OPEN was sent, so none can have been validated"
                );
                candidate_peer.send(candidate_open).await.unwrap();
            }
        }
        (handle, candidate_peer, validated)
    }

    /// RFC 4271 §8.2.2, `OpenSent`: "If a `TcpConnectionFails` event (Event 18)
    /// is received, the local system: [...] continues to listen for a
    /// connection that may be initiated by the remote BGP peer, and changes
    /// its state to Active." §6.8: "a connection collision cannot be
    /// detected with connections that are in Idle, Connect, or Active
    /// states." RFC 6286 §2.3 amends only the tie-break between identical
    /// BGP Identifiers.
    ///
    /// So once the primary has failed, the staged candidate is the
    /// connection Active accepts. If its OPEN came first, it was answered
    /// then (§8.2.2 `OpenSent`, Event 19), and the primary's failure is no
    /// event of its machine (§8.2.1.2). Either way (#197) it already has our
    /// OPEN, so its OPEN draws a KEEPALIVE (no second OPEN) and the session
    /// reaches Established over it.
    async fn expect_candidate_adopted(order: PrimaryFails) {
        let (mut handle, mut candidate_peer, mut validated) =
            stage_candidate_and_fail_primary(order).await;

        let ka = tokio::time::timeout(Duration::from_secs(1), candidate_peer.recv())
            .await
            .expect("timed out waiting for KEEPALIVE on the adopted candidate")
            .expect("candidate closed before KEEPALIVE")
            .expect("decode error");
        assert!(
            matches!(ka, BgpMessage::Keepalive),
            "{order:?}: the adopted candidate gets a KEEPALIVE, and no second OPEN, got {ka:?}"
        );
        if order == PrimaryFails::BeforeCandidateOpen {
            assert_eq!(
                validated.try_recv().ok(),
                Some(crate::fsm::State::Active),
                "the candidate's OPEN was validated with the primary already gone"
            );
        }
        candidate_peer.send(BgpMessage::Keepalive).await.unwrap();

        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for Established")
            .expect("session channel closed");
        assert!(
            matches!(event, SessionEvent::Established(_)),
            "{order:?}: expected Established over the candidate, got {event:?}"
        );
    }

    /// The candidate's OPEN is validated while the primary is `OpenSent`; the
    /// primary then fails. See [`expect_candidate_adopted`].
    #[tokio::test]
    async fn test_collision_candidate_ahead_of_its_primary_survives_the_primarys_failure() {
        expect_candidate_adopted(PrimaryFails::AfterCandidateOpen).await;
    }

    /// The primary fails, and the session is in Active, before the staged
    /// candidate's OPEN arrives (#197). See [`expect_candidate_adopted`].
    #[tokio::test]
    async fn test_collision_candidate_whose_primary_died_before_its_open_is_adopted() {
        expect_candidate_adopted(PrimaryFails::BeforeCandidateOpen).await;
    }

    /// Negative controls for the two tests above: with a defect switched on,
    /// the candidate is closed with Cease / Connection Rejected instead of
    /// adopted, which `expect_candidate_adopted`'s KEEPALIVE check would
    /// report as a failure.
    async fn expect_candidate_rejected_under(mutant: Mutant, order: PrimaryFails) {
        let _on = activate(mutant);
        let (_handle, mut candidate_peer, _validated) =
            stage_candidate_and_fail_primary(order).await;
        expect_candidate_closed_with(
            &mut candidate_peer,
            NotificationError::Cease(CeaseError::ConnectionRejected),
        )
        .await;
    }

    /// The defect #197 reported, the check before #365: with the primary
    /// gone, the candidate must still pair with its identity. Only the
    /// failure-first order reaches that check with the primary gone.
    #[tokio::test]
    async fn test_negative_control_failure_first_rejected_when_failed_primary_still_paired() {
        expect_candidate_rejected_under(
            Mutant::CandidatePairedWithFailedPrimary,
            PrimaryFails::BeforeCandidateOpen,
        )
        .await;
    }

    /// The check fails too when the candidate is not adopted. The OPEN-first
    /// order adopts nothing; its control is
    /// `second_connection::negative_control_a_waiting_second_connection_is_seen`.
    #[tokio::test]
    async fn test_negative_control_failure_first_rejected_when_not_adopted() {
        expect_candidate_rejected_under(
            Mutant::CandidateNotAdoptedAfterPrimaryFails,
            PrimaryFails::BeforeCandidateOpen,
        )
        .await;
    }

    /// The operator stops the session while it has two connections: the second
    /// in `OpenConfirm`, the first still in `OpenSent`. RFC 4271 §8.2.2,
    /// `OpenSent` and `OpenConfirm`, Event 2: each "sends the NOTIFICATION
    /// with a Cease" and "drops the TCP connection". `State::Idle` alone does
    /// not say why the session is there, so `run()` evicts the candidate as
    /// it processes the stop: the first connection, whose OPEN could still
    /// come, must not reopen a session the operator closed.
    #[tokio::test]
    async fn test_both_connections_are_closed_on_manual_stop() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = test_config();
        config.peer_addr = listener.local_addr().unwrap();
        let mut handle = spawn(config);
        handle.start().await;

        let (stream, _) = listener.accept().await.unwrap();
        let mut first_peer = FramedBgpTransport::from_stream(stream);
        expect_our_open_on_candidate(&mut first_peer).await;

        let (incoming, mut second_peer) = candidate_pair().await;
        handle
            .incoming_sender()
            .send(SessionCommand::IncomingConnection(incoming))
            .await
            .unwrap();
        expect_our_open_on_candidate(&mut second_peer).await;
        second_peer.send(peer_open()).await.unwrap();
        let ka = tokio::time::timeout(Duration::from_secs(1), second_peer.recv())
            .await
            .expect("timed out waiting for KEEPALIVE");
        assert!(matches!(ka, Some(Ok(BgpMessage::Keepalive))), "{ka:?}");

        handle.stop().await;
        for peer in [&mut first_peer, &mut second_peer] {
            expect_candidate_closed_with(
                peer,
                NotificationError::Cease(CeaseError::AdministrativeShutdown),
            )
            .await;
        }

        let no_event = tokio::time::timeout(Duration::from_millis(200), handle.next_event()).await;
        assert!(
            no_event.is_err(),
            "no session was established, and none may be after the stop: {no_event:?}"
        );
    }

    /// [Codex round 4] Companion to the `ManualStop` eviction test above:
    /// `NotificationToSend` (an operator stop with a NOTIFICATION, such as
    /// peer removal with an RFC 9003 shutdown message) is the *other*
    /// no-automatic-reconnect FSM input that lands in `Idle`.
    /// A GR-purpose candidate staged while Established, still pending when
    /// `NotificationToSend` fires, must be evicted exactly like the
    /// `ManualStop` case: `State::Idle` alone can't distinguish "the daemon
    /// deliberately tore this session down" from "the primary connection
    /// failed," and adopting the candidate here would recreate the session
    /// the daemon just removed. Pre-fix, this candidate would have survived
    /// (only `ManualStop` was covered) and been adopted once its OPEN
    /// arrived, since `Idle` alone said "nothing left to protect."
    ///
    /// The candidate never sends anything here. Writing to it after the
    /// teardown would draw a TCP reset (RFC 9293 §3.6.1, SHLD-3) that races
    /// the read of the session's FIN, making the result `None` or
    /// `ConnectionReset` by chance.
    #[tokio::test]
    async fn test_collision_candidate_pending_closed_on_notification_to_send() {
        let peer_bgp_id = Ipv4Addr::new(10, 0, 0, 2);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = test_config();
        config.peer_addr = listener.local_addr().unwrap();
        let mut handle = spawn(config);
        handle.start().await;

        let (stream, _) = listener.accept().await.unwrap();
        let mut existing_peer = FramedBgpTransport::from_stream(stream);
        establish_with_gr(peer_bgp_id, &mut existing_peer, &mut handle).await;

        // A GR-purpose candidate is staged, but held back before it ever
        // sends its OPEN. It shares a channel with the teardown below, so
        // the session is certain to stage it first.
        let (incoming, mut candidate_peer) = candidate_pair().await;
        handle
            .incoming_sender()
            .send(SessionCommand::IncomingConnection(incoming))
            .await
            .unwrap();

        // The daemon issues a locally initiated administrative teardown
        // (e.g. RFC 9003 peer removal) while the candidate is still
        // pending.
        handle
            .incoming_sender()
            .send(SessionCommand::Notification(NotificationMessage {
                error: NotificationError::Cease(CeaseError::PeerDeconfigured),
                data: vec![],
            }))
            .await
            .unwrap();

        // The primary receives the requested NOTIFICATION.
        let notif = tokio::time::timeout(Duration::from_secs(1), existing_peer.recv())
            .await
            .expect("timed out waiting for the Cease NOTIFICATION")
            .expect("closed before NOTIFICATION")
            .expect("decode error");
        assert!(
            matches!(
                notif,
                BgpMessage::Notification(NotificationMessage {
                    error: NotificationError::Cease(CeaseError::PeerDeconfigured),
                    ..
                })
            ),
            "expected Cease/PeerDeconfigured on NotificationToSend, got {notif:?}"
        );

        // The primary itself was genuinely Established, so this teardown
        // legitimately emits Terminated(OperatorStop) — expected, not a
        // symptom of the bug. Drain it before checking for anything further.
        let terminated_event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for Terminated event")
            .expect("session channel closed");
        assert!(
            matches!(
                terminated_event,
                SessionEvent::Terminated(TerminationReason::OperatorStop(_))
            ),
            "expected Terminated(OperatorStop) for the deliberate teardown, \
             got {terminated_event:?}"
        );

        // The teardown alone must close the candidate: left staged, it would
        // stay open for `COLLISION_CANDIDATE_OPEN_TIMEOUT` waiting to send
        // its OPEN, and be adopted when it did.
        let closed = tokio::time::timeout(Duration::from_secs(1), candidate_peer.recv())
            .await
            .expect("timed out waiting for the pending candidate to close");
        assert!(
            closed.is_none(),
            "a pending collision candidate must be closed, not adopted, \
             when the daemon issues a locally initiated NotificationToSend \
             teardown, got {closed:?}"
        );

        // No new session was created: nothing further should ever come
        // through the session's event channel.
        let no_event = tokio::time::timeout(Duration::from_millis(200), handle.next_event()).await;
        assert!(
            no_event.is_err(),
            "no further session event should fire once NotificationToSend \
             tore the session down and the pending candidate was \
             discarded, got {no_event:?}"
        );
    }

    /// Codex's review of this PR's first version found a third gap: the
    /// candidate's OPEN must pass the same validation any OPEN would (RFC
    /// 4271 §6.2 — version, BGP Identifier, peer AS, hold time; RFC 5492
    /// §3 required capabilities; RFC 9234 §5.1 Role compatibility) *before*
    /// the existing connection is torn down — not just the BGP-Identifier
    /// match/tiebreak. A same-identity candidate with an invalid field
    /// (here: a peer AS that doesn't match the configured `peer_as`) must
    /// be rejected without ever disturbing the existing connection.
    #[tokio::test]
    async fn test_collision_candidate_with_invalid_open_rejected_existing_survives() {
        let existing_peer_id = Ipv4Addr::new(10, 0, 0, 2);
        let (mut handle, mut existing_peer) = spawn_to_open_confirm(existing_peer_id).await;

        let (incoming, mut candidate_peer) = candidate_pair().await;
        handle
            .incoming_sender()
            .send(SessionCommand::IncomingConnection(incoming))
            .await
            .unwrap();

        // Same BGP ID as the existing connection's known peer (so identity
        // matching and the tiebreak alone would say "adopt"), but a peer AS
        // that doesn't match test_config()'s configured peer_as (65002) —
        // this must fail Fsm::validate_open's RFC 4271 §6.2 check.
        let mut invalid_open = peer_open();
        if let BgpMessage::Open(ref mut o) = invalid_open {
            o.bgp_id = existing_peer_id;
            o.my_as = 23456; // AS_TRANS placeholder; real ASN carried below.
            o.capabilities = vec![Capability::FourByteAsn(99999)];
        }
        candidate_peer.send(invalid_open).await.unwrap();

        expect_our_open_on_candidate(&mut candidate_peer).await;
        // The candidate must receive a NOTIFICATION citing the actual
        // validation failure, then close — not silently dropped, and
        // critically, sent on the *candidate's* connection, never the
        // existing one.
        let notification = tokio::time::timeout(Duration::from_secs(1), candidate_peer.recv())
            .await
            .expect("timed out waiting for the validation-failure NOTIFICATION")
            .expect("candidate closed before the NOTIFICATION")
            .expect("decode error");
        assert!(
            matches!(
                notification,
                BgpMessage::Notification(NotificationMessage {
                    error: NotificationError::OpenMessage(OpenMsgError::BadPeerAs),
                    ..
                })
            ),
            "expected OPEN Message Error/Bad Peer AS NOTIFICATION, got {notification:?}"
        );

        // The existing connection must be completely undisturbed — proof
        // that the identity/tiebreak match alone did *not* trigger teardown.
        existing_peer.send(BgpMessage::Keepalive).await.unwrap();
        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for Established")
            .expect("session channel closed");
        assert!(
            matches!(event, SessionEvent::Established(_)),
            "a same-identity candidate with an invalid OPEN must never tear \
             down the existing connection, got {event:?}"
        );
    }

    /// The candidate-staging deadline mechanism actually fires and drops a
    /// candidate that never sends anything, without disturbing the existing
    /// connection. Uses `spawn_with_collision_timeout` to shorten the
    /// deadline for a fast, real (unpaused) wall-clock wait rather than
    /// `tokio::time::pause` + `advance` — that combination, used elsewhere
    /// in this module for purely mock/channel-based tests (e.g.
    /// `test_no_pending_transport_on_retry_sets_tcp_failed_input`), races
    /// tokio's paused-clock auto-advance-when-idle against this module's
    /// real-TCP collision tests badly enough to deadlock outright, not just
    /// flake — confirmed while developing this test.
    #[tokio::test]
    async fn test_collision_candidate_times_out_if_it_never_sends_open() {
        // Uses a short, real (unpaused) deadline via
        // `spawn_with_collision_timeout` rather than `tokio::time::pause` +
        // `advance`: combining paused time with this module's real-TCP
        // collision tests raced tokio's auto-advance-when-idle behavior
        // against genuine socket I/O badly enough to deadlock outright (not
        // just flake) while developing this test. A short real timeout
        // sidesteps the interaction entirely.
        let short_timeout = Duration::from_millis(200);
        let existing_peer_id = Ipv4Addr::new(10, 0, 0, 2);
        let (mut handle, mut existing_peer) =
            spawn_to_open_confirm_with_timeout(existing_peer_id, short_timeout).await;

        // Keep the candidate peer side alive but never write anything to it.
        let (incoming, mut silent_candidate_peer) = candidate_pair().await;
        handle
            .incoming_sender()
            .send(SessionCommand::IncomingConnection(incoming))
            .await
            .unwrap();

        // The candidate had our OPEN; when the (real) deadline elapses it
        // is closed as an OpenSent connection whose HoldTimer expired: RFC
        // 4271 §8.2.2 OpenSent, Event 10, "sends a NOTIFICATION message with
        // the error code Hold Timer Expired".
        expect_our_open_on_candidate(&mut silent_candidate_peer).await;
        let msg = tokio::time::timeout(short_timeout * 10, silent_candidate_peer.recv())
            .await
            .expect("timed out waiting for the candidate to be dropped on deadline")
            .expect("candidate closed before its NOTIFICATION")
            .expect("decode error");
        assert!(
            matches!(
                msg,
                BgpMessage::Notification(NotificationMessage {
                    error: NotificationError::HoldTimerExpired,
                    ..
                })
            ),
            "candidate must get Hold Timer Expired once its OPEN-wait deadline elapses, got {msg:?}"
        );
        let closed = tokio::time::timeout(Duration::from_secs(1), silent_candidate_peer.recv())
            .await
            .expect("timed out waiting for the candidate to close");
        assert!(
            closed.is_none(),
            "candidate must be closed once its OPEN-wait deadline elapses, got {closed:?}"
        );

        // The existing connection must be unaffected by the timed-out candidate.
        existing_peer.send(BgpMessage::Keepalive).await.unwrap();
        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for Established")
            .expect("session channel closed");
        assert!(
            matches!(event, SessionEvent::Established(_)),
            "a timed-out candidate must not disturb the existing connection, got {event:?}"
        );
    }

    /// RFC 4724 §4.2: "the previous TCP session MUST be closed, and the new
    /// one retained... Since the previous connection is considered to be
    /// terminated, no NOTIFICATION message should be sent -- the previous
    /// TCP session is simply closed."
    ///
    /// Establishes a session where the peer advertised Graceful Restart,
    /// then injects a second incoming connection — with the SAME BGP
    /// Identifier as the Established peer — while the FSM still thinks it's
    /// Established (simulating an undetected TCP failure). The old
    /// connection must close with no NOTIFICATION, a `Terminated(Unclean)`
    /// event must fire, and — unlike the pre-fix mock-based version of this
    /// test — the candidate must actually complete a fresh handshake and
    /// reach `Established` again, proven end to end over real sockets.
    #[tokio::test]
    async fn test_incoming_connection_while_established_with_gr_matching_id_closes_old_no_notification()
     {
        let peer_bgp_id = Ipv4Addr::new(10, 0, 0, 2);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = test_config();
        config.peer_addr = listener.local_addr().unwrap();
        let mut handle = spawn(config);
        handle.start().await;

        let (stream, _) = listener.accept().await.unwrap();
        let mut existing_peer = FramedBgpTransport::from_stream(stream);

        let _sent_open = tokio::time::timeout(Duration::from_secs(1), existing_peer.recv())
            .await
            .expect("timed out waiting for OPEN")
            .expect("closed before OPEN")
            .expect("decode error");

        let mut gr_open = peer_open();
        if let BgpMessage::Open(ref mut open) = gr_open {
            open.bgp_id = peer_bgp_id;
            open.capabilities.push(gr_listing_ipv4());
        }
        existing_peer.send(gr_open).await.unwrap();

        let _ka = tokio::time::timeout(Duration::from_secs(1), existing_peer.recv())
            .await
            .expect("timed out waiting for KEEPALIVE")
            .expect("closed before KEEPALIVE")
            .expect("decode error");
        existing_peer.send(BgpMessage::Keepalive).await.unwrap();

        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for initial Established")
            .expect("session channel closed before Established");
        assert!(matches!(event, SessionEvent::Established(_)));

        // Simulate the peer's old TCP connection dying without us noticing:
        // inject a brand-new incoming connection, with the same BGP
        // Identifier, while still Established.
        let (incoming, mut candidate_peer) = candidate_pair().await;
        handle
            .incoming_sender()
            .send(SessionCommand::IncomingConnection(incoming))
            .await
            .unwrap();
        let mut candidate_open = peer_open();
        if let BgpMessage::Open(ref mut o) = candidate_open {
            o.bgp_id = peer_bgp_id;
            o.capabilities.push(gr_listing_ipv4());
        }
        candidate_peer.send(candidate_open).await.unwrap();

        // The old connection must be torn down with NO NOTIFICATION — just
        // the socket closing (RFC 4724 §4.2, distinct from RFC 4271 §6.8's
        // default Cease-NOTIFICATION collision behavior).
        let closed = tokio::time::timeout(Duration::from_secs(1), existing_peer.recv())
            .await
            .expect("timed out waiting for the old connection to close");
        assert!(
            closed.is_none(),
            "RFC 4724 §4.2 requires the old connection to simply close with \
             no NOTIFICATION, got {closed:?}"
        );

        let terminated_event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for Terminated event")
            .expect("session channel closed");
        assert!(
            matches!(
                terminated_event,
                SessionEvent::Terminated(TerminationReason::Unclean)
            ),
            "expected Terminated(Unclean) for the presumed-dead old connection, \
             got {terminated_event:?}"
        );

        // The candidate must complete a fresh handshake and reach
        // Established again, proving real end-to-end adoption.
        let sent_open = tokio::time::timeout(Duration::from_secs(1), candidate_peer.recv())
            .await
            .expect("timed out waiting for OPEN on the adopted connection")
            .expect("adopted connection closed before OPEN")
            .expect("decode error");
        assert!(matches!(sent_open, BgpMessage::Open(_)));
        let ka = tokio::time::timeout(Duration::from_secs(1), candidate_peer.recv())
            .await
            .expect("timed out waiting for KEEPALIVE on the adopted connection")
            .expect("adopted connection closed before KEEPALIVE")
            .expect("decode error");
        assert!(matches!(ka, BgpMessage::Keepalive));
        candidate_peer.send(BgpMessage::Keepalive).await.unwrap();

        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for re-Established")
            .expect("session channel closed");
        assert!(
            matches!(event, SessionEvent::Established(_)),
            "expected Established over the adopted GR-reconnect connection, got {event:?}"
        );
    }

    /// [Codex round 3] A candidate staged while the primary is `OpenConfirm`
    /// is an RFC 4271 §6.8 collision candidate. If the primary goes on to
    /// negotiate Graceful Restart and reach `Established` *before* the
    /// candidate's own OPEN arrives, the candidate must keep its original
    /// §6.8 meaning: it must NOT be reinterpreted as an RFC 4724 §4.2 GR
    /// reconnect and allowed to displace the now-healthy, just-established
    /// primary just because GR happened to be negotiated in the meantime.
    /// See `CollisionPurpose`. Pre-fix, `try_resolve_pending_candidate`
    /// re-derived "is this a GR candidate" from `self.fsm.state()` /
    /// `peer_has_graceful_restart()` at resolution time rather than from
    /// what the candidate was actually staged as, so this exact sequence
    /// would have torn down the primary and adopted the candidate instead.
    #[tokio::test]
    async fn test_collision_candidate_staged_before_established_gr_does_not_displace_primary() {
        let peer_bgp_id = Ipv4Addr::new(10, 0, 0, 2);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = test_config();
        config.peer_addr = listener.local_addr().unwrap();
        let mut handle = spawn(config);
        handle.start().await;

        let (stream, _) = listener.accept().await.unwrap();
        let mut existing_peer = FramedBgpTransport::from_stream(stream);

        let _sent_open = tokio::time::timeout(Duration::from_secs(1), existing_peer.recv())
            .await
            .expect("timed out waiting for OPEN")
            .expect("closed before OPEN")
            .expect("decode error");

        // Peer's OPEN advertises GracefulRestart and moves the primary from
        // OpenSent to OpenConfirm — withhold KEEPALIVE so it doesn't reach
        // Established yet.
        let mut gr_open = peer_open();
        if let BgpMessage::Open(ref mut open) = gr_open {
            open.bgp_id = peer_bgp_id;
            open.capabilities.push(gr_listing_ipv4());
        }
        existing_peer.send(gr_open).await.unwrap();

        let _ka = tokio::time::timeout(Duration::from_secs(1), existing_peer.recv())
            .await
            .expect("timed out waiting for KEEPALIVE")
            .expect("closed before KEEPALIVE")
            .expect("decode error");

        // The candidate is staged NOW, while the primary is still
        // OpenConfirm — this must be recorded as a Collision-purpose
        // candidate (see `CollisionPurpose`), not re-derived later.
        let (incoming, mut candidate_peer) = candidate_pair().await;
        handle
            .incoming_sender()
            .send(SessionCommand::IncomingConnection(incoming))
            .await
            .unwrap();

        for _ in 0..20 {
            tokio::task::yield_now().await;
        }

        // Now the primary completes its own handshake — Established, with
        // GR negotiated. The candidate is still pending (hasn't sent its
        // OPEN yet).
        existing_peer.send(BgpMessage::Keepalive).await.unwrap();
        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for Established")
            .expect("session channel closed");
        assert!(matches!(event, SessionEvent::Established(_)));

        // Only now does the candidate send its OPEN — same BGP Identifier
        // as the primary's peer, and advertising GR too: exactly what a
        // genuine GR reconnect would look like. If the bug were still
        // present, this would be misread as a GR reconnect and displace
        // the primary.
        let mut candidate_open = peer_open();
        if let BgpMessage::Open(ref mut o) = candidate_open {
            o.bgp_id = peer_bgp_id;
            o.capabilities.push(gr_listing_ipv4());
        }
        candidate_peer.send(candidate_open).await.unwrap();

        for _ in 0..20 {
            tokio::task::yield_now().await;
        }

        // The candidate must be rejected, not adopted as a GR reconnect:
        // §6.8, "a connection collision with an existing BGP connection that
        // is in the Established state causes closing of the newly created
        // connection". It was staged in OpenConfirm and had our OPEN, so it
        // is closed with Cease / Connection Collision Resolution.
        expect_our_open_on_candidate(&mut candidate_peer).await;
        expect_candidate_closed_with(
            &mut candidate_peer,
            NotificationError::Cease(CeaseError::ConnectionCollisionResolution),
        )
        .await;

        // And the primary must be completely undisturbed — no further
        // event of any kind (in particular, no second Established/
        // Terminated pair from a spurious teardown-and-reconnect).
        let no_event = tokio::time::timeout(Duration::from_millis(200), handle.next_event()).await;
        assert!(
            no_event.is_err(),
            "the primary must survive undisturbed once Established; a \
             Collision-purpose candidate staged before GR was negotiated \
             must never be treated as a GR reconnect, got {no_event:?}"
        );
    }

    /// The same identity-validation gap as
    /// `test_collision_candidate_mismatched_bgp_id_rejected_existing_survives`,
    /// but for the RFC 4724 §4.2 Established/GR override — which, pre-fix,
    /// had NO identity check at all (it unconditionally adopted any second
    /// incoming connection while Established with GR negotiated). A
    /// candidate with a BGP Identifier that doesn't match the live,
    /// Established peer's must not be allowed to displace it.
    #[tokio::test]
    async fn test_incoming_connection_while_established_with_gr_mismatched_id_rejected() {
        let peer_bgp_id = Ipv4Addr::new(10, 0, 0, 2);
        let mismatched_candidate_id = Ipv4Addr::new(10, 0, 0, 9);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = test_config();
        config.peer_addr = listener.local_addr().unwrap();
        let mut handle = spawn(config);
        handle.start().await;

        let (stream, _) = listener.accept().await.unwrap();
        let mut existing_peer = FramedBgpTransport::from_stream(stream);

        let _sent_open = tokio::time::timeout(Duration::from_secs(1), existing_peer.recv())
            .await
            .expect("timed out waiting for OPEN")
            .expect("closed before OPEN")
            .expect("decode error");

        let mut gr_open = peer_open();
        if let BgpMessage::Open(ref mut open) = gr_open {
            open.bgp_id = peer_bgp_id;
            open.capabilities.push(gr_listing_ipv4());
        }
        existing_peer.send(gr_open).await.unwrap();

        let _ka = tokio::time::timeout(Duration::from_secs(1), existing_peer.recv())
            .await
            .expect("timed out waiting for KEEPALIVE")
            .expect("closed before KEEPALIVE")
            .expect("decode error");
        existing_peer.send(BgpMessage::Keepalive).await.unwrap();

        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for initial Established")
            .expect("session channel closed before Established");
        assert!(matches!(event, SessionEvent::Established(_)));

        // A second incoming connection arrives with a DIFFERENT BGP
        // Identifier than the live Established peer's.
        let (incoming, mut candidate_peer) = candidate_pair().await;
        handle
            .incoming_sender()
            .send(SessionCommand::IncomingConnection(incoming))
            .await
            .unwrap();
        let mut candidate_open = peer_open();
        if let BgpMessage::Open(ref mut o) = candidate_open {
            o.bgp_id = mismatched_candidate_id;
            o.capabilities.push(gr_listing_ipv4());
        }
        candidate_peer.send(candidate_open).await.unwrap();

        // The mismatched candidate must be rejected outright (socket closes).
        let closed = tokio::time::timeout(Duration::from_secs(1), candidate_peer.recv())
            .await
            .expect("timed out waiting for the mismatched candidate to close");
        assert!(
            closed.is_none(),
            "a candidate with a BGP Identifier that doesn't match the live \
             Established peer must be rejected, got {closed:?}"
        );

        // The live Established session must remain completely undisturbed:
        // no Terminated event, and it still responds to a normal KEEPALIVE.
        existing_peer.send(BgpMessage::Keepalive).await.unwrap();
        let result = tokio::time::timeout(Duration::from_millis(200), handle.next_event()).await;
        assert!(
            result.is_err(),
            "a mismatched-identity candidate must not produce any session \
             event on the live Established peer, got {result:?}"
        );
    }

    /// RFC 4271 §6.8: "a connection collision with an existing BGP
    /// connection that is in the Established state causes closing of the
    /// newly created connection". RFC 4724 §5 amends this only "if the
    /// Graceful Restart Capability with one or more AFIs/SAFIs has been
    /// received for the session"; this peer sent none. So the new
    /// connection is closed at once, before the peer has sent anything on
    /// it, rather than held to see whether it is a restart. The session is
    /// not disturbed.
    #[tokio::test]
    async fn test_incoming_connection_while_established_without_gr_closed_at_once() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = test_config();
        config.peer_addr = listener.local_addr().unwrap();
        let mut handle = spawn(config);
        handle.start().await;

        let (stream, _) = listener.accept().await.unwrap();
        let mut existing_peer = FramedBgpTransport::from_stream(stream);
        let _sent_open = tokio::time::timeout(Duration::from_secs(1), existing_peer.recv())
            .await
            .expect("timed out waiting for OPEN")
            .expect("closed before OPEN")
            .expect("decode error");
        existing_peer.send(peer_open()).await.unwrap();
        let _ka = tokio::time::timeout(Duration::from_secs(1), existing_peer.recv())
            .await
            .expect("timed out waiting for KEEPALIVE")
            .expect("closed before KEEPALIVE")
            .expect("decode error");
        existing_peer.send(BgpMessage::Keepalive).await.unwrap();
        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for Established")
            .expect("session channel closed before Established");
        assert!(matches!(event, SessionEvent::Established(_)));

        let (incoming, mut candidate_peer) = candidate_pair().await;
        handle
            .incoming_sender()
            .send(SessionCommand::IncomingConnection(incoming))
            .await
            .unwrap();
        let closed = tokio::time::timeout(Duration::from_secs(1), candidate_peer.recv())
            .await
            .expect("§6.8: the new connection must be closed at once, not held");
        assert!(
            closed.is_none(),
            "the new connection is closed with nothing sent on it, got {closed:?}"
        );

        existing_peer.send(BgpMessage::Keepalive).await.unwrap();
        let result = tokio::time::timeout(Duration::from_millis(200), handle.next_event()).await;
        assert!(
            result.is_err(),
            "the Established session must be undisturbed, got {result:?}"
        );
    }

    /// A staged RFC 4724 §4.2 candidate must not survive the caller resetting
    /// the Established session: left staged, it would be resolved against an
    /// Idle session, which ignores it and holds the connection open.
    #[tokio::test]
    async fn test_collision_candidate_pending_closed_on_automatic_stop() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = test_config();
        config.peer_addr = listener.local_addr().unwrap();
        let mut handle = spawn(config);
        handle.start().await;

        let (stream, _) = listener.accept().await.unwrap();
        let mut existing_peer = FramedBgpTransport::from_stream(stream);
        let _sent_open = existing_peer.recv().await.expect("closed before OPEN");
        let mut gr_open = peer_open();
        if let BgpMessage::Open(ref mut open) = gr_open {
            open.capabilities.push(gr_listing_ipv4());
        }
        existing_peer.send(gr_open).await.unwrap();
        let _ka = existing_peer.recv().await.expect("closed before KEEPALIVE");
        existing_peer.send(BgpMessage::Keepalive).await.unwrap();
        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for Established")
            .expect("session channel closed before Established");
        let SessionEvent::Established(info) = event else {
            panic!("expected Established, got {event:?}");
        };

        // The candidate has not sent its OPEN yet, so it stays staged.
        let (incoming, mut candidate_peer) = candidate_pair().await;
        handle
            .incoming_sender()
            .send(SessionCommand::IncomingConnection(incoming))
            .await
            .unwrap();
        handle
            .stop_sender()
            .send(SessionCommand::AutomaticStop {
                session: info.updates.expect("the session's queue").sender,
                notification: NotificationMessage {
                    error: NotificationError::Cease(CeaseError::MaximumNumberOfPrefixesReached),
                    data: vec![],
                },
            })
            .await
            .unwrap();

        let closed = tokio::time::timeout(Duration::from_secs(1), candidate_peer.recv())
            .await
            .expect("the staged candidate was left open");
        assert!(
            closed.is_none(),
            "expected the candidate to close, got {closed:?}"
        );
    }

    /// The converse: an `AutomaticStop` outside Established leaves a staged
    /// candidate alone. The stop names an Established session that has ended
    /// (`SessionCommand::AutomaticStop`), so it is ignored in `OpenConfirm`,
    /// the session carries on and the collision is still RFC 4271 §6.8's to
    /// decide: "retain only the connection initiated by the BGP speaker with
    /// the higher-valued BGP Identifier". The candidate came from the peer, 10.0.0.2 against our
    /// 10.0.0.1, so it is kept and gets our KEEPALIVE.
    ///
    /// Commands are applied in order, so a further connection sent after the
    /// stop shows that the stop was applied: it is refused because the
    /// candidate is still staged. (Had the stop closed the candidate, the
    /// further connection would have been staged and sent our OPEN.)
    #[tokio::test]
    async fn an_automatic_stop_outside_established_leaves_a_staged_candidate() {
        let (handle, mut existing_peer) = spawn_to_open_confirm_with(
            Ipv4Addr::new(10, 0, 0, 2),
            COLLISION_CANDIDATE_OPEN_TIMEOUT,
            test_config(),
        )
        .await;
        let (incoming, mut candidate_peer) = candidate_pair().await;
        handle
            .incoming_sender()
            .send(SessionCommand::IncomingConnection(incoming))
            .await
            .unwrap();
        expect_our_open_on_candidate(&mut candidate_peer).await;

        handle
            .stop_sender()
            .send(SessionCommand::AutomaticStop {
                // The queue of a session that is over.
                session: super::UpdateSender(mpsc::channel(1).0),
                notification: NotificationMessage {
                    error: NotificationError::Cease(CeaseError::OutOfResources),
                    data: vec![],
                },
            })
            .await
            .unwrap();
        let (further, mut further_peer) = candidate_pair().await;
        handle
            .incoming_sender()
            .send(SessionCommand::IncomingConnection(further))
            .await
            .unwrap();
        let refused = tokio::time::timeout(Duration::from_secs(1), further_peer.recv())
            .await
            .expect("timed out waiting for the further connection to close");
        assert!(
            refused.is_none(),
            "the further connection must be refused while the candidate is \
             staged, got {refused:?}"
        );

        candidate_peer.send(peer_open()).await.unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(1), candidate_peer.recv())
            .await
            .expect("timed out waiting for the candidate's reply")
            .expect("the candidate was closed")
            .expect("decode error");
        assert_eq!(reply, BgpMessage::Keepalive, "the candidate is kept");
        // Had the stop been applied, this connection would have had its
        // NOTIFICATION instead (§8.2.2 `OpenConfirm`, Event 8).
        let closed = tokio::time::timeout(Duration::from_secs(1), existing_peer.recv())
            .await
            .expect("timed out waiting for the losing connection's NOTIFICATION")
            .expect("closed without a NOTIFICATION")
            .expect("decode error");
        assert_eq!(
            closed,
            BgpMessage::Notification(super::cease(CeaseError::ConnectionCollisionResolution)),
            "the collision, not the stop, ended the first connection"
        );
    }

    /// `SpawnedSessionHandle::stop` sends `SessionCommand::Stop` and the session
    /// terminates, emitting `Terminated`.
    #[tokio::test]
    async fn test_spawned_handle_stop_terminates_session() {
        let (mock, mut peer) = MockTransport::pair();
        let mut handle = spawn_with(test_config(), mock);

        drive_to_established(&mut handle, &mut peer).await;

        handle.stop().await;

        let event = tokio::time::timeout(Duration::from_secs(1), handle.next_event())
            .await
            .expect("timed out waiting for Terminated after stop()")
            .expect("session exited without emitting Terminated");
        assert!(
            matches!(event, SessionEvent::Terminated(_)),
            "expected Terminated after stop(), got {event:?}"
        );
    }

    // ── tcp_connect + TCP MD5 policy (issue #58) ─────────────────────────────

    mod tcp_md5_connect {
        use std::io;
        use std::time::Duration;

        use tokio::net::TcpListener;

        use super::super::tcp_connect;
        use super::super::tcp_md5::tests::{FakePort, enforced, kernel_unsupported};
        use super::super::tcp_md5::{Md5Enforcement, TcpMd5Auth};
        use super::super::ttl::SessionTtl;
        use super::failed_connection_log::Lines;

        fn auth(enforcement: Md5Enforcement) -> TcpMd5Auth {
            TcpMd5Auth::new("hunter2".parse().unwrap(), enforcement)
        }

        async fn accepted(l: &TcpListener) -> bool {
            tokio::time::timeout(Duration::from_millis(200), l.accept())
                .await
                .is_ok()
        }

        /// RFC 5925 §8 / RFC 2385 §2.0: with MD5 required and the host
        /// unable to enforce it, the connect fails before any SYN is sent,
        /// so the peer never sees an unauthenticated connection attempt.
        /// The session reports the failed connect only as `TcpFailed`, so the
        /// line logged here is what tells the operator why.
        #[tokio::test]
        async fn required_but_unenforceable_never_connects() {
            let mut lines = Lines::capture_paused();
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = l.local_addr().unwrap();
            let port = FakePort::new(kernel_unsupported);

            let err = tcp_connect(
                &port,
                addr,
                Some(&auth(Md5Enforcement::Required)),
                SessionTtl::OsDefault,
            )
            .await
            .unwrap_err();

            assert_eq!(err.kind(), io::ErrorKind::Unsupported, "{err}");
            assert_eq!(*port.installs.lock().unwrap(), vec![addr.ip()]);
            assert!(!accepted(&l).await, "no connection may reach the peer");
            let logged = lines.taken();
            let refusal = logged
                .iter()
                .find(|line| line.message().contains("cannot be enforced"))
                .expect("the refusal must be logged");
            assert_eq!(refusal.level, tracing::Level::ERROR);
            assert_eq!(refusal.fields["peer"], "127.0.0.1");
            assert_eq!(refusal.fields["reason"], "kernel");
            // At any level, in any field.
            assert!(!format!("{logged:?} {err} {err:?}").contains("hunter2"));
        }

        /// The explicit `BestEffort` opt-in connects without enforcement.
        #[tokio::test]
        async fn best_effort_connects_when_unenforceable() {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = l.local_addr().unwrap();
            let port = FakePort::new(kernel_unsupported);

            tcp_connect(
                &port,
                addr,
                Some(&auth(Md5Enforcement::BestEffort)),
                SessionTtl::OsDefault,
            )
            .await
            .expect("best-effort connects");
            assert!(accepted(&l).await);
        }

        /// The key is installed on the socket before `connect()`.
        #[tokio::test]
        async fn key_is_installed_before_connecting() {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = l.local_addr().unwrap();
            let port = FakePort::new(enforced);

            tcp_connect(
                &port,
                addr,
                Some(&auth(Md5Enforcement::Required)),
                SessionTtl::OsDefault,
            )
            .await
            .expect("connects");
            assert_eq!(*port.installs.lock().unwrap(), vec![addr.ip()]);
            assert!(accepted(&l).await);
        }

        /// No key configured: the port is never consulted.
        #[tokio::test]
        async fn no_key_does_not_touch_the_port() {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = l.local_addr().unwrap();
            let port = FakePort::new(kernel_unsupported);

            tcp_connect(&port, addr, None, SessionTtl::OsDefault)
                .await
                .expect("connects");
            assert!(port.installs.lock().unwrap().is_empty());
        }
    }
}

// ── Instrumentation tests (PRODUCTION_READINESS.md PR-1) ─────────────────────

#[cfg(test)]
mod instrumentation_tests {
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::Duration;

    use metrics_util::debugging::{DebugValue, DebuggingRecorder};
    use tokio::time::Instant;

    use super::{record_keepalive_lateness, timer_lateness};

    const PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));

    #[test]
    fn timer_lateness_is_the_overshoot_and_never_negative() {
        let base = Instant::now();
        let late = timer_lateness(base + Duration::from_millis(40), base);
        assert_eq!(late, Duration::from_millis(40));
        // Serviced before its deadline → zero, not an underflow panic.
        assert_eq!(
            timer_lateness(base, base + Duration::from_secs(5)),
            Duration::ZERO
        );
        assert_eq!(timer_lateness(base, base), Duration::ZERO);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn keepalive_lateness_is_recorded_per_peer() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);

        record_keepalive_lateness(PEER, Instant::now() - Duration::from_millis(250));

        let samples: Vec<f64> = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter_map(|(key, _unit, _desc, value)| match value {
                DebugValue::Histogram(samples)
                    if key.key().name() == "ironbgp_session_keepalive_lateness_seconds" =>
                {
                    Some(samples)
                }
                _ => None,
            })
            .flatten()
            .map(f64::from)
            .collect();
        assert_eq!(samples.len(), 1);
        assert!(samples[0] >= 0.25, "recorded {}", samples[0]);
    }
}

#[cfg(test)]
mod command_flood_tests {
    use std::net::Ipv4Addr;
    use std::time::Duration;

    use tokio::sync::mpsc;
    use tokio::time::Instant;

    use super::*;

    /// RFC 4271 §8.2.2: `ConnectRetryTimer_Expires` (Event 9) restarts the
    /// connection attempt. Commands that are continuously ready must not
    /// postpone it.
    #[tokio::test(start_paused = true)]
    async fn overdue_connect_retry_is_serviced_while_commands_stay_ready() {
        let config = SessionConfig {
            ttl: crate::transport::ttl::SessionTtl::OsDefault,
            close_drains: crate::transport::CloseDrains::default(),
            local_as: 65001,
            local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
            hold_time: 90,
            capabilities: vec![],
            required_capabilities: vec![],
            peer_as: None,
            confederation_member: false,
            public_as: 65001,
            peer_addr: "127.0.0.1:0".parse().unwrap(),
            tcp_md5: None,
            idle_hold: crate::fsm::IdleHoldPolicy::default(),
            connect_retry_time: Duration::from_secs(1),
            send_hold_time: crate::fsm::SendHoldTime::default(),
        };
        let (mut session, _handle) = Session::<FramedBgpTransport>::new(config);
        let (cmd_tx, cmd_rx) = mpsc::channel(10_000);
        session.cmd_rx = cmd_rx;
        session.deadlines.arm(Timer::ConnectRetry, Instant::now());
        for _ in 0..10_000 {
            cmd_tx
                .try_send(SessionCommand::SetReconnectCapabilities(vec![]))
                .unwrap();
        }
        tokio::time::advance(Duration::from_millis(1)).await;

        let input = session.wait_for_input().await;
        assert!(
            matches!(input, FsmInput::ConnectRetryTimerExpired),
            "{input:?}"
        );
        let handled = 10_000 - session.cmd_rx.len();
        assert!(handled <= 8, "retry waited behind {handled} ready commands");
    }
}
