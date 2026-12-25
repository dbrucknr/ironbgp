/// Which optional transitive attributes of a route have the Partial bit set
/// (RFC 4271 §4.3, "It defines whether the information contained in the
/// optional transitive attribute is partial (if set to 1) or complete (if set
/// to 0)").
///
/// RFC 4271 §5: "If a path with a recognized, transitive optional attribute is
/// accepted and passed along to other BGP peers and the Partial bit in the
/// Attribute Flags octet is set to 1 by some previous AS, it MUST NOT be set
/// back to 0 by the current AS."
///
/// One bit for each optional transitive attribute this implementation
/// recognises, so the whole set is one octet. An unrecognised one needs none:
/// it is always passed on with the bit set (same section).
///
/// # Examples
///
/// ```
/// use ironbgp_types::PartialBits;
///
/// let mut bits = PartialBits::NONE;
/// bits.set(PartialBits::COMMUNITIES, true);
/// assert!(bits.contains(PartialBits::COMMUNITIES));
/// assert!(!bits.contains(PartialBits::AGGREGATOR));
/// bits.set(PartialBits::COMMUNITIES, false);
/// assert!(bits.is_empty());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct PartialBits(u8);

impl PartialBits {
    /// No attribute is partial.
    pub const NONE: Self = Self(0);
    /// `AGGREGATOR` (type 7, RFC 4271 §5.1.7).
    pub const AGGREGATOR: Self = Self(1);
    /// `COMMUNITIES` (type 8, RFC 1997).
    pub const COMMUNITIES: Self = Self(1 << 1);
    /// `EXTENDED_COMMUNITIES` (type 16, RFC 4360 §2).
    pub const EXTENDED_COMMUNITIES: Self = Self(1 << 2);
    /// `AS4_PATH` (type 17, RFC 6793 §3). Never part of a stored route.
    pub const AS4_PATH: Self = Self(1 << 3);
    /// `AS4_AGGREGATOR` (type 18, RFC 6793 §3). Never part of a stored route.
    pub const AS4_AGGREGATOR: Self = Self(1 << 4);
    /// `LARGE_COMMUNITY` (type 32, RFC 8092 §3).
    pub const LARGE_COMMUNITIES: Self = Self(1 << 5);
    /// `ONLY_TO_CUSTOMER` (type 35, RFC 9234 §5).
    pub const ONLY_TO_CUSTOMER: Self = Self(1 << 6);

    /// Whether every attribute in `other` is partial here.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether no attribute is partial.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Sets or clears the bit of every attribute in `which`.
    pub const fn set(&mut self, which: Self, partial: bool) {
        if partial {
            self.0 |= which.0;
        } else {
            self.0 &= !which.0;
        }
    }

    /// These, and those in `other`.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// The ones also in `other`.
    #[must_use]
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

#[cfg(test)]
mod tests {
    use super::PartialBits;

    const ALL: [PartialBits; 7] = [
        PartialBits::AGGREGATOR,
        PartialBits::COMMUNITIES,
        PartialBits::EXTENDED_COMMUNITIES,
        PartialBits::AS4_PATH,
        PartialBits::AS4_AGGREGATOR,
        PartialBits::LARGE_COMMUNITIES,
        PartialBits::ONLY_TO_CUSTOMER,
    ];

    /// Each attribute's bit is its own: setting or clearing one changes no
    /// other.
    #[test]
    fn each_attribute_has_its_own_bit() {
        let all = ALL.into_iter().fold(PartialBits::NONE, PartialBits::union);
        for one in ALL {
            let mut only = PartialBits::NONE;
            only.set(one, true);
            let mut but = all;
            but.set(one, false);
            for other in ALL {
                assert_eq!(only.contains(other), other == one, "{one:?} {other:?}");
                assert_eq!(but.contains(other), other != one, "{one:?} {other:?}");
            }
            assert_eq!(all.intersection(one), one);
            assert!(but.intersection(one).is_empty());
        }
        assert!(PartialBits::default().is_empty());
        assert!(!all.is_empty());
    }
}
