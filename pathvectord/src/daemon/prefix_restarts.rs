// daemon/prefix_restarts.rs — RFC 4486 §4's bound on consecutive automatic
// restarts after a maximum-prefix Cease.
//
// RFC 4486 §4: "An implementation SHOULD impose an upper bound on the number
// of consecutive automatic retries. Once this bound is reached, the
// implementation would stop re-trying any BGP connections until some
// administrative intervention, i.e., set the AllowAutomaticStart attribute
// [BGP-4] to FALSE."
//
// `max_prefixes_restart` is such an automatic retry: the daemon holds the
// session in Idle and starts it again (RFC 4271 §8.1.3 `IdleHoldTimer_Expires`).
// Once a peer has been restarted `automatic_retry_limit` times in a row and
// exceeds its limit again, it is held down as if `max_prefixes_restart` were
// not set, until `StartPeer` or a daemon restart.
//
// Pure: no I/O.

use std::collections::HashMap;
use std::net::IpAddr;
use std::num::NonZeroU32;

use crate::config::PeerConfig;

#[derive(Debug, Default)]
pub(crate) struct PrefixRestarts {
    /// Per peer: the bound, `None` for none. A peer missing here has the
    /// default bound.
    limits: HashMap<IpAddr, Option<NonZeroU32>>,
    /// Restarts made since the count was last cleared.
    made: HashMap<IpAddr, u32>,
}

impl PrefixRestarts {
    pub(crate) fn new(peers: &[PeerConfig]) -> Self {
        let mut restarts = Self::default();
        for peer in peers {
            restarts.configure(peer);
        }
        restarts
    }

    /// Takes `peer`'s bound from its configuration.
    pub(crate) fn configure(&mut self, peer: &PeerConfig) {
        self.limits
            .insert(peer.address, peer.automatic_retry_limit());
        self.made.remove(&peer.address);
    }

    pub(crate) fn remove(&mut self, peer: IpAddr) {
        self.limits.remove(&peer);
        self.made.remove(&peer);
    }

    /// `peer` exceeded its prefix limit and has `max_prefixes_restart` set.
    /// Whether it may be restarted once more; if so, the restart is counted.
    pub(crate) fn allow(&mut self, peer: IpAddr) -> bool {
        let limit = self.limits.get(&peer).copied().unwrap_or(Some(
            pathvector_session::transport::IdleHoldPolicy::DEFAULT_CEASE_RETRY_LIMIT,
        ));
        let made = self.made.entry(peer).or_default();
        if limit.is_some_and(|limit| *made >= limit.get()) {
            return false;
        }
        *made += 1;
        true
    }

    /// The restarts that follow are no longer consecutive with those before:
    /// a session ended for another reason, or an operator started the peer.
    pub(crate) fn clear(&mut self, peer: IpAddr) {
        self.made.remove(&peer);
    }

    /// Restarts counted for `peer`.
    #[cfg(test)]
    pub(crate) fn made(&self, peer: IpAddr) -> u32 {
        self.made.get(&peer).copied().unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(limit: Option<u16>) -> PeerConfig {
        let mut config: PeerConfig = toml::from_str(
            r#"
            address   = "192.0.2.1"
            remote_as = 65002
            "#,
        )
        .unwrap();
        config.automatic_retry_limit = limit;
        config
    }

    const PEER: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1));

    /// RFC 4486 §4: "An implementation SHOULD impose an upper bound on the
    /// number of consecutive automatic retries." A limit of 3 allows three
    /// restarts; the fourth time the limit is exceeded the peer stays down.
    #[test]
    fn the_bound_allows_that_many_restarts() {
        let mut r = PrefixRestarts::new(&[peer(Some(3))]);
        assert_eq!(
            (0..5).map(|_| r.allow(PEER)).collect::<Vec<_>>(),
            [true, true, true, false, false]
        );
    }

    /// "Once this bound is reached, the implementation would stop re-trying
    /// any BGP connections until some administrative intervention": clearing
    /// the count allows restarts again.
    #[test]
    fn clearing_the_count_allows_restarts_again() {
        let mut r = PrefixRestarts::new(&[peer(Some(1))]);
        assert!(r.allow(PEER));
        assert!(!r.allow(PEER));
        r.clear(PEER);
        assert!(r.allow(PEER));
    }

    #[test]
    fn the_default_bound_is_the_sessions() {
        let mut r = PrefixRestarts::new(&[peer(None)]);
        let allowed = (0..100).take_while(|_| r.allow(PEER)).count();
        assert_eq!(
            allowed,
            pathvector_session::transport::IdleHoldPolicy::DEFAULT_CEASE_RETRY_LIMIT.get() as usize
        );
    }

    #[test]
    fn zero_means_no_bound() {
        let mut r = PrefixRestarts::new(&[peer(Some(0))]);
        assert!((0..1000).all(|_| r.allow(PEER)));
    }

    #[test]
    fn reconfiguring_or_removing_a_peer_clears_its_count() {
        let mut r = PrefixRestarts::new(&[peer(Some(1))]);
        assert!(r.allow(PEER));
        r.configure(&peer(Some(1)));
        assert_eq!(r.made(PEER), 0);
        assert!(r.allow(PEER));
        r.remove(PEER);
        assert_eq!(r.made(PEER), 0);
    }
}
