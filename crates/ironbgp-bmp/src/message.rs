//! BMP wire format: decoding of every message RFC 7854 §4 defines, as amended
//! by RFC 8671 (the O flag, Adj-RIB-Out stats, Admin Label), RFC 9069 (the
//! Loc-RIB Instance Peer, its F flag, Peer Down reason 6) and RFC 9736 (the
//! separate Peer Up Information TLV namespace).
//!
//! Decoding is pure: a complete message in, a [`BmpMessage`] out. Splitting a
//! TCP stream into messages is [`crate::codec`]'s job; applying them to
//! per-peer RIB views is [`crate::monitor`]'s.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::SystemTime;

use ironbgp_session::message::{BgpMessage, NotificationMessage, OpenMessage};
use ironbgp_types::{Afi, AfiSafi, Safi};

/// The only BMP version this crate decodes (RFC 7854 §4.1: "This is set to
/// '3' for all messages defined in this specification").
pub const BMP_VERSION: u8 = 3;

/// Length of the common header: version (1), message length (4), type (1).
pub const COMMON_HEADER_LEN: usize = 6;

/// Length of the per-peer header (RFC 7854 §4.2): type (1), flags (1),
/// distinguisher (8), address (16), AS (4), BGP ID (4), timestamp (4 + 4).
pub const PER_PEER_HEADER_LEN: usize = 42;

/// Length of a BGP message header (RFC 4271 §4.1). Every BGP PDU a BMP
/// message carries starts with one; its Length field (octets 16–17) is how the
/// two OPENs of a Peer Up are told apart.
const BGP_HEADER_LEN: usize = 19;

// ── Errors ───────────────────────────────────────────────────────────────────

/// Why a BMP message could not be decoded.
///
/// Except where [`crate::codec`] reports it for the common header, a decode
/// error concerns one message only: the common header's length has already
/// delimited it, so the session can skip it and carry on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    /// The message ends before a field it must contain.
    Truncated {
        /// The field being read.
        field: &'static str,
        /// Bytes the field needs.
        needed: usize,
        /// Bytes left in the message.
        available: usize,
    },
    /// The common header's Version is not [`BMP_VERSION`].
    UnsupportedVersion(u8),
    /// The common header's Message Length is shorter than the header itself,
    /// or does not match the bytes supplied.
    InvalidLength(u32),
    /// A BGP PDU carried in the message did not decode.
    BgpPdu {
        /// Which PDU: `"sent OPEN"`, `"received OPEN"`, `"NOTIFICATION"`.
        field: &'static str,
        /// The session codec's description of the failure.
        detail: String,
    },
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated {
                field,
                needed,
                available,
            } => write!(
                f,
                "truncated {field}: need {needed} bytes, {available} available"
            ),
            Self::UnsupportedVersion(v) => {
                write!(f, "unsupported BMP version {v} (expected {BMP_VERSION})")
            }
            Self::InvalidLength(len) => write!(f, "invalid BMP message length {len}"),
            Self::BgpPdu { field, detail } => write!(f, "invalid {field} PDU: {detail}"),
        }
    }
}

impl std::error::Error for DecodeError {}

// ── Cursor ───────────────────────────────────────────────────────────────────

/// Reads big-endian fields from one message, never panicking on short input.
struct Cursor<'a> {
    data: &'a [u8],
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    fn remaining(&self) -> usize {
        self.data.len()
    }

    fn take(&mut self, n: usize, field: &'static str) -> Result<&'a [u8], DecodeError> {
        if self.data.len() < n {
            return Err(DecodeError::Truncated {
                field,
                needed: n,
                available: self.data.len(),
            });
        }
        let (head, tail) = self.data.split_at(n);
        self.data = tail;
        Ok(head)
    }

    fn rest(&mut self) -> &'a [u8] {
        std::mem::take(&mut self.data)
    }

    fn u8(&mut self, field: &'static str) -> Result<u8, DecodeError> {
        Ok(self.take(1, field)?[0])
    }

    fn u16(&mut self, field: &'static str) -> Result<u16, DecodeError> {
        let b = self.take(2, field)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn u32(&mut self, field: &'static str) -> Result<u32, DecodeError> {
        let b = self.take(4, field)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self, field: &'static str) -> Result<u64, DecodeError> {
        let b = self.take(8, field)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Ok(u64::from_be_bytes(a))
    }

    fn array16(&mut self, field: &'static str) -> Result<[u8; 16], DecodeError> {
        let b = self.take(16, field)?;
        let mut a = [0u8; 16];
        a.copy_from_slice(b);
        Ok(a)
    }

    /// One whole BGP PDU, delimited by the Length field of its own header.
    fn bgp_pdu(&mut self, field: &'static str) -> Result<&'a [u8], DecodeError> {
        let header = self
            .data
            .get(..BGP_HEADER_LEN)
            .ok_or(DecodeError::Truncated {
                field,
                needed: BGP_HEADER_LEN,
                available: self.data.len(),
            })?;
        let len = usize::from(u16::from_be_bytes([header[16], header[17]]));
        if len < BGP_HEADER_LEN {
            return Err(DecodeError::BgpPdu {
                field,
                detail: format!(
                    "BGP header length {len} is below the {BGP_HEADER_LEN}-byte minimum"
                ),
            });
        }
        self.take(len, field)
    }
}

// ── Common header ────────────────────────────────────────────────────────────

/// A BMP message type (RFC 7854 §4.1, §10.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MessageType {
    /// Type 0.
    RouteMonitoring,
    /// Type 1.
    StatisticsReport,
    /// Type 2.
    PeerDownNotification,
    /// Type 3.
    PeerUpNotification,
    /// Type 4.
    Initiation,
    /// Type 5.
    Termination,
    /// Type 6.
    RouteMirroring,
    /// Any other value. RFC 7854 §4.1: "A BMP implementation MUST ignore
    /// unrecognized message types upon receipt."
    Unknown(u8),
}

