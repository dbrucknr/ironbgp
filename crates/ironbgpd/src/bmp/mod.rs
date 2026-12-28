//! Sending BMP (RFC 7854) to monitoring stations: what each one is owed
//! ([`Stations`], no I/O) and the task that keeps its connection
//! ([`station`]). ADR-121 is the design.
//!
//! A station is told of the sessions: an Initiation, a Peer Up for each that is
//! Established and a Peer Down when it ends. If it is configured for the
//! Loc-RIB, it is sent that too ([`loc_rib`]).
//!
//! **No BGP path waits for a station.** The daemon records what happened to a
//! session under a lock of this module's own, held for a few pushes and never while anything
//! is written, and goes on. A station that does not read loses its connection
//! once [`LIFECYCLE_BOUND`] is reached, not the daemon its memory, and starts
//! again from the state as it then is.

pub(crate) mod loc_rib;
#[cfg(test)]
mod loc_rib_tests;
pub(crate) mod station;
#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, VecDeque},
    net::{IpAddr, Ipv4Addr},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, SystemTime},
};

use bytes::Bytes;
use ironbgp_bmp::{
    PerPeerHeader,
    encode::{self, PeerConnection, PeerDown},
};
use ironbgp_session::{
    fsm::SessionInfo,
    message::{AsnWidth, BgpMessage, MessageSizeLimit, NotificationError, NotificationMessage},
    transport::TerminationReason,
};
use tokio::sync::{Notify, watch};

/// The most that may wait for one station, in octets of messages and what it
/// takes to hold them. A Peer Down can't be left out or merged with another: it
/// is the only record that a session failed. So past this the connection ends
/// instead (ADR-121, decision 8).
pub(crate) const LIFECYCLE_BOUND: usize = 1024 * 1024;

/// What one waiting message costs besides its octets, rounded up.
const PER_MESSAGE: usize = 64;

/// Event 2 of RFC 4271 §8.1.2, `ManualStop`.
const MANUAL_STOP: u16 = 2;

/// What the stations are owed, and the Established sessions as each new
/// connection must be told of them.
pub(crate) struct Stations {
    inner: Mutex<Inner>,
    /// Something was put in the queue of the station with that index.
    wake: Vec<Notify>,
    /// The queue of the station with that index passed the bound. Apart from
    /// `wake`, because it interrupts a write that `wake` waits behind.
    overflow: Vec<Notify>,
    bound: usize,
    stopping: watch::Sender<bool>,
    /// Station tasks still running.
    running: watch::Sender<usize>,
}

#[derive(Default)]
struct Inner {
    /// In address order, so that a dump is in a stable order.
    up: BTreeMap<IpAddr, Up>,
    /// `None` while the station is not connected.
    queues: Vec<Option<Queue>>,
}

/// An Established session.
struct Up {
    peer_as: u32,
    bgp_id: Ipv4Addr,
    /// Its Peer Up, shared by every station and every reconnect.
    message: Bytes,
}

#[derive(Default)]
struct Queue {
    messages: VecDeque<Bytes>,
    octets: usize,
    /// The bound was passed: the queue is gone and takes no more.
    overflowed: bool,
}

/// What a station's connection is to do next.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Next {
    Send(Bytes),
    /// Nothing is owed: wait for [`Stations::woken`].
    Wait,
    /// Messages were lost to the bound: this connection can't be continued.
    Behind,
}

impl Stations {
    pub(crate) fn new(count: usize) -> Self {
        Self::with_bound(count, LIFECYCLE_BOUND)
    }

    fn with_bound(count: usize, bound: usize) -> Self {
        Self {
            inner: Mutex::new(Inner {
                up: BTreeMap::new(),
                queues: std::iter::repeat_with(|| None).take(count).collect(),
            }),
            wake: std::iter::repeat_with(Notify::new).take(count).collect(),
            overflow: std::iter::repeat_with(Notify::new).take(count).collect(),
            bound,
            stopping: watch::Sender::new(false),
            running: watch::Sender::new(0),
        }
    }

