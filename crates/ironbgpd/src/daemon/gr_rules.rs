// daemon/gr_rules.rs — RFC 4724 rules about a peer's Graceful Restart capability.
//
// Pure: no I/O and no daemon state. The daemon reads an OPEN once through
// `PeerGracefulRestart` and applies what `stale_routes_on_reestablishment`
// decides.

use std::num::NonZeroU16;

use ironbgp_session::message::{Capability, GracefulRestartFamily};
use ironbgp_types::AfiSafi;

use super::family_gate::Negotiated;

/// RFC 4724 §3: the Restart State ("R") bit of the 4-bit Restart Flags.
const RESTART_STATE_BIT: u8 = 0x08;
/// RFC 8538 §2: the Graceful Notification ("N") bit of the Restart Flags.
const NOTIFICATION_BIT: u8 = 0x04;

/// A peer's Graceful Restart capability, as received in one OPEN.
///
/// RFC 4724 §3: "If more than one instance of the Graceful Restart Capability
/// is carried in the capability advertisement, the receiver of the
/// advertisement MUST ignore all but the last instance". A value of this type
/// is that last instance; nothing of the others survives parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PeerGracefulRestart {
    restart_time: Option<NonZeroU16>,
    restarting: bool,
    notification: bool,
    families: GrFamilies,
}

impl PeerGracefulRestart {
    /// Reads the capability from an OPEN's capability list. `None` if the peer
    /// did not advertise it.
    pub(crate) fn from_capabilities(capabilities: &[Capability]) -> Option<Self> {
        capabilities
            .iter()
            .rev()
            .find_map(|capability| match capability {
                Capability::GracefulRestart {
                    restart_flags,
                    restart_time,
                    families,
                } => Some(Self {
                    restart_time: NonZeroU16::new(*restart_time),
                    restarting: restart_flags & RESTART_STATE_BIT != 0,
                    notification: restart_flags & NOTIFICATION_BIT != 0,
                    families: GrFamilies::from_entries(families),
                }),
                _ => None,
            })
    }

    /// The advertised Restart Time in seconds. `None` for zero: the peer is not
    /// asking for its routes to be retained. RFC 4724 §3 recommends
    /// advertising the capability even then, for End-of-RIB.
    pub(crate) fn restart_time(self) -> Option<u16> {
        self.restart_time.map(NonZeroU16::get)
    }

    /// RFC 4724 §3: the peer set its Restart State ("R") bit.
    pub(crate) fn restarting(self) -> bool {
        self.restarting
    }

    /// RFC 8538 §2: the peer set its Notification ("N") bit.
    pub(crate) fn notification(self) -> bool {
        self.notification
    }

    /// The unicast families the capability includes.
    pub(crate) fn families(self) -> GrFamilies {
        self.families
    }
}

/// What a capability says about one family's forwarding state: its F bit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ForwardingState {
    Preserved,
    NotPreserved,
}

/// The unicast families a Graceful Restart capability includes, with the
/// Forwarding State ("F") bit of each. Other `<AFI, SAFI>`s are dropped: this
/// speaker holds no routes for them.
///
/// There is one slot per family, so a family listed twice cannot be carried
/// forward unresolved. RFC 4724 gives no rule for that (§3's "last instance"
/// rule is about whole capabilities, and RFC 5492 §4 about capabilities too),
/// so this speaker's choice is: forwarding state counts as preserved only if
/// **every** entry for the family has the F bit set, in any order. Wrongly
/// keeping a route sends traffic to a peer that may not forward it; wrongly
/// removing one costs a re-advertisement the peer owes anyway.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct GrFamilies {
    ipv4_unicast: Option<ForwardingState>,
    ipv6_unicast: Option<ForwardingState>,
}

