//! How a peer's session treats the `NEXT_HOP` of what it is sent, as pure
//! values.
//!
//! Two settings decide it: `next_hop_self` (iBGP and confederation peers) and
//! [`OriginatedNextHop`] (every peer type). They are kept together in
//! [`NextHopTreatment`] so an outbound transform takes one value, and the
//! rule for a route this speaker originated lives in one place.
//!
//! RFC 4271 §5.1.3 gives the defaults, which are all `SHOULD`: toward an
//! external peer the speaker's own address, toward an internal one the next
//! hop it was given. [`OriginatedNextHop::Preserve`] is a configured
//! departure from the external default (a "third party" next hop is allowed
//! only "provided that peer X shares a common subnet with this address", and
//! this daemon does not know the peer's subnets), so it is documented as a
//! deviation, not as something the RFC authorises. The one `SHALL NOT` in the
//! section, "A route originated by a BGP speaker SHALL NOT be advertised to a
//! peer using an address of that peer as `NEXT_HOP`", binds both settings; the
//! daemon enforces it after this transform (`egress::originated_next_hop`).

use std::fmt;
use std::str::FromStr;

use pathvector_types::PeerType;

/// What a session does with the `NEXT_HOP` of a route this speaker originated.
///
/// Per peer and per address family.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum OriginatedNextHop {
    /// The conventional behaviour (RFC 4271 §5.1.3): toward an external peer
    /// the speaker's own session address; toward an internal one the given
    /// next hop, or the speaker's own where `next_hop_self` applies.
    #[default]
    Rewrite,
    /// The next hop the route was originated with is advertised unchanged to
    /// this peer, whatever its type and `next_hop_self`. A deviation from the
    /// RFC 4271 §5.1.3 default toward an external peer.
    Preserve,
}

impl OriginatedNextHop {
    /// The spelling used in configuration and on the command line.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rewrite => "rewrite",
            Self::Preserve => "preserve",
        }
    }
}

impl fmt::Display for OriginatedNextHop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The text is not `rewrite` or `preserve`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseOriginatedNextHopError(String);

impl fmt::Display for ParseOriginatedNextHopError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "'{}' is not an originated next-hop mode: use \"rewrite\" or \"preserve\"",
            self.0
        )
    }
}

impl std::error::Error for ParseOriginatedNextHopError {}

impl FromStr for OriginatedNextHop {
    type Err = ParseOriginatedNextHopError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "rewrite" => Ok(Self::Rewrite),
            "preserve" => Ok(Self::Preserve),
            other => Err(ParseOriginatedNextHopError(other.to_owned())),
        }
    }
}

/// How one session, for one address family, treats the `NEXT_HOP` of what it
/// is sent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NextHopTreatment {
    self_address: bool,
    originated: OriginatedNextHop,
}

impl NextHopTreatment {
    /// The defaults: nothing forced on internal peers, originated routes
    /// rewritten toward external ones.
    pub const DEFAULT: Self = Self {
        self_address: false,
        originated: OriginatedNextHop::Rewrite,
    };

    /// `next_hop_self` and the originated-route setting for one session.
    #[must_use]
    pub const fn new(next_hop_self: bool, originated: OriginatedNextHop) -> Self {
        Self {
            self_address: next_hop_self,
            originated,
        }
    }

    /// Whether `next_hop_self` is set (it only acts on internal and
    /// confederation peers).
    #[must_use]
    pub const fn next_hop_self(self) -> bool {
        self.self_address
    }

    /// The originated-route setting.
    #[must_use]
    pub const fn originated(self) -> OriginatedNextHop {
        self.originated
    }

    /// Whether a route of origin `source` keeps its next hop whatever else the
    /// session would do: it was originated here and the session preserves.
    #[must_use]
    pub fn keeps_next_hop(self, source: PeerType) -> bool {
        source == PeerType::Local && self.originated == OriginatedNextHop::Preserve
    }
}

/// `next_hop_self` alone, for callers and tests that have no originated-route
/// setting. It always rewrites originated routes, so a daemon path must not
/// rely on it: `pathvectord`'s propagation takes a `NextHopTreatment`, built
/// from the peer's settings, not a `bool` (#405).
impl From<bool> for NextHopTreatment {
    fn from(next_hop_self: bool) -> Self {
        Self::new(next_hop_self, OriginatedNextHop::Rewrite)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_is_the_conventional_rewrite() {
        assert_eq!(OriginatedNextHop::default(), OriginatedNextHop::Rewrite);
        assert_eq!(NextHopTreatment::default(), NextHopTreatment::DEFAULT);
        assert!(!NextHopTreatment::DEFAULT.keeps_next_hop(PeerType::Local));
    }

    #[test]
    fn spellings_round_trip_and_nothing_else_parses() {
        for mode in [OriginatedNextHop::Rewrite, OriginatedNextHop::Preserve] {
            assert_eq!(mode.to_string().parse(), Ok(mode));
        }
        for text in ["", "Preserve", "keep", "true", " rewrite", "preserve "] {
            assert!(text.parse::<OriginatedNextHop>().is_err(), "{text:?}");
        }
    }

    /// Only a route originated here, and only under `preserve`, keeps its
    /// next hop; a learned route is never affected by the setting.
    #[test]
    fn only_originated_routes_are_kept() {
        let preserve = NextHopTreatment::new(true, OriginatedNextHop::Preserve);
        assert!(preserve.keeps_next_hop(PeerType::Local));
        for learned in [
            PeerType::External,
            PeerType::Internal,
            PeerType::ConfedMember,
        ] {
            assert!(!preserve.keeps_next_hop(learned), "{learned:?}");
        }
        assert!(!NextHopTreatment::from(true).keeps_next_hop(PeerType::Local));
    }
}
