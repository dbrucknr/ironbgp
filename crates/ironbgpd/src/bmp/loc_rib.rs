//! What a station is sent of the Loc-RIB (RFC 9069; ADR-121, decisions 1, 3
//! and 6).
//!
//! A station is owed prefixes, as a `WatchRoutes` client is, and by the same
//! code ([`RouteWatch`]): the table once, a chunk per read hold, then each
//! prefix that changed, as it is when its turn comes. So a station that reads
//! slowly gets fewer messages, not a longer queue, and always the latest state.
//!
//! What is said of a route, and how it is packed, is decided here, off the
//! state lock.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::{Arc, Weak},
    time::{Duration, UNIX_EPOCH},
};

use bytes::Bytes;
use ironbgp_bmp::{PerPeerHeader, encode};
use ironbgp_rib::{PeerId, Route, RouteRef};
use ironbgp_session::message::{
    AsnWidth, BgpMessage, Capability, MessageSizeLimit, OpenMessage, UpdateMessage,
};
use ironbgp_types::{AfiSafi, IpAddress, NextHop, Nlri, PeerType};
use tokio::sync::RwLock;

use crate::{
    daemon::{
        DaemonState,
        route_watch::{ChangedAt, Changes, RouteWatch, Walk},
    },
    outbound::{
        Grouping, GroupingV4, GroupingV6, OutboundDecision, PrefixDecision, PrefixDecisionV6,
        UpdatePacker, eor_ipv4, eor_ipv6,
    },
};

/// The most prefixes read, or taken from what is pending, in one hold of the
/// state lock: as many as a `WatchRoutes` stream reads.
const CHUNK: usize = crate::grpc::LIST_CHUNK;

/// The speaker whose Loc-RIB is reported.
#[derive(Clone)]
pub(crate) struct Speaker {
    /// Weak: a station must not keep the daemon's state alive.
    pub(crate) state: Weak<RwLock<DaemonState>>,
    pub(crate) local_as: u32,
    pub(crate) router_id: Ipv4Addr,
}

impl Speaker {
    /// The header of the Loc-RIB's emulated peer, for routes installed at
    /// `at`, 0 if that is not known.
    fn header(&self, at: ChangedAt) -> PerPeerHeader {
        let time = (at != 0).then(|| UNIX_EPOCH + Duration::from_micros(at));
        PerPeerHeader::loc_rib(self.local_as, self.router_id, time)
    }

    /// The Peer Up of that peer. RFC 9069 §5.2: "Capabilities MUST include the
    /// 4-octet ASN and all necessary capabilities to represent the Loc-RIB
    /// Route Monitoring messages."
    pub(super) fn loc_rib_up(&self) -> Bytes {
        const AS_TRANS: u16 = 23456;
        let open = BgpMessage::Open(OpenMessage {
            version: 4,
            my_as: u16::try_from(self.local_as).unwrap_or(AS_TRANS),
            hold_time: 0,
            bgp_id: self.router_id,
            capabilities: vec![
                Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
                Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
                Capability::FourByteAsn(self.local_as),
                // A route received in a long message may need one here.
                Capability::ExtendedMessage,
            ],
        });
        encode::loc_rib_up(&self.header(0), &open.encode())
    }
}

/// One connection's view of the Loc-RIB: what has been sent of it, and what is
/// being.
pub(super) struct Feed {
    speaker: Speaker,
    station: IpAddr,
    watch: Arc<RouteWatch>,
    walk: Walk,
    walked: bool,
    /// Whether the End-of-RIB of IPv4, and of IPv6, was sent.
    ended: (bool, bool),
    complete: bool,
    /// The messages of the last chunk, built as they are taken.
    ready: Messages,
}

type Messages = Box<dyn Iterator<Item = Bytes> + Send>;

impl Feed {
    /// Subscribes `station`: every change from here on is its to be told.
    /// `None` if the daemon's state is gone.
    pub(super) async fn subscribe(
        speaker: &Speaker,
        station: IpAddr,
        pending: metrics::Gauge,
    ) -> Option<Self> {
        let state = speaker.state.upgrade()?;
        let guard = crate::lock_timing::read_timed(&state, "bmp_read").await;
        Some(Self {
            speaker: speaker.clone(),
            station,
            watch: guard.route_watchers.subscribe_station(pending),
            walk: Walk::new(&guard.rib),
            walked: false,
            ended: (false, false),
            complete: false,
            ready: Box::new(std::iter::empty()),
        })
    }