impl From<u8> for MessageType {
    fn from(v: u8) -> Self {
        match v {
            0 => Self::RouteMonitoring,
            1 => Self::StatisticsReport,
            2 => Self::PeerDownNotification,
            3 => Self::PeerUpNotification,
            4 => Self::Initiation,
            5 => Self::Termination,
            6 => Self::RouteMirroring,
            other => Self::Unknown(other),
        }
    }
}

impl From<MessageType> for u8 {
    fn from(v: MessageType) -> Self {
        match v {
            MessageType::RouteMonitoring => 0,
            MessageType::StatisticsReport => 1,
            MessageType::PeerDownNotification => 2,
            MessageType::PeerUpNotification => 3,
            MessageType::Initiation => 4,
            MessageType::Termination => 5,
            MessageType::RouteMirroring => 6,
            MessageType::Unknown(other) => other,
        }
    }
}

/// The common header that starts every BMP message (RFC 7854 §4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommonHeader {
    /// Always [`BMP_VERSION`] once decoded.
    pub version: u8,
    /// Length of the whole message, this header included.
    pub length: u32,
    /// What follows the header.
    pub message_type: MessageType,
}

impl CommonHeader {
    /// Decodes the first [`COMMON_HEADER_LEN`] bytes of `buf`.
    ///
    /// # Errors
    ///
    /// [`DecodeError::Truncated`] if `buf` is shorter than the header,
    /// [`DecodeError::UnsupportedVersion`] if the version is not 3 (versions
    /// 1 and 2 were drafts with a different layout, so nothing after the
    /// version octet can be trusted), and [`DecodeError::InvalidLength`] if
    /// the length is shorter than the header.
    pub fn decode(buf: &[u8]) -> Result<Self, DecodeError> {
        let mut cur = Cursor::new(buf);
        let version = cur.u8("common header")?;
        if version != BMP_VERSION {
            return Err(DecodeError::UnsupportedVersion(version));
        }
        let length = cur.u32("common header")?;
        let message_type = MessageType::from(cur.u8("common header")?);
        if (length as usize) < COMMON_HEADER_LEN {
            return Err(DecodeError::InvalidLength(length));
        }
        Ok(Self {
            version,
            length,
            message_type,
        })
    }
}

// ── Per-peer header ──────────────────────────────────────────────────────────

/// The Peer Type of a per-peer header (RFC 7854 §4.2, RFC 9069 §4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PeerType {
    /// Type 0: Global Instance Peer.
    Global,
    /// Type 1: RD Instance Peer.
    RouteDistinguisher,
    /// Type 2: Local Instance Peer.
    LocalInstance,
    /// Type 3: Loc-RIB Instance Peer (RFC 9069).
    LocRib,
    /// Any other value. Peer Flags are defined per peer type (RFC 9069
    /// §4.2 redefines them for type 3), so for an unknown type the flags
    /// and the address cannot be interpreted.
    Unknown(u8),
}

impl From<u8> for PeerType {
    fn from(v: u8) -> Self {
        match v {
            0 => Self::Global,
            1 => Self::RouteDistinguisher,
            2 => Self::LocalInstance,
            3 => Self::LocRib,
            other => Self::Unknown(other),
        }
    }
}

impl From<PeerType> for u8 {
    fn from(v: PeerType) -> Self {
        match v {
            PeerType::Global => 0,
            PeerType::RouteDistinguisher => 1,
            PeerType::LocalInstance => 2,
            PeerType::LocRib => 3,
            PeerType::Unknown(other) => other,
        }
    }
}

/// RFC 7854 §4.2 V flag: the peer address is IPv6.
const FLAG_V: u8 = 0x80;
/// RFC 7854 §4.2 L flag: post-policy.
const FLAG_L: u8 = 0x40;
/// RFC 7854 §4.2 A flag: legacy two-octet `AS_PATH`.
const FLAG_A: u8 = 0x20;
/// RFC 8671 §4 O flag: Adj-RIB-Out.
const FLAG_O: u8 = 0x10;
/// RFC 9069 §4.2 F flag (Loc-RIB Instance Peer only): the Loc-RIB is filtered.
const FLAG_F: u8 = 0x80;