impl GrFamilies {
    fn from_entries(entries: &[GracefulRestartFamily]) -> Self {
        let mut families = Self::default();
        for entry in entries {
            let slot = match entry.afi_safi {
                AfiSafi::IPV4_UNICAST => &mut families.ipv4_unicast,
                AfiSafi::IPV6_UNICAST => &mut families.ipv6_unicast,
                _ => continue,
            };
            if !entry.forwarding_preserved {
                *slot = Some(ForwardingState::NotPreserved);
            } else if slot.is_none() {
                *slot = Some(ForwardingState::Preserved);
            }
        }
        families
    }

    /// IPv4 unicast is included, whatever its F bit. RFC 4724 §4.2 retains the
    /// routes of every included family when the session is lost.
    pub(crate) fn includes_ipv4_unicast(self) -> bool {
        self.ipv4_unicast.is_some()
    }

    /// IPv6 counterpart of [`includes_ipv4_unicast`](Self::includes_ipv4_unicast).
    pub(crate) fn includes_ipv6_unicast(self) -> bool {
        self.ipv6_unicast.is_some()
    }
}

/// What becomes of one family's stale routes when the session comes back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StaleRoutes {
    /// Retain them until the family's End-of-RIB, which removes those the peer
    /// has not re-announced.
    KeepUntilEndOfRib,
    /// "MUST immediately remove all the stale routes" (RFC 4724 §4.2).
    Remove,
}

/// The verdict for each address family this speaker holds routes for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StaleRouteVerdict {
    pub(crate) ipv4_unicast: StaleRoutes,
    pub(crate) ipv6_unicast: StaleRoutes,
}

/// Decides, from the **newly received** OPEN alone, what happens to the stale
/// routes retained from a peer whose session is re-established: `received` is
/// its Graceful Restart capability, `negotiated` the families whose routes the
/// new session can carry.
///
/// RFC 4724 §4.2: "if the "Forwarding State" bit for a specific address family
/// is not set in the newly received Graceful Restart Capability, or if a
/// specific address family is not included in the newly received Graceful
/// Restart Capability, or if the Graceful Restart Capability is not received in
/// the re-established session at all, then the Receiving Speaker MUST
/// immediately remove all the stale routes from the peer that it is retaining
/// for that address family."
///
/// A family the session did not negotiate is removed too, whatever the
/// capability says of it (ADR-110, issue #315). RFC 4724 names no such case, but
/// its reason to keep stale routes is that the peer replaces them and then sends
/// End-of-RIB. In a family that was not negotiated it can do neither (RFC 5492
/// §3: "If either peer has not advertised it, the capability cannot be used"),
/// so nothing would ever confirm the routes.
///
/// The previous session's capability plays no part, and neither does the new
/// Restart Time. RFC 8538 §4 keeps the rule for restarts opened by a
/// NOTIFICATION. RFC 9494 replaces the F bit with its own for the Long-Lived
/// period, which this speaker does not implement.
pub(crate) fn stale_routes_on_reestablishment(
    received: Option<PeerGracefulRestart>,
    negotiated: Negotiated,
) -> StaleRouteVerdict {
    let families = received
        .map(PeerGracefulRestart::families)
        .unwrap_or_default();
    let verdict = |state, negotiated| match state {
        Some(ForwardingState::Preserved) if negotiated => StaleRoutes::KeepUntilEndOfRib,
        Some(ForwardingState::Preserved | ForwardingState::NotPreserved) | None => {
            StaleRoutes::Remove
        }
    };
    StaleRouteVerdict {
        ipv4_unicast: verdict(families.ipv4_unicast, negotiated.ipv4_unicast),
        ipv6_unicast: verdict(families.ipv6_unicast, negotiated.ipv6_unicast),
    }
}

#[cfg(test)]
mod tests {
    use super::StaleRoutes::{KeepUntilEndOfRib as Keep, Remove};
    use super::*;