    /// Whether the station has been told all of the first dump, both
    /// End-of-RIBs included: every message up to the last one taken has been
    /// written.
    pub(super) fn is_complete(&self) -> bool {
        self.complete
    }

    /// The next message, or `None` if the station has been told everything.
    pub(super) async fn next(&mut self) -> Option<Bytes> {
        loop {
            if let Some(message) = self.ready.next() {
                return Some(message);
            }
            self.complete = self.ended == (true, true);
            self.ready = self.read().await?;
        }
    }

    /// Returns after a prefix may have changed since [`next`](Self::next)
    /// found nothing.
    pub(super) async fn changed(&mut self) {
        self.watch.changed().await;
    }

    /// The messages of the next chunk, which may be none; `None` if nothing is
    /// owed.
    async fn read(&mut self) -> Option<Messages> {
        let state = self.speaker.state.upgrade()?;
        let mut chunk = Chunk::default();
        let (v4, v6) = {
            let guard = crate::lock_timing::read_timed(&state, "bmp_read").await;
            if self.walked {
                self.watch.take_into(&guard.rib, CHUNK, &mut chunk);
            } else {
                let more = self
                    .watch
                    .walk(&guard.rib, &mut self.walk, CHUNK, |_| true, &mut chunk);
                self.walked = !more;
            }
            self.watch.dump_taken(&self.walk)
        };
        drop(state);
        // After the chunk, which may hold the last of the dump.
        let markers = [
            (v4 && !self.ended.0).then(eor_ipv4),
            (v6 && !self.ended.1).then(eor_ipv6),
        ];
        self.ended = (v4, v6);
        if self.walked && chunk.is_empty() && markers.iter().all(Option::is_none) {
            return None;
        }
        let speaker = self.speaker.clone();
        let markers = markers.into_iter().flatten().map(|update| (0, update));
        Some(Box::new(chunk.pack(self.station).chain(markers).map(
            move |(at, update)| {
                // The packer has kept the length within the limit.
                let update = BgpMessage::Update(update).encode_with(AsnWidth::Four);
                encode::route_monitoring(&speaker.header(at), &update)
            },
        )))
    }
}

/// One prefix as the Loc-RIB had it: its route, or `None` for a withdrawal.
struct Owed<A: IpAddress> {
    at: ChangedAt,
    nlri: Nlri<A>,
    route: Option<Route<A>>,
}

/// What one hold of the state lock read. The routes share their attributes
/// with the table.
#[derive(Default)]
struct Chunk {
    v4: Vec<Owed<Ipv4Addr>>,
    v6: Vec<Owed<Ipv6Addr>>,
}

impl Changes<Ipv4Addr> for Chunk {
    fn current(&mut self, _: PeerId, nlri: Nlri<Ipv4Addr>, route: RouteRef<'_, Ipv4Addr>) {
        self.v4.push(owed(0, nlri, Some(route)));
    }

    fn announced(
        &mut self,
        _: PeerId,
        nlri: Nlri<Ipv4Addr>,
        route: RouteRef<'_, Ipv4Addr>,
        at: ChangedAt,
    ) {
        self.v4.push(owed(at, nlri, Some(route)));
    }

    fn withdrawn(&mut self, nlri: Nlri<Ipv4Addr>, at: ChangedAt) {
        self.v4.push(owed(at, nlri, None));
    }
}

impl Changes<Ipv6Addr> for Chunk {
    fn current(&mut self, _: PeerId, nlri: Nlri<Ipv6Addr>, route: RouteRef<'_, Ipv6Addr>) {
        self.v6.push(owed(0, nlri, Some(route)));
    }

    fn announced(
        &mut self,
        _: PeerId,
        nlri: Nlri<Ipv6Addr>,
        route: RouteRef<'_, Ipv6Addr>,
        at: ChangedAt,
    ) {
        self.v6.push(owed(at, nlri, Some(route)));
    }

