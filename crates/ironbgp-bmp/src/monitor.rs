//! The state of one BMP session: the monitored router's peers and a RIB view
//! per peer, kept current from the messages the router sends.
//!
//! [`RouterMonitor`] does no I/O. Feed it each frame from
//! [`BmpCodec`](crate::codec::BmpCodec); it updates its views and reports what
//! happened as [`Event`]s, and tells the caller when RFC 7854 requires the
//! session to close.
//!
//! # Lifetime
//!
//! A monitor lives exactly as long as its BMP session. When the session
//! ends, its state is stale and is dropped: a new session starts with an
//! Initiation, a Peer Up for every Established peer and a fresh table dump
//! (RFC 7854 §3.3), which rebuild it.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use ironbgp_rib::{AdjRibIn, PeerId};
use ironbgp_session::message::{AsnWidth, BgpMessage, Capability, MAX_LEN_EXTENDED, OpenMessage};
use ironbgp_types::{Afi, AfiSafi, Nlri, PeerType as BgpPeerType, Safi};

use crate::message::{
    BmpMessage, CommonHeader, DecodeError, Initiation, MessageType, MirrorTlv, PeerDownReason,
    PeerType, PeerUp, PerPeerHeader, Stat, Termination,
};
use crate::unknown_attrs::{UnknownAttributes, take_empty};
use crate::update::{
    AppliedUpdate, ReceiveTimes, TimedRoutes, UpdateError, UpdateResult, apply_update,
};

// ── Keys ─────────────────────────────────────────────────────────────────────

/// Identifies a monitored peer within one BMP session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PeerKey {
    /// A Global, RD or Local Instance Peer. RFC 7854 §4.2: "the combination
    /// of the Peer Type and Peer Distinguisher is sufficient to disambiguate
    /// peers for which other identifying information might overlap", the
    /// other information being the peer address.
    Peer {
        /// Global, RD or Local Instance.
        peer_type: PeerType,
        /// The Peer Distinguisher.
        distinguisher: u64,
        /// The peer's address.
        address: IpAddr,
    },
    /// A Loc-RIB Instance Peer. Its address is zero-filled, so RFC 9069
    /// §6.1.1 identifies it otherwise: "The BMP receiver identifies the
    /// Loc-RIB by the peer header distinguisher and BGP ID."
    LocRib {
        /// The Peer Distinguisher.
        distinguisher: u64,
        /// The router-id of the instance.
        bgp_id: Ipv4Addr,
    },
}

impl PeerKey {
    /// The key for a per-peer header; `None` for a peer type this crate does
    /// not define, whose flags and address cannot be read.
    #[must_use]
    pub fn from_header(header: &PerPeerHeader) -> Option<Self> {
        match header.peer_type {
            PeerType::LocRib => Some(Self::LocRib {
                distinguisher: header.distinguisher,
                bgp_id: header.bgp_id,
            }),
            PeerType::Unknown(_) => None,
            peer_type => Some(Self::Peer {
                peer_type,
                distinguisher: header.distinguisher,
                address: header.address()?,
            }),
        }
    }
}

/// Which of a peer's RIBs a Route Monitoring message describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RibKind {
    /// Pre-policy Adj-RIB-In: L flag 0, O flag 0 (RFC 7854 §5).
    AdjRibInPre,
    /// Post-policy Adj-RIB-In: L flag 1, O flag 0.
    AdjRibInPost,
    /// Pre-policy Adj-RIB-Out: L flag 0, O flag 1 (RFC 8671 §5.2).
    ///
    /// The one view whose routes may have mandatory attributes the router did
    /// not know yet, sent zero or empty: "The BMP receiver will treat zero or
    /// empty mandatory attributes as self-originated". Such a route has
    /// [`PeerType::Local`](ironbgp_types::PeerType::Local) as its `peer_type`.
    /// An empty next hop is `None`, an empty `ORIGIN` is INCOMPLETE. The rule
    /// covers a zero next hop and an empty `AS_PATH`, but not an `ORIGIN` of
    /// zero, which is a known value, IGP (RFC 4271 §5.1.1).
    AdjRibOutPre,
    /// Post-policy Adj-RIB-Out: L flag 1, O flag 1 (RFC 8671 §5.1).
    AdjRibOutPost,
    /// The Loc-RIB of a Loc-RIB Instance Peer (RFC 9069 §5).
    LocRib,
}