/// The per-peer header (RFC 7854 §4.2) that follows the common header of
/// Route Monitoring, Statistics Report, Peer Up, Peer Down and Route
/// Mirroring messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PerPeerHeader {
    /// Which kind of peer; decides how [`Self::flags`] and the address read.
    pub peer_type: PeerType,
    /// The Peer Flags octet as received, reserved bits included. Use the
    /// accessors, which apply the definitions for [`Self::peer_type`] and
    /// ignore reserved bits (RFC 7854 §4.2: "their values MUST be ignored on
    /// receipt").
    pub flags: u8,
    /// The Peer Distinguisher: zero for a Global Instance Peer, the RD for
    /// an RD Instance Peer, a locally defined value otherwise.
    pub distinguisher: u64,
    /// The Peer Address field, all 16 bytes as received.
    pub address_bytes: [u8; 16],
    /// Peer AS (a two-octet AS is zero-padded, RFC 7854 §4.2).
    pub peer_as: u32,
    /// Peer BGP ID.
    pub bgp_id: Ipv4Addr,
    /// Seconds since the Unix epoch; zero means "unavailable" (§4.2).
    pub timestamp_secs: u32,
    /// Microseconds within [`Self::timestamp_secs`].
    pub timestamp_micros: u32,
}

impl PerPeerHeader {
    fn decode(cur: &mut Cursor<'_>) -> Result<Self, DecodeError> {
        const F: &str = "per-peer header";
        if cur.remaining() < PER_PEER_HEADER_LEN {
            return Err(DecodeError::Truncated {
                field: F,
                needed: PER_PEER_HEADER_LEN,
                available: cur.remaining(),
            });
        }
        Ok(Self {
            peer_type: PeerType::from(cur.u8(F)?),
            flags: cur.u8(F)?,
            distinguisher: cur.u64(F)?,
            address_bytes: cur.array16(F)?,
            peer_as: cur.u32(F)?,
            bgp_id: Ipv4Addr::from(cur.u32(F)?),
            timestamp_secs: cur.u32(F)?,
            timestamp_micros: cur.u32(F)?,
        })
    }

    /// The header of the emulated peer that stands for the global instance's
    /// Loc-RIB (RFC 9069 §5.1): Peer Type 3, everything zero but the router's
    /// own AS number and BGP Identifier, and no flag, so not filtered (F).
    /// `time` is when the routes were installed, `None` if it is not known.
    #[must_use]
    pub fn loc_rib(local_as: u32, bgp_id: Ipv4Addr, time: Option<SystemTime>) -> Self {
        Self {
            peer_type: PeerType::LocRib,
            ..Self::global(Ipv4Addr::UNSPECIFIED.into(), local_as, bgp_id, time)
        }
    }

    /// The header for a peer in the global routing instance (Peer Type 0),
    /// with no flag but V set. `time` is `None` if it is not known.
    #[must_use]
    pub fn global(
        address: IpAddr,
        peer_as: u32,
        bgp_id: Ipv4Addr,
        time: Option<SystemTime>,
    ) -> Self {
        // 0 is "the time is unavailable" (§4.2), which a clock before 1970 or
        // past the field's end in 2106 also comes to.
        let since_epoch = time
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .filter(|d| u32::try_from(d.as_secs()).is_ok())
            .unwrap_or_default();
        Self {
            peer_type: PeerType::Global,
            flags: if address.is_ipv6() { FLAG_V } else { 0 },
            distinguisher: 0,
            address_bytes: encode_address(address),
            peer_as,
            bgp_id,
            timestamp_secs: u32::try_from(since_epoch.as_secs()).unwrap_or(0),
            timestamp_micros: since_epoch.subsec_micros(),
        }
    }

    /// Whether the peer types RFC 7854 defines (0–2) govern the flags: V, L,
    /// A and (RFC 8671) O.
    fn has_rfc7854_flags(&self) -> bool {
        matches!(
            self.peer_type,
            PeerType::Global | PeerType::RouteDistinguisher | PeerType::LocalInstance
        )
    }

    /// The V flag: the peer address is IPv6. Defined for peer types 0–2
    /// only; RFC 9069 §5.1: "The V flag is not applicable with the Loc-RIB
    /// Instance Peer Type".
    #[must_use]
    pub fn is_ipv6(&self) -> bool {
        self.has_rfc7854_flags() && self.flags & FLAG_V != 0
    }

    /// The L flag: the message reflects post-policy state (RFC 7854 §4.2).
    /// Peer types 0–2 only.
    #[must_use]
    pub fn is_post_policy(&self) -> bool {
        self.has_rfc7854_flags() && self.flags & FLAG_L != 0
    }

    /// The A flag: the carried UPDATE uses two-octet `AS_PATH` encoding
    /// (RFC 7854 §4.2). Peer types 0–2 only: RFC 9069 §5.4.1 makes Loc-RIB
    /// monitoring always four-octet.
    #[must_use]
    pub fn is_legacy_as_path(&self) -> bool {
        self.has_rfc7854_flags() && self.flags & FLAG_A != 0
    }

    /// The O flag: the message reflects the Adj-RIB-Out (RFC 8671 §4).
    /// Peer types 0–2 only.
    #[must_use]
    pub fn is_adj_rib_out(&self) -> bool {
        self.has_rfc7854_flags() && self.flags & FLAG_O != 0
    }

    /// The F flag: the Loc-RIB is filtered (RFC 9069 §4.2). Loc-RIB
    /// Instance Peers only, where it occupies the bit the V flag uses for
    /// other peer types.
    #[must_use]
    pub fn is_filtered_loc_rib(&self) -> bool {
        self.peer_type == PeerType::LocRib && self.flags & FLAG_F != 0
    }

