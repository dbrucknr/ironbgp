//! Next-hop reachability oracle for RFC 4271 §9.1 decision steps 1 and 8.

use std::{any::Any, fmt, net::IpAddr, sync::Arc};

use ironbgp_types::NextHop;

/// Provides next-hop reachability and IGP metric information to the BGP
/// decision process.
///
/// # RFC context
///
/// RFC 4271 §9.1.2.1 (step 1): a route whose `NEXT_HOP` is not reachable
/// in the local FIB **must not** participate in best-path selection.
///
/// RFC 4271 §9.1.2.2 (step 8): among otherwise-equal routes, prefer the
/// one whose `NEXT_HOP` has the lowest IGP metric.
///
/// # Default implementation
///
/// [`AlwaysReachable`] treats every next-hop as reachable with no IGP
/// metric. This preserves pre-oracle behavior when no FIB integration is
/// available — step 1 never filters, step 8 is skipped.
///
/// # Implementing a real oracle
///
/// ```ignore
/// use ironbgp_rib::oracle::NextHopOracle;
/// use ironbgp_types::NextHop;
///
/// struct KernelOracle { /* netlink socket, etc. */ }
///
/// impl NextHopOracle for KernelOracle {
///     fn is_reachable(&self, next_hop: &NextHop) -> bool {
///         // consult kernel FIB via netlink
///         todo!()
///     }
///     fn igp_metric(&self, next_hop: &NextHop) -> Option<u32> {
///         // return IGP metric if available
///         todo!()
///     }
/// }
/// ```
pub trait NextHopOracle {
    /// Returns `true` if `next_hop` is reachable in the local FIB.
    ///
    /// Selection calls this for an originated route. For a learned one it calls
    /// [`is_resolvable_for`](Self::is_resolvable_for), whose default delegates
    /// here: routes for which this returns `false` are
    /// excluded from best-path selection (RFC 4271 §9.1.2, step 1). A route
    /// without a `NEXT_HOP` is never passed to the oracle and is not excluded.
    fn is_reachable(&self, next_hop: &NextHop) -> bool;

    /// Returns `true` if `next_hop` is reachable and would stay so with a route
    /// for `destination/prefix_len` installed. Selection calls this with each
    /// learned candidate's own prefix; an originated route is not installed, so
    /// selection only asks [`is_reachable`](Self::is_reachable) for it.
    ///
    /// RFC 4271 §9.1.2 excludes a route whose `NEXT_HOP` "would become
    /// unresolvable if the route was installed in the routing table", and
    /// §9.1.2.1 counts routes that resolve through themselves as such. An
    /// oracle that knows which route resolves `next_hop` checks that here; the
    /// default only checks reachability.
    fn is_resolvable_for(&self, next_hop: &NextHop, destination: IpAddr, prefix_len: u8) -> bool {
        let _ = (destination, prefix_len);
        self.is_reachable(next_hop)
    }

    /// Returns the IGP metric to reach `next_hop`, or `None` if unknown.
    ///
    /// When both candidates have a known metric, the lower metric wins
    /// (RFC 4271 §9.1.2.2 step 8). When one or both are `None`, step 8
    /// is skipped for that comparison.
    fn igp_metric(&self, next_hop: &NextHop) -> Option<u32>;

    /// A count of the changes to what this oracle answers from, or `None` if
    /// the oracle does not keep one.
    ///
    /// It must never decrease, and must increase with every change that can
    /// alter an answer, before that answer can be observed. A
    /// [`LocRib`](crate::LocRib) uses it, with
    /// [`resolution_token`](Self::resolution_token), to re-run selection after
    /// a change only for the prefixes whose next hops it touched (#421). With
    /// `None`, the default, every prefix with a next hop is re-run instead.
    fn generation(&self) -> Option<u64> {
        None
    }

    /// Everything this oracle's answers about `next_hop` depend on, apart from
    /// the destination passed to [`is_resolvable_for`](Self::is_resolvable_for).
    ///
    /// Two equal tokens for one next hop, taken at two moments, promise that
    /// [`is_reachable`](Self::is_reachable), [`igp_metric`](Self::igp_metric)
    /// and `is_resolvable_for`, for every destination, answered the same at
    /// both. RFC 4271 §9.1.2: "If either the immediate next-hop or the IGP
    /// cost to the `NEXT_HOP` [...] changes, Phase 2 Route Selection MUST be
    /// performed again", so a token should also change with the immediate next
    /// hop. `None`, the default, means the oracle cannot tell, and the next hop
    /// is treated as changed every time. Used only when
    /// [`generation`](Self::generation) is `Some`.
    fn resolution_token(&self, next_hop: &NextHop) -> Option<ResolutionToken> {
        let _ = next_hop;
        None
    }
}

/// What a [`NextHopOracle`]'s answers about one next hop depend on, compared
/// for equality only. See [`NextHopOracle::resolution_token`].
#[derive(Clone)]
pub struct ResolutionToken(Arc<dyn TokenValue>);

impl ResolutionToken {
    /// Wraps `value`. Tokens made from different types are never equal.
    pub fn new<T: PartialEq + fmt::Debug + Send + Sync + 'static>(value: T) -> Self {
        Self(Arc::new(value))
    }
}

impl PartialEq for ResolutionToken {
    fn eq(&self, other: &Self) -> bool {
        self.0.equals(other.0.as_any())
    }
}

impl fmt::Debug for ResolutionToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// A token's value, behind the type erasure.
trait TokenValue: fmt::Debug + Send + Sync {
    fn as_any(&self) -> &dyn Any;
    fn equals(&self, other: &dyn Any) -> bool;
}

impl<T: PartialEq + fmt::Debug + Send + Sync + 'static> TokenValue for T {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn equals(&self, other: &dyn Any) -> bool {
        other.downcast_ref::<T>() == Some(self)
    }
}

/// A no-op oracle that marks every next-hop reachable and returns no IGP
/// metrics.
///
/// This is the default when no FIB integration exists. Steps 1 and 8 are
/// effectively bypassed: all candidates reach the comparison stage, and
/// the step-8 tiebreaker is never triggered.
pub struct AlwaysReachable;

impl NextHopOracle for AlwaysReachable {
    fn is_reachable(&self, _: &NextHop) -> bool {
        true
    }

    fn igp_metric(&self, _: &NextHop) -> Option<u32> {
        None
    }

    /// Nothing ever changes.
    fn generation(&self) -> Option<u64> {
        Some(0)
    }

    fn resolution_token(&self, _: &NextHop) -> Option<ResolutionToken> {
        Some(ResolutionToken::new(()))
    }
}

#[cfg(test)]
mod tests {
    use super::ResolutionToken;

    #[test]
    fn tokens_are_equal_only_for_equal_values_of_one_type() {
        assert_eq!(ResolutionToken::new(1_u32), ResolutionToken::new(1_u32));
        assert_ne!(ResolutionToken::new(1_u32), ResolutionToken::new(2_u32));
        assert_ne!(ResolutionToken::new(1_u32), ResolutionToken::new(1_u64));
        let t = ResolutionToken::new((true, Some(5_u32)));
        assert_eq!(t.clone(), t);
    }
}