impl RibKind {
    /// The RIB a Route Monitoring message with this header describes.
    ///
    /// The pre- and post-policy streams are separate RIBs: RFC 7854 §5, "it
    /// is effectively multiplexing two update streams onto the BMP session.
    /// The streams are distinguished by their L flags", and a withdraw
    /// "MUST have its L flag set to correspond to that of any previous
    /// announcement". RFC 8671 §6.1 separates Adj-RIB-In from Adj-RIB-Out by
    /// the O flag the same way.
    #[must_use]
    pub fn from_header(header: &PerPeerHeader) -> Self {
        if header.peer_type == PeerType::LocRib {
            return Self::LocRib;
        }
        match (header.is_adj_rib_out(), header.is_post_policy()) {
            (false, false) => Self::AdjRibInPre,
            (false, true) => Self::AdjRibInPost,
            (true, false) => Self::AdjRibOutPre,
            (true, true) => Self::AdjRibOutPost,
        }
    }
}

// ── Views ────────────────────────────────────────────────────────────────────

/// One RIB of one monitored peer, as the router has reported it.
///
/// Routes are stored with every path attribute the UPDATE carried, as
/// received: the station records the router's RIB and applies no BGP
/// receive-side rule of its own (it is not the peer's BGP speaker). So, for
/// instance, a `LOCAL_PREF` an eBGP peer sent stays on the route in the
/// pre-policy Adj-RIB-In, which RFC 7854 §2 defines as "unprocessed routing
/// information".
///
/// Only IPv4 and IPv6 unicast are kept.
#[derive(Clone)]
pub struct RibView {
    /// IPv4 unicast routes.
    pub v4: AdjRibIn<Ipv4Addr>,
    /// IPv6 unicast routes.
    pub v6: AdjRibIn<Ipv6Addr>,
    times_v4: ReceiveTimes<Ipv4Addr>,
    times_v6: ReceiveTimes<Ipv6Addr>,
    end_of_rib: HashSet<AfiSafi>,
    out_of_sync: Option<String>,
}

impl RibView {
    fn new(peer: PeerId) -> Self {
        Self {
            v4: AdjRibIn::new(peer),
            v6: AdjRibIn::new(peer),
            times_v4: ReceiveTimes::new(),
            times_v6: ReceiveTimes::new(),
            end_of_rib: HashSet::new(),
            out_of_sync: None,
        }
    }

    /// Routes in both families.
    #[must_use]
    pub fn len(&self) -> usize {
        self.v4.len() + self.v6.len()
    }

    /// Whether the view holds no routes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// When the route [`v4`](Self::v4) holds for `nlri` was received, in Unix
    /// seconds: the Per-Peer Header's timestamp (RFC 7854 §4.2, "the time when
    /// the encapsulated routes were received"), or the time this station
    /// received it when the router gave none. `None` without a route.
    #[must_use]
    pub fn received_at_v4(&self, nlri: &Nlri<Ipv4Addr>) -> Option<u32> {
        self.times_v4.get(&nlri.masked()).copied()
    }

    /// [`received_at_v4`](Self::received_at_v4) for [`v6`](Self::v6).
    #[must_use]
    pub fn received_at_v6(&self, nlri: &Nlri<Ipv6Addr>) -> Option<u32> {
        self.times_v6.get(&nlri.masked()).copied()
    }

    /// Whether the router has sent End-of-RIB for `afi_safi` in this view,
    /// marking the end of its initial dump for that family (RFC 7854 §5:
    /// "When the initial dump is completed for a given peer, this MUST be
    /// indicated by sending an End-of-RIB marker for that peer").
    #[must_use]
    pub fn end_of_rib_received(&self, afi_safi: AfiSafi) -> bool {
        self.end_of_rib.contains(&afi_safi)
    }