    fn capability(restart_flags: u8, restart_time: u16, entries: &[(AfiSafi, bool)]) -> Capability {
        Capability::GracefulRestart {
            restart_flags,
            restart_time,
            families: entries
                .iter()
                .map(|&(afi_safi, forwarding_preserved)| GracefulRestartFamily {
                    afi_safi,
                    forwarding_preserved,
                })
                .collect(),
        }
    }

    /// The verdict with both families negotiated.
    fn verdict(capabilities: &[Capability]) -> (StaleRoutes, StaleRoutes) {
        verdict_with(capabilities, true, true)
    }

    fn verdict_with(
        capabilities: &[Capability],
        ipv4_unicast: bool,
        ipv6_unicast: bool,
    ) -> (StaleRoutes, StaleRoutes) {
        let verdict = stale_routes_on_reestablishment(
            PeerGracefulRestart::from_capabilities(capabilities),
            Negotiated {
                ipv4_unicast,
                ipv6_unicast,
            },
        );
        (verdict.ipv4_unicast, verdict.ipv6_unicast)
    }

    /// ADR-110: F set keeps a family only if the session negotiated it, each
    /// family on its own.
    #[test]
    fn a_family_not_negotiated_is_removed_whatever_its_f_bit() {
        let both = [(AfiSafi::IPV4_UNICAST, true), (AfiSafi::IPV6_UNICAST, true)];
        let caps = [capability(0, 120, &both)];
        assert_eq!(verdict_with(&caps, true, true), (Keep, Keep));
        assert_eq!(verdict_with(&caps, true, false), (Keep, Remove));
        assert_eq!(verdict_with(&caps, false, true), (Remove, Keep));
        assert_eq!(verdict_with(&caps, false, false), (Remove, Remove));
        assert_eq!(verdict_with(&[], true, true), (Remove, Remove));
    }

    /// RFC 4724 §4.2's three removal conditions, per family: capability not
    /// received, family not included, F bit not set. Written out row by row.
    #[test]
    fn a_family_is_kept_only_if_included_with_the_f_bit_set() {
        let v4 = AfiSafi::IPV4_UNICAST;
        let v6 = AfiSafi::IPV6_UNICAST;
        // (IPv4 entry's F bit, IPv6 entry's F bit); `None`: not included.
        let rows = [
            (None, None, Remove, Remove),
            (None, Some(false), Remove, Remove),
            (None, Some(true), Remove, Keep),
            (Some(false), None, Remove, Remove),
            (Some(false), Some(false), Remove, Remove),
            (Some(false), Some(true), Remove, Keep),
            (Some(true), None, Keep, Remove),
            (Some(true), Some(false), Keep, Remove),
            (Some(true), Some(true), Keep, Keep),
        ];
        for (f4, f6, expect_v4, expect_v6) in rows {
            let entries: Vec<(AfiSafi, bool)> = [(v4, f4), (v6, f6)]
                .into_iter()
                .filter_map(|(family, f)| f.map(|f| (family, f)))
                .collect();
            assert_eq!(
                verdict(&[capability(0, 120, &entries)]),
                (expect_v4, expect_v6),
                "{entries:?}"
            );
        }
        assert_eq!(verdict(&[]), (Remove, Remove), "capability not received");
        assert_eq!(
            verdict(&[Capability::RouteRefresh]),
            (Remove, Remove),
            "other capabilities only"
        );
    }

    #[test]
    fn restart_flags_and_time_are_read_from_the_last_instance() {
        let caps = [
            capability(0x0c, 90, &[(AfiSafi::IPV4_UNICAST, true)]),
            capability(0, 0, &[]),
        ];
        let last = PeerGracefulRestart::from_capabilities(&caps).unwrap();
        assert_eq!(last.restart_time(), None);
        assert!(!last.restarting());
        assert!(!last.notification());
        assert_eq!(last.families(), GrFamilies::default());

        let first = PeerGracefulRestart::from_capabilities(&caps[..1]).unwrap();
        assert_eq!(first.restart_time(), Some(90));
        assert!(first.restarting());
        assert!(first.notification());
        assert!(first.families().includes_ipv4_unicast());
        assert!(!first.families().includes_ipv6_unicast());
    }