    /// The peer address, read per the V flag: an IPv4 address is "4 bytes
    /// long ... (with the 12 most significant bytes zero-filled)" (RFC 7854
    /// §4.2), so it is the last four bytes.
    ///
    /// `None` for a Loc-RIB Instance Peer, whose address is "Zero-filled.
    /// The remote peer address is not applicable" (RFC 9069 §5.1), and for
    /// an unknown peer type, whose flags cannot be read.
    #[must_use]
    pub fn address(&self) -> Option<IpAddr> {
        if !self.has_rfc7854_flags() {
            return None;
        }
        Some(decode_address(self.address_bytes, self.is_ipv6()))
    }
}

/// "4 bytes long if an IPv4 address is carried in this field (with the 12 most
/// significant bytes zero-filled)" (RFC 7854 §4.2).
pub(crate) fn encode_address(address: IpAddr) -> [u8; 16] {
    match address {
        IpAddr::V4(v4) => {
            let mut bytes = [0; 16];
            bytes[12..].copy_from_slice(&v4.octets());
            bytes
        }
        IpAddr::V6(v6) => v6.octets(),
    }
}

fn decode_address(bytes: [u8; 16], ipv6: bool) -> IpAddr {
    if ipv6 {
        IpAddr::V6(Ipv6Addr::from(bytes))
    } else {
        IpAddr::V4(Ipv4Addr::new(bytes[12], bytes[13], bytes[14], bytes[15]))
    }
}

// ── Information TLVs ─────────────────────────────────────────────────────────

/// One TLV of an Initiation, Termination, Peer Up or Peer Down (reason 6)
/// message: a two-byte type, a two-byte length, the value.
///
/// The value is kept as received; the meaning of `kind` depends on the
/// message (RFC 9736 §3 gives Peer Up its own namespace), so the typed
/// accessors live on each message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InfoTlv {
    /// Information Type.
    pub kind: u16,
    /// Information, exactly as received.
    pub value: Vec<u8>,
}

impl InfoTlv {
    /// The value as UTF-8, with any invalid sequence replaced rather than
    /// refused: these are free-form strings for display (RFC 9736 §2).
    #[must_use]
    pub fn as_text(&self) -> String {
        String::from_utf8_lossy(&self.value).into_owned()
    }
}

fn decode_tlvs(cur: &mut Cursor<'_>, field: &'static str) -> Result<Vec<InfoTlv>, DecodeError> {
    let mut tlvs = Vec::new();
    while cur.remaining() > 0 {
        let kind = cur.u16(field)?;
        let len = usize::from(cur.u16(field)?);
        let value = cur.take(len, field)?.to_vec();
        tlvs.push(InfoTlv { kind, value });
    }
    Ok(tlvs)
}

/// Every TLV of `kind`, as text, in the order received.
fn texts(tlvs: &[InfoTlv], kind: u16) -> impl Iterator<Item = String> + '_ {
    tlvs.iter()
        .filter(move |t| t.kind == kind)
        .map(InfoTlv::as_text)
}

// ── Initiation ───────────────────────────────────────────────────────────────

/// Initiation Information TLV type 0: String (RFC 7854 §4.4, RFC 9736 §3.1).
pub const INIT_TLV_STRING: u16 = 0;
/// Initiation Information TLV type 1: sysDescr.
pub const INIT_TLV_SYS_DESCR: u16 = 1;
/// Initiation Information TLV type 2: sysName.
pub const INIT_TLV_SYS_NAME: u16 = 2;

/// An Initiation message (RFC 7854 §4.3): who the monitored router is.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Initiation {
    /// Every Information TLV, in the order received.
    pub tlvs: Vec<InfoTlv>,
}

impl Initiation {
    /// The sysDescr TLV. RFC 7854 §4.3 says it "MUST be sent", and only the
    /// String TLV "MAY be included multiple times"; if a router repeats it
    /// anyway, the first is returned and all remain in [`Self::tlvs`]
    /// (differing values are reported by the monitor as
    /// `Anomaly::ConflictingInitiation`). `None` if the router left it out.
    #[must_use]
    pub fn sys_descr(&self) -> Option<String> {
        texts(&self.tlvs, INIT_TLV_SYS_DESCR).next()
    }

    /// The sysName TLV, chosen as [`Self::sys_descr`] is.
    #[must_use]
    pub fn sys_name(&self) -> Option<String> {
        texts(&self.tlvs, INIT_TLV_SYS_NAME).next()
    }

    /// The TLV types among sysDescr and sysName that this Initiation carries
    /// more than once with differing values, and those values in order.
    #[must_use]
    pub fn conflicting(&self) -> Vec<(u16, Vec<String>)> {
        [INIT_TLV_SYS_DESCR, INIT_TLV_SYS_NAME]
            .into_iter()
            .filter_map(|kind| {
                let values: Vec<String> = texts(&self.tlvs, kind).collect();
                values
                    .iter()
                    .any(|v| *v != values[0])
                    .then_some((kind, values))
            })
            .collect()
    }

    /// Every String TLV, in order: "If multiple strings are included, their
    /// ordering MUST be preserved when they are reported" (RFC 7854 §4.4).
    #[must_use]
    pub fn strings(&self) -> Vec<String> {
        texts(&self.tlvs, INIT_TLV_STRING).collect()
    }
}

// ── Termination ──────────────────────────────────────────────────────────────