    /// Why this view may no longer match the router's RIB, if it may: one of
    /// its UPDATEs could not be read in full ([`UpdateError::loses_sync`]),
    /// so a route it announced may be missing or one it withdrew may still
    /// be here. The first such error is kept.
    ///
    /// BMP has no way to ask the router for a RIB again (RFC 7854 has no
    /// Route Refresh), so the mark stays until the view is replaced: the
    /// peer goes down and comes back up, or the BMP session reconnects and
    /// the router sends its initial dump again (§5). A caller that needs a
    /// trustworthy view can close the session to get one.
    #[must_use]
    pub fn out_of_sync(&self) -> Option<&str> {
        self.out_of_sync.as_deref()
    }
}

impl std::fmt::Debug for RibView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RibView")
            .field("v4", &self.v4.len())
            .field("v6", &self.v6.len())
            .field("end_of_rib", &self.end_of_rib)
            .field("out_of_sync", &self.out_of_sync)
            .finish_non_exhaustive()
    }
}

/// Whether Route Monitoring UPDATEs for a peer carry ADD-PATH Path
/// Identifiers (RFC 7911), per RIB direction.
///
/// The session codec does not decode Path Identifiers, and reading an
/// UPDATE that has them as one that does not misreads every prefix. So an
/// UPDATE in a direction where ADD-PATH is in use is refused, not guessed at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AddPathUse {
    /// UPDATEs the router received from the peer carry Path Identifiers:
    /// the router advertised Receive and the peer advertised Send, for some
    /// family (RFC 7911 §5).
    pub inbound: bool,
    /// UPDATEs the router sent to the peer carry Path Identifiers.
    pub outbound: bool,
}

impl AddPathUse {
    /// Derives the use from the two OPENs of a Peer Up.
    ///
    /// A Loc-RIB Instance Peer's OPENs are fabricated copies of each other;
    /// RFC 9069 §5.2: "the capability intent of advertise, receive, or both
    /// can be ignored since the presence of the capability indicates enough
    /// that additional paths will be used". So there, any ADD-PATH tuple
    /// means Path Identifiers are in use.
    #[must_use]
    pub fn from_peer_up(up: &PeerUp) -> Self {
        let sent = add_path_tuples(&up.sent_open);
        let received = add_path_tuples(&up.received_open);
        if up.peer.peer_type == PeerType::LocRib {
            let any = !sent.is_empty() || !received.is_empty();
            return Self {
                inbound: any,
                outbound: any,
            };
        }
        // RFC 7911 §5: a speaker sends Path Identifiers when it advertised
        // Send (2 or 3) and received Receive (1 or 3) for the AFI/SAFI.
        let negotiated = |sender: &[(AfiSafi, u8)], receiver: &[(AfiSafi, u8)]| {
            sender.iter().any(|&(fam, s)| {
                s & 2 != 0 && receiver.iter().any(|&(f, r)| f == fam && r & 1 != 0)
            })
        };
        Self {
            inbound: negotiated(&received, &sent),
            outbound: negotiated(&sent, &received),
        }
    }

    fn applies_to(self, rib: RibKind) -> bool {
        match rib {
            RibKind::AdjRibInPre | RibKind::AdjRibInPost => self.inbound,
            RibKind::AdjRibOutPre | RibKind::AdjRibOutPost => self.outbound,
            RibKind::LocRib => self.inbound || self.outbound,
        }
    }
}

/// ADD-PATH capability code (RFC 7911 §4).
const CAP_ADD_PATH: u8 = 69;

/// Every (AFI/SAFI, Send/Receive) tuple of every ADD-PATH capability in
/// `open`.
///
/// RFC 7911 §4 asks for "a single instance of the ADD-PATH Capability"; if
/// a speaker sends several anyway, all their tuples count. Over-counting can
/// only make the monitor refuse UPDATEs it could have read, never misread
/// one. A capability whose length is not a multiple of four, or that holds a
/// Send/Receive value other than 1–3, is "treated as not understood and
/// ignored" (§4).
fn add_path_tuples(open: &OpenMessage) -> Vec<(AfiSafi, u8)> {
    let mut tuples = Vec::new();
    for cap in &open.capabilities {
        let Capability::Unknown { code, value } = cap else {
            continue;
        };
        if *code != CAP_ADD_PATH || value.len() % 4 != 0 {
            continue;
        }
        let parsed: Vec<(AfiSafi, u8)> = value
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| {
                let afi = Afi::new(u16::from_be_bytes([c[0], c[1]]));
                (AfiSafi::new(afi, Safi::new(c[2])), c[3])
            })
            .collect();
        if parsed.iter().all(|&(_, sr)| (1..=3).contains(&sr)) {
            tuples.extend(parsed);
        }
    }
    tuples
}