    /// A family listed with the F bit clear is still *included*: its routes are
    /// retained when the session is lost (RFC 4724 §4.2).
    #[test]
    fn a_clear_f_bit_still_includes_the_family() {
        let caps = [capability(0, 120, &[(AfiSafi::IPV6_UNICAST, false)])];
        let received = PeerGracefulRestart::from_capabilities(&caps).unwrap();
        assert!(received.families().includes_ipv6_unicast());
    }

    mod properties {
        use proptest::prelude::*;

        use super::*;

        fn family() -> impl Strategy<Value = AfiSafi> {
            prop_oneof![
                Just(AfiSafi::IPV4_UNICAST),
                Just(AfiSafi::IPV6_UNICAST),
                Just(AfiSafi::IPV4_MULTICAST),
                Just(AfiSafi::IPV6_MULTICAST),
            ]
        }

        fn entries() -> impl Strategy<Value = Vec<(AfiSafi, bool)>> {
            proptest::collection::vec((family(), any::<bool>()), 0..8)
        }

        fn gr() -> impl Strategy<Value = Capability> {
            (0_u8..16, 0_u16..4096, entries())
                .prop_map(|(flags, time, entries)| capability(flags, time, &entries))
        }

        fn any_capability() -> impl Strategy<Value = Capability> {
            prop_oneof![
                Just(Capability::RouteRefresh),
                Just(Capability::MultiProtocol(AfiSafi::IPV4_UNICAST)),
                gr(),
            ]
        }

        proptest! {
            /// The §4.2 condition and the duplicate-entry policy, stated over
            /// the raw entries: kept exactly when the family has at least one
            /// entry and none of its entries has the F bit clear.
            #[test]
            fn verdict_follows_the_entries_of_the_last_instance(
                earlier in proptest::collection::vec(any_capability(), 0..4),
                flags in 0_u8..16,
                time in 0_u16..4096,
                last in entries(),
            ) {
                let mut caps = earlier;
                caps.push(capability(flags, time, &last));
                caps.push(Capability::RouteRefresh);
                let expect = |family| {
                    let bits: Vec<bool> = last
                        .iter()
                        .filter(|(f, _)| *f == family)
                        .map(|&(_, bit)| bit)
                        .collect();
                    if !bits.is_empty() && !bits.contains(&false) {
                        Keep
                    } else {
                        Remove
                    }
                };
                prop_assert_eq!(
                    verdict(&caps),
                    (expect(AfiSafi::IPV4_UNICAST), expect(AfiSafi::IPV6_UNICAST))
                );
            }

            /// The order of the entries inside one capability never matters.
            #[test]
            fn entry_order_does_not_matter(
                (original, shuffled) in entries()
                    .prop_flat_map(|e| (Just(e.clone()), Just(e).prop_shuffle())),
            ) {
                prop_assert_eq!(
                    PeerGracefulRestart::from_capabilities(&[capability(0, 120, &original)]),
                    PeerGracefulRestart::from_capabilities(&[capability(0, 120, &shuffled)])
                );
            }

            /// Adding an F-clear entry can only turn its own family to removal.
            #[test]
            fn a_clear_entry_removes_its_family_and_no_other(
                mut listed in entries(),
                v6 in any::<bool>(),
            ) {
                let before = verdict(&[capability(0, 120, &listed)]);
                let added = if v6 { AfiSafi::IPV6_UNICAST } else { AfiSafi::IPV4_UNICAST };
                listed.push((added, false));
                let after = verdict(&[capability(0, 120, &listed)]);
                let expected = if v6 { (before.0, Remove) } else { (Remove, before.1) };
                prop_assert_eq!(after, expected);
            }
        }
    }
}