    /// Nothing here panics while holding the lock, and what it guards is
    /// consistent between any two statements, so a poisoned lock is usable.
    /// Monitoring must not take the event loop down with it.
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `peer`'s session reached Established.
    pub(crate) fn established(&self, peer: IpAddr, info: &SessionInfo) {
        if self.wake.is_empty() {
            return;
        }
        let Some(connection) = &info.connection else {
            // Only a transport injected by a test keeps no record.
            tracing::debug!(%peer, "no record of the connection: no BMP Peer Up");
            return;
        };
        let header = header(peer, info.peer_as, info.peer_bgp_id);
        let message = encode::peer_up(
            &header,
            &PeerConnection {
                // In the family of the header, whose V flag covers both.
                local_address: connection.local.ip().to_canonical(),
                local_port: connection.local.port(),
                remote_port: connection.remote.port(),
                sent_open: &connection.sent_open,
                received_open: &connection.received_open,
            },
        );
        // A session is reported down before another of the same peer is
        // reported up, whatever the caller left out.
        self.lost(peer);
        let mut inner = self.lock();
        inner.up.insert(
            peer,
            Up {
                peer_as: info.peer_as,
                bgp_id: info.peer_bgp_id,
                message: message.clone(),
            },
        );
        self.push(&mut inner, &message);
    }

    /// `peer`'s session ended for `reason`. Nothing happens if it was not
    /// reported up.
    pub(crate) fn terminated(&self, peer: IpAddr, reason: &TerminationReason) {
        use MessageSizeLimit::{Extended, Standard};
        let send_hold = NotificationMessage {
            error: NotificationError::SendHoldTimerExpired,
            data: vec![],
        };
        // RFC 7854 §4.9. Reason 1 has the NOTIFICATION "that would have been
        // sent to the peer", so whether it could be written does not matter.
        match reason {
            TerminationReason::Notification(n) => {
                self.down(peer, PeerDown::RemoteNotification(&pdu(n, Extended)));
            }
            TerminationReason::NotificationSent(n) | TerminationReason::OperatorStop(Some(n)) => {
                self.down(peer, PeerDown::LocalNotification(&pdu(n, Standard)));
            }
            TerminationReason::SendHoldTimerExpired => {
                self.down(
                    peer,
                    PeerDown::LocalNotification(&pdu(&send_hold, Standard)),
                );
            }
            TerminationReason::OperatorStop(None) => {
                let fsm_event = MANUAL_STOP;
                self.down(peer, PeerDown::LocalNoNotification { fsm_event });
            }
            TerminationReason::Unclean => self.down(peer, PeerDown::RemoteNoNotification),
        }
    }

    /// `peer`'s session is gone and nothing said why, as when its task died.
    /// It ended here, on no event of the FSM's: RFC 7854 §4.9, "Two bytes both
    /// set to 0 are used to indicate that no relevant Event code is defined."
    pub(crate) fn lost(&self, peer: IpAddr) {
        self.down(peer, PeerDown::LocalNoNotification { fsm_event: 0 });
    }

    fn down(&self, peer: IpAddr, reason: PeerDown<'_>) {
        let mut inner = self.lock();
        let Some(up) = inner.up.remove(&peer) else {
            return;
        };
        let header = header(peer, up.peer_as, up.bgp_id);
        let message = encode::peer_down(&header, reason);
        self.push(&mut inner, &message);
    }

    /// Queues `message` for every connected station.
    fn push(&self, inner: &mut Inner, message: &Bytes) {
        for (index, queue) in inner.queues.iter_mut().enumerate() {
            let Some(queue) = queue.as_mut().filter(|q| !q.overflowed) else {
                continue;
            };
            queue.octets += message.len() + PER_MESSAGE;
            if queue.octets > self.bound {
                *queue = Queue {
                    overflowed: true,
                    ..Queue::default()
                };
                self.overflow[index].notify_one();
            } else {
                queue.messages.push_back(message.clone());
                self.wake[index].notify_one();
            }
        }
    }