/// The AS a speaker announced in its OPEN: the four-octet capability's value
/// if present (RFC 6793 §3), otherwise My Autonomous System.
fn open_asn(open: &OpenMessage) -> u32 {
    open.capabilities
        .iter()
        .find_map(|c| match c {
            Capability::FourByteAsn(asn) => Some(*asn),
            _ => None,
        })
        .unwrap_or(u32::from(open.my_as))
}

/// One monitored peer: its latest Peer Up and its RIB views.
#[derive(Debug, Clone)]
pub struct MonitoredPeer {
    peer_up: PeerUp,
    add_path: AddPathUse,
    views: HashMap<RibKind, RibView>,
    last_stats: Vec<Stat>,
}

impl MonitoredPeer {
    fn new(peer_up: PeerUp) -> Self {
        Self {
            add_path: AddPathUse::from_peer_up(&peer_up),
            peer_up,
            views: HashMap::new(),
            last_stats: Vec::new(),
        }
    }

    /// The Peer Up that brought this peer up.
    #[must_use]
    pub fn peer_up(&self) -> &PeerUp {
        &self.peer_up
    }

    /// Whether ADD-PATH is in use, per direction.
    #[must_use]
    pub fn add_path(&self) -> AddPathUse {
        self.add_path
    }

    /// The view of one RIB, if the router has sent anything for it.
    #[must_use]
    pub fn view(&self, rib: RibKind) -> Option<&RibView> {
        self.views.get(&rib)
    }

    /// The pre-policy Adj-RIB-In: the routes the peer sent, before the
    /// router's import policy.
    #[must_use]
    pub fn adj_rib_in(&self) -> Option<&RibView> {
        self.view(RibKind::AdjRibInPre)
    }

    /// Every view the router has sent anything for.
    pub fn views(&self) -> impl Iterator<Item = (RibKind, &RibView)> {
        self.views.iter().map(|(k, v)| (*k, v))
    }

    /// The statistics of the latest Statistics Report for this peer.
    #[must_use]
    pub fn last_stats(&self) -> &[Stat] {
        &self.last_stats
    }

    fn route_count(&self) -> usize {
        self.views.values().map(RibView::len).sum()
    }

    /// Whether routes in this peer's views came from an iBGP session: the
    /// peer's AS (from its OPEN) equals the router's (from the OPEN it sent).
    fn bgp_peer_type(&self) -> BgpPeerType {
        if self.peer_up.peer.peer_type != PeerType::LocRib
            && open_asn(&self.peer_up.sent_open) == open_asn(&self.peer_up.received_open)
        {
            BgpPeerType::Internal
        } else {
            BgpPeerType::External
        }
    }
}

// ── Events ───────────────────────────────────────────────────────────────────