    fn withdrawn(&mut self, nlri: Nlri<Ipv6Addr>, at: ChangedAt) {
        self.v6.push(owed(at, nlri, None));
    }
}

fn owed<A: IpAddress>(at: ChangedAt, nlri: Nlri<A>, route: Option<RouteRef<'_, A>>) -> Owed<A> {
    let route = route.map(RouteRef::to_route);
    Owed { at, nlri, route }
}

impl Chunk {
    fn is_empty(&self) -> bool {
        self.v4.is_empty() && self.v6.is_empty()
    }

    /// The UPDATEs that say it, each with the time of its changes.
    fn pack(self, station: IpAddr) -> impl Iterator<Item = (ChangedAt, UpdateMessage)> + Send {
        // Our own AS's view, so nothing is left out as toward another AS.
        let (limit, peer) = (MessageSizeLimit::Extended.octets(), PeerType::Internal);
        let v4 = runs(self.v4).flat_map(move |(at, run)| {
            let mut grouping = GroupingV4::new(station, limit, peer, true);
            for owed in run {
                grouping.push(match owed.route {
                    Some(route) => {
                        let own = NextHop::V4(Ipv4Addr::UNSPECIFIED);
                        PrefixDecision::Announce(with_next_hop(route, own))
                    }
                    None => PrefixDecision::Withdraw(owed.nlri),
                });
            }
            updates(grouping.finish(), |nlri| UpdateMessage {
                withdrawn: vec![nlri],
                attributes: vec![],
                announced: vec![],
            })
            .map(move |update| (at, update))
        });
        let v6 = runs(self.v6).flat_map(move |(at, run)| {
            let mut grouping = GroupingV6::new(station, limit, peer, true);
            for owed in run {
                grouping.push(match owed.route {
                    Some(route) => {
                        let own = NextHop::V6(Ipv6Addr::UNSPECIFIED);
                        PrefixDecisionV6::Announce(with_next_hop(route, own))
                    }
                    None => PrefixDecisionV6::Withdraw(owed.nlri),
                });
            }
            updates(grouping.finish(), |nlri| {
                crate::outbound::mp_unreach_v6(&[nlri])
            })
            .map(move |update| (at, update))
        });
        v4.chain(v6)
    }
}

/// `route`, with `own` as its next hop if it has none: one originated here, to
/// be sent with the address each session uses. An UPDATE without a next hop
/// could not be read (RFC 4271 §5.1.3), and the Loc-RIB has no session.
fn with_next_hop<A: IpAddress>(mut route: Route<A>, own: NextHop) -> Route<A> {
    route.next_hop.get_or_insert(own);
    route
}

/// `owed` in order, cut where the time changes: a BMP message has one. A time
/// may come again later, since a prefix that changes twice keeps its place.
fn runs<A: IpAddress>(owed: Vec<Owed<A>>) -> impl Iterator<Item = (ChangedAt, Vec<Owed<A>>)> {
    let mut rest = owed.into_iter().peekable();
    std::iter::from_fn(move || {
        let first = rest.next()?;
        let at = first.at;
        let mut run = vec![first];
        while let Some(next) = rest.next_if(|o| o.at == at) {
            run.push(next);
        }
        Some((at, run))
    })
}

/// The packer's UPDATEs, of at most 4,096 octets unless one route alone needs
/// more. A route that does not fit even the longest message can't be shown,
/// and `withdraw` takes back what the station may have in its place.
fn updates<D, G>(
    packer: UpdatePacker<D, G>,
    withdraw: fn(Nlri<D::Addr>) -> UpdateMessage,
) -> impl Iterator<Item = UpdateMessage> + Send
where
    D: OutboundDecision + Send,
    D::Addr: Send,
    G: Send,
    UpdatePacker<D, G>: Iterator<Item = crate::outbound::PackedUpdate<D::Addr>>,
{
    let mut packer = packer.preferring(MessageSizeLimit::Standard.octets());
    let too_long = packer.take_withheld();
    packer
        .map(|packed| packed.message)
        .chain(too_long.0.into_iter().map(withdraw))
}