    /// Station `index` has connected: the Peer Up of every session that is
    /// Established now. What happens from now on is queued, so between the two
    /// nothing is missing and nothing is said twice.
    pub(crate) fn subscribe(&self, index: usize) -> Vec<Bytes> {
        let mut inner = self.lock();
        inner.queues[index] = Some(Queue::default());
        inner.up.values().map(|up| up.message.clone()).collect()
    }

    /// Station `index` is no longer connected: nothing is kept for it.
    pub(crate) fn unsubscribe(&self, index: usize) {
        self.lock().queues[index] = None;
    }

    pub(crate) fn next(&self, index: usize) -> Next {
        let mut inner = self.lock();
        let Some(queue) = inner.queues[index].as_mut() else {
            return Next::Wait;
        };
        if queue.overflowed {
            return Next::Behind;
        }
        match queue.messages.pop_front() {
            Some(message) => {
                queue.octets -= message.len() + PER_MESSAGE;
                Next::Send(message)
            }
            None => Next::Wait,
        }
    }

    fn is_behind(&self, index: usize) -> bool {
        self.lock().queues[index]
            .as_ref()
            .is_some_and(|queue| queue.overflowed)
    }

    /// Returns after something was queued for station `index` since the last
    /// call. It may also return for nothing.
    async fn woken(&self, index: usize) {
        self.wake[index].notified().await;
    }

    /// Returns after station `index`'s queue passed the bound since the last
    /// call. It may also return for one of an earlier connection.
    async fn overflowed(&self, index: usize) {
        self.overflow[index].notified().await;
    }

    fn is_stopping(&self) -> bool {
        *self.stopping.borrow()
    }

    /// Has every station's task send a Termination and end, and returns when
    /// all have or after `within`, whichever is first.
    pub(crate) async fn stop(&self, within: Duration) {
        self.stopping.send_replace(true);
        let mut running = self.running.subscribe();
        let ended = running.wait_for(|&count| count == 0);
        if tokio::time::timeout(within, ended).await.is_err() {
            tracing::warn!("a BMP station did not take the end of its stream in time");
        }
    }

    /// Counts a station task that is about to run, until the guard is dropped.
    fn enter(self: &Arc<Self>) -> Running {
        self.running.send_modify(|count| *count += 1);
        Running(Arc::clone(self))
    }

    async fn stop_requested(&self) {
        let mut stopping = self.stopping.subscribe();
        // The sender is in `self`, so this can't fail.
        let _ = stopping.wait_for(|&stopping| stopping).await;
    }

    /// Octets waiting for station `index`, for tests of the bound.
    #[cfg(test)]
    fn waiting(&self, index: usize) -> usize {
        self.lock().queues[index].as_ref().map_or(0, |q| q.octets)
    }
}

/// `peer`'s header, as of now. An IPv4 peer can be configured by its
/// IPv4-mapped IPv6 address, and is reported as the IPv4 peer it is.
fn header(peer: IpAddr, peer_as: u32, bgp_id: Ipv4Addr) -> PerPeerHeader {
    let now = SystemTime::now();
    PerPeerHeader::global(peer.to_canonical(), peer_as, bgp_id, Some(now))
}

/// A station task that [`Stations::stop`] waits for, however it ends.
struct Running(Arc<Stations>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.running.send_modify(|count| *count -= 1);
    }
}

/// `notification` as a BGP message of at most `limit`: whole if it was
/// received, and cut as a session cuts one that is too long to send. To a peer
/// that takes RFC 8654's longer messages, more of one over 4,096 octets went
/// out than is reported.
fn pdu(notification: &NotificationMessage, limit: MessageSizeLimit) -> Vec<u8> {
    BgpMessage::Notification(notification.clone())
        .encode_within(AsnWidth::Four, limit)
        .expect("a NOTIFICATION is cut to fit, never refused")
}