/// Something a BMP message did, or why it did nothing.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// An Initiation arrived. A later one replaces the earlier (RFC 7854
    /// §4.3: one "MAY be sent at any point thereafter, if warranted by a
    /// change on the monitored router").
    Initiated(Initiation),
    /// A peer came up.
    PeerUp {
        /// Which peer.
        peer: PeerKey,
        /// Routes discarded because the peer was already up: see
        /// [`RouterMonitor`] on a repeated Peer Up. Zero otherwise.
        routes_discarded: usize,
    },
    /// A peer went down; all its routes are gone (RFC 7854 §4.9: "A Peer
    /// Down message implicitly withdraws all routes that were associated
    /// with the peer in question").
    PeerDown {
        /// Which peer.
        peer: PeerKey,
        /// Why.
        reason: PeerDownReason,
        /// How many routes its views held.
        routes_removed: usize,
    },
    /// A Route Monitoring message changed a view.
    RoutesChanged {
        /// Which peer.
        peer: PeerKey,
        /// Which of its RIBs.
        rib: RibKind,
        /// What changed.
        update: AppliedUpdate,
    },
    /// A Route Monitoring message carried End-of-RIB (RFC 4724 §2).
    EndOfRib {
        /// Which peer.
        peer: PeerKey,
        /// Which of its RIBs.
        rib: RibKind,
        /// Which family's dump is complete.
        afi_safi: AfiSafi,
    },
    /// A Statistics Report arrived.
    Statistics {
        /// The per-peer header as received; the statistics are reported
        /// whether or not the peer is up here.
        header: PerPeerHeader,
        /// The statistics.
        stats: Vec<Stat>,
    },
    /// A Route Mirroring message arrived. Mirrored PDUs are verbatim copies,
    /// not RIB state (RFC 7854 §6), so they change no view.
    Mirrored {
        /// The per-peer header as received.
        header: PerPeerHeader,
        /// The TLVs.
        tlvs: Vec<MirrorTlv>,
    },
    /// A view became out of sync with the router (see
    /// [`RibView::out_of_sync`]). Sent once per view, when it first happens;
    /// the [`Anomaly::Update`] for each error is sent as well.
    ViewOutOfSync {
        /// Which peer.
        peer: PeerKey,
        /// Which of its RIBs.
        rib: RibKind,
        /// The error that caused it.
        reason: String,
    },
    /// Every view of this router may be out of sync with it (see
    /// [`RouterMonitor::out_of_sync`]). Sent once per session.
    RouterOutOfSync {
        /// The message that caused it.
        reason: String,
    },
    /// A Termination arrived; the session must now close (RFC 7854 §4.5:
    /// "the monitoring station MUST close the TCP session after receiving a
    /// termination message").
    Terminated(Termination),
    /// A message, or part of one, was not applied.
    Anomaly(Anomaly),
}

/// A message, or part of one, that was not applied, and why.
#[derive(Debug, Clone, PartialEq)]
pub enum Anomaly {
    /// The first message of the session was not an Initiation, which RFC
    /// 7854 §4.3 says "MUST be sent as the first message". Messages are
    /// processed anyway: the router's sysName is unknown, nothing else is.
    NotInitiatedFirst {
        /// The type of the first message.
        first: MessageType,
    },
    /// An Initiation carried sysDescr or sysName more than once, with
    /// differing values. RFC 7854 §4.3 lets only the String TLV be "included
    /// multiple times"; the first value is the one
    /// [`Initiation::sys_descr`] / [`Initiation::sys_name`] return.
    ConflictingInitiation {
        /// The Information TLV type (1 sysDescr, 2 sysName).
        tlv_type: u16,
        /// Every value, in the order received.
        values: Vec<String>,
    },
    /// A message type this crate does not define; ignored (RFC 7854 §4.1).
    UnknownMessageType(u8),
    /// A per-peer header with a peer type this crate does not define. Its
    /// flags have per-type meanings (RFC 9069 §4.2), so nothing in the
    /// message can be read reliably; it is ignored.
    UnknownPeerType {
        /// The message type.
        message_type: MessageType,
        /// The Peer Type octet.
        peer_type: u8,
    },
    /// A message whose body did not decode; it is skipped.
    Malformed {
        /// The message type from the common header.
        message_type: MessageType,
        /// What was wrong.
        error: DecodeError,
    },
    /// Route Monitoring for a peer with no Peer Up in this session. RFC 7854
    /// §3.3 sends Peer Up before a peer's routes, and Peer Down withdraws
    /// them all, so routes for a peer that is not up are not current; the
    /// message is ignored. (Without the Peer Up's OPENs the UPDATE could not
    /// be decoded safely anyway: they say whether ADD-PATH is in use.)
    PeerNotUp {
        /// Which peer.
        peer: PeerKey,
    },
    /// A Peer Down for a peer with no Peer Up in this session; ignored.
    PeerDownForUnknownPeer {
        /// Which peer.
        peer: PeerKey,
    },
    /// Route Monitoring in a direction where ADD-PATH is in use; ignored
    /// (see [`AddPathUse`]).
    AddPathUnsupported {
        /// Which peer.
        peer: PeerKey,
        /// Which RIB.
        rib: RibKind,
    },
    /// Route Monitoring whose UPDATE could not be applied, wholly or
    /// partly.
    Update {
        /// Which peer.
        peer: PeerKey,
        /// Which RIB.
        rib: RibKind,
        /// What went wrong.
        error: UpdateError,
    },
}