/// Termination TLV type 0: String (RFC 7854 §4.5).
pub const TERM_TLV_STRING: u16 = 0;
/// Termination TLV type 1: Reason.
pub const TERM_TLV_REASON: u16 = 1;

/// A Termination reason code (RFC 7854 §4.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminationReason {
    /// 0: Session administratively closed; it might be re-initiated.
    AdministrativelyClosed,
    /// 1: Unspecified reason.
    Unspecified,
    /// 2: Out of resources.
    OutOfResources,
    /// 3: Redundant connection.
    RedundantConnection,
    /// 4: Session permanently administratively closed; the station "should
    /// reduce (potentially to 0) the rate at which it attempts reconnection".
    PermanentlyAdministrativelyClosed,
    /// Any other code.
    Unknown(u16),
}

impl From<u16> for TerminationReason {
    fn from(v: u16) -> Self {
        match v {
            0 => Self::AdministrativelyClosed,
            1 => Self::Unspecified,
            2 => Self::OutOfResources,
            3 => Self::RedundantConnection,
            4 => Self::PermanentlyAdministrativelyClosed,
            other => Self::Unknown(other),
        }
    }
}

impl From<TerminationReason> for u16 {
    fn from(v: TerminationReason) -> Self {
        match v {
            TerminationReason::AdministrativelyClosed => 0,
            TerminationReason::Unspecified => 1,
            TerminationReason::OutOfResources => 2,
            TerminationReason::RedundantConnection => 3,
            TerminationReason::PermanentlyAdministrativelyClosed => 4,
            TerminationReason::Unknown(other) => other,
        }
    }
}

/// A Termination message (RFC 7854 §4.5).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Termination {
    /// Every TLV, in the order received.
    pub tlvs: Vec<InfoTlv>,
}

impl Termination {
    /// The Reason TLV, whose "Inclusion ... is REQUIRED". The first is used
    /// if several are sent. `None` if none is present or its value is not
    /// the defined two bytes: the session still ends, as §4.5 requires
    /// whatever the message holds.
    #[must_use]
    pub fn reason(&self) -> Option<TerminationReason> {
        self.tlvs
            .iter()
            .find(|t| t.kind == TERM_TLV_REASON)
            .and_then(|t| <[u8; 2]>::try_from(t.value.as_slice()).ok())
            .map(|b| TerminationReason::from(u16::from_be_bytes(b)))
    }

    /// Every String TLV, in order.
    #[must_use]
    pub fn strings(&self) -> Vec<String> {
        texts(&self.tlvs, TERM_TLV_STRING).collect()
    }
}

// ── Peer Up ──────────────────────────────────────────────────────────────────

/// Peer Up Information TLV type 0: String (RFC 9736 §3.3).
pub const PEER_UP_TLV_STRING: u16 = 0;
/// Peer Up Information TLV type 3: VRF/Table Name (RFC 9069 §5.2.1).
pub const PEER_UP_TLV_VRF_TABLE_NAME: u16 = 3;
/// Peer Up Information TLV type 4: Admin Label (RFC 8671 §6.3.1).
pub const PEER_UP_TLV_ADMIN_LABEL: u16 = 4;

/// A Peer Up Notification (RFC 7854 §4.10).
#[derive(Debug, Clone, PartialEq)]
pub struct PeerUp {
    /// Which peer came up.
    pub peer: PerPeerHeader,
    /// The router's address on the peering session: 16 bytes, read per the
    /// per-peer header's V flag like the peer address. Zero for a Loc-RIB
    /// Instance Peer (RFC 9069 §5.2).
    pub local_address: IpAddr,
    /// The router's TCP port, or 0 if no TCP session exists (§8.2).
    pub local_port: u16,
    /// The peer's TCP port, or 0 if no TCP session exists.
    pub remote_port: u16,
    /// The OPEN the router sent to the peer.
    pub sent_open: OpenMessage,
    /// The OPEN the router received from the peer.
    pub received_open: OpenMessage,
    /// Peer Up Information TLVs (RFC 9736 §3.3), in the order received.
    pub information: Vec<InfoTlv>,
}

impl PeerUp {
    /// Every String TLV, in order (RFC 9736 §3.3).
    #[must_use]
    pub fn strings(&self) -> Vec<String> {
        texts(&self.information, PEER_UP_TLV_STRING).collect()
    }

    /// Every VRF/Table Name TLV, in order. RFC 9069 §5.2.1: "A BMP receiver
    /// should append multiple TLVs of the same type to a set ... their
    /// ordering MUST be preserved".
    #[must_use]
    pub fn table_names(&self) -> Vec<String> {
        texts(&self.information, PEER_UP_TLV_VRF_TABLE_NAME).collect()
    }

    /// Every Admin Label TLV, in order. RFC 8671 §6.3.1: "the BMP receiver
    /// MUST preserve their order."
    #[must_use]
    pub fn admin_labels(&self) -> Vec<String> {
        texts(&self.information, PEER_UP_TLV_ADMIN_LABEL).collect()
    }
}

fn decode_open(pdu: &[u8], field: &'static str) -> Result<OpenMessage, DecodeError> {
    match BgpMessage::decode(pdu) {
        Ok(BgpMessage::Open(open)) => Ok(open),
        Ok(other) => Err(DecodeError::BgpPdu {
            field,
            detail: format!("BGP message type {} is not OPEN", other.type_code()),
        }),
        Err(e) => Err(DecodeError::BgpPdu {
            field,
            detail: e.to_string(),
        }),
    }
}