/// What the caller must do with the session after a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Keep reading.
    Continue,
    /// Close the session (a Termination arrived).
    Close,
}

// ── Monitor ──────────────────────────────────────────────────────────────────

/// The state of one BMP session with one monitored router.
///
/// # A Peer Up for a peer that is already up
///
/// RFC 7854 sends Peer Up when a peer "transitions to the Established
/// state", so a second Peer Up without a Peer Down between them means the
/// session went down and came back up and the router reported only the
/// coming up. RFC 8671 §7.2 and RFC 9069 §6.1.3 likewise bounce a peer with
/// "a Peer Down/Peer Up sequence" when its monitoring changes. The routes
/// already held came from the earlier session, so they are discarded and the
/// new Peer Up replaces the old one.
///
/// A Loc-RIB Instance Peer is the exception. RFC 9069 §6.1.1 allows several
/// emulated peers with the same distinguisher and BGP ID — this crate's key
/// for a Loc-RIB — "to convey different address families for the same
/// Loc-RIB", each with its own Peer Up. Such a Peer Up describes the same
/// Loc-RIB, so its routes are kept; its OPENs are recorded in place of the
/// earlier ones, and ADD-PATH counts as in use if either said so.
#[derive(Debug, Default)]
pub struct RouterMonitor {
    initiation: Option<Initiation>,
    peers: HashMap<PeerKey, MonitoredPeer>,
    messages: u64,
    out_of_sync: Option<String>,
}

impl RouterMonitor {
    /// A monitor for a new BMP session.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The latest Initiation, if one has arrived.
    #[must_use]
    pub fn initiation(&self) -> Option<&Initiation> {
        self.initiation.as_ref()
    }

    /// A peer that is up.
    #[must_use]
    pub fn peer(&self, key: &PeerKey) -> Option<&MonitoredPeer> {
        self.peers.get(key)
    }

    /// Every peer that is up.
    pub fn peers(&self) -> impl Iterator<Item = (&PeerKey, &MonitoredPeer)> {
        self.peers.iter()
    }

    /// Why every view of this router may no longer match it, if they may: a
    /// Peer Up, Peer Down or Route Monitoring message did not decode, so the
    /// station cannot tell which peer it was for, and that peer's routes
    /// may be stale or missing. The first such message is kept; the mark
    /// lasts for the session (see [`RibView::out_of_sync`]).
    #[must_use]
    pub fn out_of_sync(&self) -> Option<&str> {
        self.out_of_sync.as_deref()
    }

    /// Decodes and applies one frame from [`BmpCodec`](crate::codec::BmpCodec).
    ///
    /// A frame whose body does not decode is reported as
    /// [`Anomaly::Malformed`] and skipped, except a Termination, which
    /// closes the session whatever its TLVs hold (RFC 7854 §4.5).
    pub fn handle_frame(&mut self, frame: &[u8], events: &mut Vec<Event>) -> Action {
        match BmpMessage::decode(frame) {
            Ok(msg) => self.handle(msg, events),
            Err(error) => {
                let message_type = CommonHeader::decode(frame)
                    .map_or(MessageType::Unknown(u8::MAX), |h| h.message_type);
                self.note_first(message_type, events);
                if self.out_of_sync.is_none()
                    && matches!(
                        message_type,
                        MessageType::PeerUpNotification
                            | MessageType::PeerDownNotification
                            | MessageType::RouteMonitoring
                    )
                {
                    let reason = format!("malformed {message_type:?} message: {error}");
                    self.out_of_sync = Some(reason.clone());
                    events.push(Event::RouterOutOfSync { reason });
                }
                events.push(Event::Anomaly(Anomaly::Malformed {
                    message_type,
                    error,
                }));
                if message_type == MessageType::Termination {
                    events.push(Event::Terminated(Termination::default()));
                    Action::Close
                } else {
                    Action::Continue
                }
            }
        }
    }

    /// Applies one decoded message, appending what happened to `events`.
    pub fn handle(&mut self, msg: BmpMessage, events: &mut Vec<Event>) -> Action {
        self.note_first(message_type(&msg), events);
        match msg {
            BmpMessage::Initiation(init) => {
                self.initiation = Some(init.clone());
                let conflicts = init.conflicting();
                events.push(Event::Initiated(init));
                for (tlv_type, values) in conflicts {
                    events.push(Event::Anomaly(Anomaly::ConflictingInitiation {
                        tlv_type,
                        values,
                    }));
                }
            }
            BmpMessage::Termination(term) => {
                events.push(Event::Terminated(term));
                return Action::Close;
            }
            BmpMessage::Unknown { message_type } => {
                events.push(Event::Anomaly(Anomaly::UnknownMessageType(message_type)));
            }
            BmpMessage::PeerUp(up) => self.peer_up(*up, events),
            BmpMessage::PeerDown { peer, reason } => self.peer_down(&peer, reason, events),
            BmpMessage::RouteMonitoring { peer, update } => {
                self.route_monitoring(&peer, &update, events);
            }
            BmpMessage::StatisticsReport { peer, stats } => {
                if let Some(state) =
                    PeerKey::from_header(&peer).and_then(|k| self.peers.get_mut(&k))
                {
                    state.last_stats.clone_from(&stats);
                }
                events.push(Event::Statistics {
                    header: peer,
                    stats,
                });
            }
            BmpMessage::RouteMirroring { peer, tlvs } => {
                events.push(Event::Mirrored { header: peer, tlvs });
            }
        }
        Action::Continue
    }

    fn note_first(&mut self, message_type: MessageType, events: &mut Vec<Event>) {
        self.messages += 1;
        if self.messages == 1 && message_type != MessageType::Initiation {
            events.push(Event::Anomaly(Anomaly::NotInitiatedFirst {
                first: message_type,
            }));
        }
    }

    fn key_or_report(
        header: &PerPeerHeader,
        message_type: MessageType,
        events: &mut Vec<Event>,
    ) -> Option<PeerKey> {
        let key = PeerKey::from_header(header);
        if key.is_none() {
            let PeerType::Unknown(peer_type) = header.peer_type else {
                unreachable!("only an unknown peer type has no key")
            };
            events.push(Event::Anomaly(Anomaly::UnknownPeerType {
                message_type,
                peer_type,
            }));
        }
        key
    }

    fn peer_up(&mut self, up: PeerUp, events: &mut Vec<Event>) {
        let Some(key) = Self::key_or_report(&up.peer, MessageType::PeerUpNotification, events)
        else {
            return;
        };
        let routes_discarded = match self.peers.get_mut(&key) {
            Some(existing) if matches!(key, PeerKey::LocRib { .. }) => {
                let earlier = existing.add_path;
                let now = AddPathUse::from_peer_up(&up);
                existing.add_path = AddPathUse {
                    inbound: earlier.inbound || now.inbound,
                    outbound: earlier.outbound || now.outbound,
                };
                existing.peer_up = up;
                0
            }
            _ => {
                let discarded = self.peers.get(&key).map_or(0, MonitoredPeer::route_count);
                self.peers.insert(key, MonitoredPeer::new(up));
                discarded
            }
        };
        events.push(Event::PeerUp {
            peer: key,
            routes_discarded,
        });
    }

    fn peer_down(
        &mut self,
        header: &PerPeerHeader,
        reason: PeerDownReason,
        events: &mut Vec<Event>,
    ) {
        let Some(key) = Self::key_or_report(header, MessageType::PeerDownNotification, events)
        else {
            return;
        };
        match self.peers.remove(&key) {
            Some(state) => events.push(Event::PeerDown {
                peer: key,
                reason,
                routes_removed: state.route_count(),
            }),
            None => events.push(Event::Anomaly(Anomaly::PeerDownForUnknownPeer {
                peer: key,
            })),
        }
    }