fn decode_peer_up(peer: PerPeerHeader, cur: &mut Cursor<'_>) -> Result<PeerUp, DecodeError> {
    const F: &str = "Peer Up";
    let local_address = decode_address(cur.array16(F)?, peer.is_ipv6());
    let local_port = cur.u16(F)?;
    let remote_port = cur.u16(F)?;
    let sent_open = decode_open(cur.bgp_pdu("sent OPEN")?, "sent OPEN")?;
    let received_open = decode_open(cur.bgp_pdu("received OPEN")?, "received OPEN")?;
    // RFC 7854 §4.10: "Its presence or absence can be inferred by
    // inspection of the Message Length in the common header."
    let information = decode_tlvs(cur, "Peer Up Information TLV")?;
    Ok(PeerUp {
        peer,
        local_address,
        local_port,
        remote_port,
        sent_open,
        received_open,
        information,
    })
}

// ── Peer Down ────────────────────────────────────────────────────────────────

/// A BGP NOTIFICATION carried by a Peer Down: the bytes as received, and the
/// decoded message if the session codec could read them.
///
/// Kept even when it does not decode: the Peer Down still means the peer is
/// down (RFC 7854 §4.9), and an unreadable NOTIFICATION must not stop its
/// routes from being withdrawn.
#[derive(Debug, Clone, PartialEq)]
pub struct CarriedNotification {
    /// The whole BGP PDU, header included.
    pub raw: Vec<u8>,
    /// The NOTIFICATION, or `None` if `raw` is not one.
    pub decoded: Option<NotificationMessage>,
}

impl CarriedNotification {
    fn new(raw: &[u8]) -> Self {
        let decoded = match BgpMessage::decode(raw) {
            Ok(BgpMessage::Notification(n)) => Some(n),
            _ => None,
        };
        Self {
            raw: raw.to_vec(),
            decoded,
        }
    }
}

/// Why a peer went down (RFC 7854 §4.9, RFC 9069 §5.3).
#[derive(Debug, Clone, PartialEq)]
pub enum PeerDownReason {
    /// Reason 1: the router closed the session and sent this NOTIFICATION.
    LocalNotification(CarriedNotification),
    /// Reason 2: the router closed the session without a NOTIFICATION, on
    /// this FSM event (RFC 4271 §8.1; 0 means none is defined).
    LocalNoNotification {
        /// The FSM Event code.
        fsm_event: u16,
    },
    /// Reason 3: the peer closed the session with this NOTIFICATION.
    RemoteNotification(CarriedNotification),
    /// Reason 4: the peer closed the session without a NOTIFICATION.
    RemoteNoNotification,
    /// Reason 5: the router will no longer send information for this peer,
    /// for configuration reasons.
    Deconfigured,
    /// Reason 6 (RFC 9069 §5.3): a Loc-RIB Instance Peer went down; TLVs
    /// (type 3, VRF/Table Name) follow.
    LocRibDown {
        /// The TLVs, in order.
        tlvs: Vec<InfoTlv>,
    },
    /// A reason this crate does not define, or one whose data does not have
    /// the defined form. The peer is still down.
    Other {
        /// The Reason octet.
        reason: u8,
        /// The data after it.
        data: Vec<u8>,
    },
}

impl PeerDownReason {
    fn decode(cur: &mut Cursor<'_>) -> Result<Self, DecodeError> {
        let reason = cur.u8("Peer Down reason")?;
        let data = cur.rest();
        Ok(match reason {
            1 if !data.is_empty() => Self::LocalNotification(CarriedNotification::new(data)),
            3 if !data.is_empty() => Self::RemoteNotification(CarriedNotification::new(data)),
            2 if data.len() == 2 => Self::LocalNoNotification {
                fsm_event: u16::from_be_bytes([data[0], data[1]]),
            },
            // "Data (present if Reason = 1, 2 or 3)": anything after reasons
            // 4 and 5 is not part of the definition and is ignored.
            4 => Self::RemoteNoNotification,
            5 => Self::Deconfigured,
            6 => match decode_tlvs(&mut Cursor::new(data), "Peer Down TLV") {
                Ok(tlvs) => Self::LocRibDown { tlvs },
                Err(_) => Self::Other {
                    reason,
                    data: data.to_vec(),
                },
            },
            _ => Self::Other {
                reason,
                data: data.to_vec(),
            },
        })
    }
}

// ── Statistics Report ────────────────────────────────────────────────────────

/// A statistic's value (RFC 7854 §4.8, RFC 8671 §6.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatValue {
    /// A 32-bit counter: monotonically increasing, wrapping at 2^32.
    Counter(u32),
    /// A 64-bit gauge.
    Gauge(u64),
    /// A 64-bit gauge for one address family.
    AfiSafiGauge {
        /// The family counted.
        afi_safi: AfiSafi,
        /// The count.
        value: u64,
    },
    /// A type this crate does not define, or a defined type whose length is
    /// not the defined one. RFC 7854 §4.8: "A BMP implementation MUST ignore
    /// unrecognized stat types on receipt, and likewise MUST ignore
    /// unexpected data in the Stat Data field." The bytes are kept for
    /// display; no number is read from them.
    Uninterpreted(Vec<u8>),
}