    fn route_monitoring(&mut self, header: &PerPeerHeader, update: &[u8], events: &mut Vec<Event>) {
        let Some(key) = Self::key_or_report(header, MessageType::RouteMonitoring, events) else {
            return;
        };
        let Some(state) = self.peers.get_mut(&key) else {
            events.push(Event::Anomaly(Anomaly::PeerNotUp { peer: key }));
            return;
        };
        let rib = RibKind::from_header(header);
        if state.add_path.applies_to(rib) {
            events.push(Event::Anomaly(Anomaly::AddPathUnsupported {
                peer: key,
                rib,
            }));
            return;
        }
        // RFC 7854 §4.2: the A flag says the UPDATE uses "the legacy 2-byte
        // AS_PATH format"; clear, "the 4-byte AS_PATH format [RFC6793]".
        // `is_legacy_as_path` is false for Loc-RIB peers (RFC 9069 §5.4.1).
        let asn_width = if header.is_legacy_as_path() {
            AsnWidth::Two
        } else {
            AsnWidth::Four
        };
        let bgp_peer_type = state.bgp_peer_type();
        let peer_id = PeerId::new(match key {
            PeerKey::Peer { address, .. } => address,
            PeerKey::LocRib { .. } => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        });
        let view = state
            .views
            .entry(rib)
            .or_insert_with(|| RibView::new(peer_id));
        // RFC 7606 §7.5, §7.9, §7.10: the monitored router judged a
        // malformed LOCAL_PREF, ORIGINATOR_ID or CLUSTER_LIST by the kind of
        // neighbor that sent it; so does this view of its Adj-RIB-In.
        // RFC 8671 §5.2: in this view alone, a mandatory attribute may be
        // empty.
        let pre_policy_out = rib == RibKind::AdjRibOutPre;
        let completed = pre_policy_out.then(|| take_empty(update)).flatten();
        let (to_decode, unknown) = match &completed {
            Some((pdu, unknown)) => (pdu.as_slice(), *unknown),
            None => (update, UnknownAttributes::default()),
        };
        let result = match BgpMessage::decode_with_limit_and_caps(
            to_decode,
            MAX_LEN_EXTENDED,
            asn_width,
            bgp_peer_type,
        ) {
            Ok(msg) => apply_update(
                update,
                msg,
                header,
                bgp_peer_type,
                pre_policy_out.then_some(unknown),
                &mut TimedRoutes {
                    routes: &mut view.v4,
                    times: &mut view.times_v4,
                },
                &mut TimedRoutes {
                    routes: &mut view.v6,
                    times: &mut view.times_v6,
                },
            ),
            Err(e) => UpdateResult {
                error: Some(UpdateError::Undecodable(e.to_string())),
                ..UpdateResult::default()
            },
        };
        if let Some(afi_safi) = result.end_of_rib {
            view.end_of_rib.insert(afi_safi);
            events.push(Event::EndOfRib {
                peer: key,
                rib,
                afi_safi,
            });
            return;
        }
        if let Some(error) = result.error {
            let newly_out_of_sync =
                (error.loses_sync() && view.out_of_sync.is_none()).then(|| error.to_string());
            events.push(Event::Anomaly(Anomaly::Update {
                peer: key,
                rib,
                error,
            }));
            if let Some(reason) = newly_out_of_sync {
                view.out_of_sync = Some(reason.clone());
                events.push(Event::ViewOutOfSync {
                    peer: key,
                    rib,
                    reason,
                });
            }
        }
        if result.applied != AppliedUpdate::default() {
            events.push(Event::RoutesChanged {
                peer: key,
                rib,
                update: result.applied,
            });
        }
    }
}

fn message_type(msg: &BmpMessage) -> MessageType {
    match msg {
        BmpMessage::RouteMonitoring { .. } => MessageType::RouteMonitoring,
        BmpMessage::StatisticsReport { .. } => MessageType::StatisticsReport,
        BmpMessage::PeerDown { .. } => MessageType::PeerDownNotification,
        BmpMessage::PeerUp(_) => MessageType::PeerUpNotification,
        BmpMessage::Initiation(_) => MessageType::Initiation,
        BmpMessage::Termination(_) => MessageType::Termination,
        BmpMessage::RouteMirroring { .. } => MessageType::RouteMirroring,
        BmpMessage::Unknown { message_type } => MessageType::Unknown(*message_type),
    }
}