/// One statistic of a Statistics Report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stat {
    /// The Stat Type (see [`stat_type`]).
    pub stat_type: u16,
    /// Its value.
    pub value: StatValue,
}

/// Stat Type codes (RFC 7854 §4.8; 14–17 from RFC 8671 §6.2).
pub mod stat_type {
    /// Prefixes rejected by inbound policy (counter).
    pub const REJECTED_PREFIXES: u16 = 0;
    /// Known duplicate prefix advertisements (counter).
    pub const DUPLICATE_ADVERTISEMENTS: u16 = 1;
    /// Known duplicate withdraws (counter).
    pub const DUPLICATE_WITHDRAWS: u16 = 2;
    /// Updates invalidated by a `CLUSTER_LIST` loop (counter).
    pub const CLUSTER_LIST_LOOP: u16 = 3;
    /// Updates invalidated by an `AS_PATH` loop (counter).
    pub const AS_PATH_LOOP: u16 = 4;
    /// Updates invalidated by `ORIGINATOR_ID` (counter).
    pub const ORIGINATOR_ID: u16 = 5;
    /// Updates invalidated by an `AS_CONFED` loop (counter).
    pub const AS_CONFED_LOOP: u16 = 6;
    /// Routes in Adj-RIBs-In (gauge).
    pub const ADJ_RIB_IN_ROUTES: u16 = 7;
    /// Routes in Loc-RIB (gauge).
    pub const LOC_RIB_ROUTES: u16 = 8;
    /// Routes in per-AFI/SAFI Adj-RIB-In.
    pub const PER_AFI_SAFI_ADJ_RIB_IN_ROUTES: u16 = 9;
    /// Routes in per-AFI/SAFI Loc-RIB.
    pub const PER_AFI_SAFI_LOC_RIB_ROUTES: u16 = 10;
    /// Updates subjected to treat-as-withdraw (counter).
    pub const TREAT_AS_WITHDRAW_UPDATES: u16 = 11;
    /// Prefixes subjected to treat-as-withdraw (counter).
    pub const TREAT_AS_WITHDRAW_PREFIXES: u16 = 12;
    /// Duplicate update messages received (counter).
    pub const DUPLICATE_UPDATES: u16 = 13;
    /// Routes in pre-policy Adj-RIB-Out (gauge, RFC 8671).
    pub const PRE_POLICY_ADJ_RIB_OUT_ROUTES: u16 = 14;
    /// Routes in post-policy Adj-RIB-Out (gauge, RFC 8671).
    pub const POST_POLICY_ADJ_RIB_OUT_ROUTES: u16 = 15;
    /// Routes in per-AFI/SAFI pre-policy Adj-RIB-Out (RFC 8671).
    pub const PER_AFI_SAFI_PRE_POLICY_ADJ_RIB_OUT_ROUTES: u16 = 16;
    /// Routes in per-AFI/SAFI post-policy Adj-RIB-Out (RFC 8671).
    pub const PER_AFI_SAFI_POST_POLICY_ADJ_RIB_OUT_ROUTES: u16 = 17;
}

fn decode_stat_value(stat_type: u16, data: &[u8]) -> StatValue {
    let uninterpreted = || StatValue::Uninterpreted(data.to_vec());
    match stat_type {
        0..=6 | 11..=13 => <[u8; 4]>::try_from(data).map_or_else(
            |_| uninterpreted(),
            |b| StatValue::Counter(u32::from_be_bytes(b)),
        ),
        7 | 8 | 14 | 15 => <[u8; 8]>::try_from(data).map_or_else(
            |_| uninterpreted(),
            |b| StatValue::Gauge(u64::from_be_bytes(b)),
        ),
        9 | 10 | 16 | 17 if data.len() == 11 => {
            let afi = Afi::new(u16::from_be_bytes([data[0], data[1]]));
            let safi = Safi::new(data[2]);
            let mut v = [0u8; 8];
            v.copy_from_slice(&data[3..]);
            StatValue::AfiSafiGauge {
                afi_safi: AfiSafi::new(afi, safi),
                value: u64::from_be_bytes(v),
            }
        }
        _ => uninterpreted(),
    }
}

fn decode_stats(cur: &mut Cursor<'_>) -> Result<Vec<Stat>, DecodeError> {
    const F: &str = "Statistics Report";
    let count = cur.u32(F)?;
    // `count` is untrusted: never reserve more entries than the bytes left
    // could hold (each is at least four bytes).
    let mut stats = Vec::with_capacity((count as usize).min(cur.remaining() / 4));
    for _ in 0..count {
        let stat_type = cur.u16(F)?;
        let len = usize::from(cur.u16(F)?);
        let data = cur.take(len, F)?;
        stats.push(Stat {
            stat_type,
            value: decode_stat_value(stat_type, data),
        });
    }
    // Bytes after the counted stats are ignored, as "unexpected data" is.
    Ok(stats)
}

// ── Route Mirroring ──────────────────────────────────────────────────────────

/// One TLV of a Route Mirroring message (RFC 7854 §4.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MirrorTlv {
    /// Type 0: a BGP PDU, exactly as the router received it. It may be any
    /// message type and may be malformed (that is one reason to mirror it),
    /// so it is kept undecoded.
    BgpMessage(Vec<u8>),
    /// Type 1, code 0: the BGP Message TLV holds an errored PDU that was
    /// treated-as-withdraw (RFC 7606).
    ErroredPdu,
    /// Type 1, code 1: one or more messages may have been lost.
    MessagesLost,
    /// Type 1 with another code, or a type-1 value that is not two bytes.
    Information(Vec<u8>),
    /// Any other TLV type.
    Unknown {
        /// The TLV type.
        kind: u16,
        /// Its value.
        value: Vec<u8>,
    },
}

fn decode_mirror_tlvs(cur: &mut Cursor<'_>) -> Result<Vec<MirrorTlv>, DecodeError> {
    Ok(decode_tlvs(cur, "Route Mirroring TLV")?
        .into_iter()
        .map(|InfoTlv { kind, value }| match (kind, value.as_slice()) {
            (0, _) => MirrorTlv::BgpMessage(value),
            (1, [0, 0]) => MirrorTlv::ErroredPdu,
            (1, [0, 1]) => MirrorTlv::MessagesLost,
            (1, _) => MirrorTlv::Information(value),
            _ => MirrorTlv::Unknown { kind, value },
        })
        .collect())
}

// ── Messages ─────────────────────────────────────────────────────────────────

/// A decoded BMP message.
#[derive(Debug, Clone, PartialEq)]
pub enum BmpMessage {
    /// Type 0 (RFC 7854 §4.6): a BGP UPDATE for one peer's RIB.
    ///
    /// The UPDATE stays as bytes here because decoding it needs per-peer
    /// context — the A flag and the capabilities from the peer's Peer Up —
    /// which [`crate::monitor::RouterMonitor`] holds.
    RouteMonitoring {
        /// Which peer and which RIB (L and O flags).
        peer: PerPeerHeader,
        /// The BGP UPDATE PDU, header included.
        update: Vec<u8>,
    },
    /// Type 1 (§4.8).
    StatisticsReport {
        /// Which peer.
        peer: PerPeerHeader,
        /// The statistics, in the order received.
        stats: Vec<Stat>,
    },
    /// Type 2 (§4.9).
    PeerDown {
        /// Which peer.
        peer: PerPeerHeader,
        /// Why.
        reason: PeerDownReason,
    },
    /// Type 3 (§4.10).
    PeerUp(Box<PeerUp>),
    /// Type 4 (§4.3).
    Initiation(Initiation),
    /// Type 5 (§4.5).
    Termination(Termination),
    /// Type 6 (§4.7).
    RouteMirroring {
        /// Which peer.
        peer: PerPeerHeader,
        /// The TLVs, in order.
        tlvs: Vec<MirrorTlv>,
    },
    /// A message type this crate does not define; ignored, as RFC 7854 §4.1
    /// requires.
    Unknown {
        /// The Message Type octet.
        message_type: u8,
    },
}

impl BmpMessage {
    /// Decodes one complete BMP message: the common header and exactly
    /// `length` bytes in all.
    ///
    /// # Errors
    ///
    /// [`DecodeError`] if the header is invalid, `buf` is not exactly the
    /// length the header states, or the body is malformed.
    pub fn decode(buf: &[u8]) -> Result<Self, DecodeError> {
        let header = CommonHeader::decode(buf)?;
        if header.length as usize != buf.len() {
            return Err(DecodeError::InvalidLength(header.length));
        }
        let mut cur = Cursor::new(&buf[COMMON_HEADER_LEN..]);
        Ok(match header.message_type {
            MessageType::RouteMonitoring => {
                let peer = PerPeerHeader::decode(&mut cur)?;
                // "Following the common BMP header and per-peer header is a
                // BGP Update PDU" (§4.6): one PDU, filling the message.
                let update = cur.rest().to_vec();
                if update.is_empty() {
                    return Err(DecodeError::Truncated {
                        field: "Route Monitoring UPDATE",
                        needed: BGP_HEADER_LEN,
                        available: 0,
                    });
                }
                Self::RouteMonitoring { peer, update }
            }
            MessageType::StatisticsReport => {
                let peer = PerPeerHeader::decode(&mut cur)?;
                Self::StatisticsReport {
                    peer,
                    stats: decode_stats(&mut cur)?,
                }
            }
            MessageType::PeerDownNotification => {
                let peer = PerPeerHeader::decode(&mut cur)?;
                Self::PeerDown {
                    peer,
                    reason: PeerDownReason::decode(&mut cur)?,
                }
            }
            MessageType::PeerUpNotification => {
                let peer = PerPeerHeader::decode(&mut cur)?;
                Self::PeerUp(Box::new(decode_peer_up(peer, &mut cur)?))
            }
            MessageType::Initiation => Self::Initiation(Initiation {
                tlvs: decode_tlvs(&mut cur, "Initiation TLV")?,
            }),
            MessageType::Termination => Self::Termination(Termination {
                tlvs: decode_tlvs(&mut cur, "Termination TLV")?,
            }),
            MessageType::RouteMirroring => {
                let peer = PerPeerHeader::decode(&mut cur)?;
                Self::RouteMirroring {
                    peer,
                    tlvs: decode_mirror_tlvs(&mut cur)?,
                }
            }
            MessageType::Unknown(message_type) => Self::Unknown { message_type },
        })
    }
}
