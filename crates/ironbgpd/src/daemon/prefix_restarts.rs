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
// "Consecutive" ends with a session that recovered: one that stayed Established
// for `RUN_ENDS_AFTER` (#737). Reaching Established is not enough, as a peer
// that always sends too many routes establishes every time.
//
// Pure: no I/O, and the caller passes the time in.

use std::collections::HashMap;
use std::net::IpAddr;
use std::num::NonZeroU32;
use std::time::Duration;

use tokio::time::Instant;

use crate::config::PeerConfig;

/// How long a session must stay Established for the restarts before it to be no
/// longer consecutive with the next one.
///
/// RFC 4486 §4 does not say when a run of retries ends, so this is local
/// policy: a peer that exceeds its limit within an hour of each start is held
/// down in the end. One that takes longer each time is not: it is restarted for
/// as long as that goes on, about once an hour at most. The limit itself still
/// ends every such session. A peer that has to stay down the first time needs
/// `max_prefixes_restart` left unset.
///
/// The time has to be long, because a shorter one clears the count for a peer
/// whose first table is still arriving. The session's own `DAMPING_RESET_AFTER`
/// (60 s) would be too short; a mistake there costs only a shorter wait.
pub(crate) const RUN_ENDS_AFTER: Duration = Duration::from_secs(3600);

#[derive(Debug, Default)]
pub(crate) struct PrefixRestarts {
    /// Per peer: the bound, `None` for none. A peer missing here has the
    /// default bound.
    limits: HashMap<IpAddr, Option<NonZeroU32>>,
    /// Restarts made since the count was last cleared.
    made: HashMap<IpAddr, u32>,
    /// When each peer's present session was Established.
    up_since: HashMap<IpAddr, Instant>,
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
        self.up_since.remove(&peer);
    }

    /// `peer`'s session is Established. By itself this clears nothing.
    pub(crate) fn established(&mut self, peer: IpAddr, now: Instant) {
        self.session_over(peer, now);
        self.up_since.insert(peer, now);
    }

    /// `peer`'s session, if it had one, is over, whatever ended it. If it was
    /// Established for [`RUN_ENDS_AFTER`], the restarts before it are not
    /// consecutive with any that follow.
    pub(crate) fn session_over(&mut self, peer: IpAddr, now: Instant) {
        let recovered = self
            .up_since
            .remove(&peer)
            .is_some_and(|at| now.saturating_duration_since(at) >= RUN_ENDS_AFTER);
        if recovered {
            self.made.remove(&peer);
        }
    }

    /// `peer` exceeded its prefix limit and has `max_prefixes_restart` set.
    /// Whether it may be restarted once more; if so, the restart is counted.
    /// This ends its session.
    pub(crate) fn allow(&mut self, peer: IpAddr, now: Instant) -> bool {
        self.session_over(peer, now);
        let limit = self.limits.get(&peer).copied().unwrap_or(Some(
            ironbgp_session::transport::IdleHoldPolicy::DEFAULT_CEASE_RETRY_LIMIT,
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
            (0..5)
                .map(|_| r.allow(PEER, Instant::now()))
                .collect::<Vec<_>>(),
            [true, true, true, false, false]
        );
    }

    /// "Once this bound is reached, the implementation would stop re-trying
    /// any BGP connections until some administrative intervention": clearing
    /// the count allows restarts again.
    #[test]
    fn clearing_the_count_allows_restarts_again() {
        let mut r = PrefixRestarts::new(&[peer(Some(1))]);
        assert!(r.allow(PEER, Instant::now()));
        assert!(!r.allow(PEER, Instant::now()));
        r.clear(PEER);
        assert!(r.allow(PEER, Instant::now()));
    }

    #[test]
    fn the_default_bound_is_the_sessions() {
        let mut r = PrefixRestarts::new(&[peer(None)]);
        let allowed = (0..100)
            .take_while(|_| r.allow(PEER, Instant::now()))
            .count();
        assert_eq!(
            allowed,
            ironbgp_session::transport::IdleHoldPolicy::DEFAULT_CEASE_RETRY_LIMIT.get() as usize
        );
    }

    #[test]
    fn zero_means_no_bound() {
        let mut r = PrefixRestarts::new(&[peer(Some(0))]);
        assert!((0..1000).all(|_| r.allow(PEER, Instant::now())));
    }

    #[test]
    fn reconfiguring_or_removing_a_peer_clears_its_count() {
        let mut r = PrefixRestarts::new(&[peer(Some(1))]);
        assert!(r.allow(PEER, Instant::now()));
        r.configure(&peer(Some(1)));
        assert_eq!(r.made(PEER), 0);
        assert!(r.allow(PEER, Instant::now()));
        r.remove(PEER);
        assert_eq!(r.made(PEER), 0);
    }

    /// The accepted limitation of [`RUN_ENDS_AFTER`]: a peer that exceeds its
    /// limit only after that long is restarted every time, whatever its bound.
    /// A moment sooner each time, and it is held down at the bound.
    #[test]
    fn a_peer_over_its_limit_once_an_hour_is_never_held_down() {
        let short = RUN_ENDS_AFTER
            .checked_sub(Duration::from_millis(1))
            .unwrap();
        for (up, restarted) in [(RUN_ENDS_AFTER, 50), (short, 2)] {
            let mut r = PrefixRestarts::new(&[peer(Some(2))]);
            let mut now = Instant::now();
            let restarts = (0..50)
                .take_while(|_| {
                    r.established(PEER, now);
                    now += up;
                    r.allow(PEER, now)
                })
                .count();
            assert_eq!(restarts, restarted, "up for {up:?} each time");
        }
    }

    /// The time counts from Established to the end of that same session, and
    /// from the full length on: a removed peer's or an ended session's time is
    /// not carried over.
    #[test]
    fn only_a_session_up_for_the_whole_time_ends_the_run() {
        let start = Instant::now();
        let short = RUN_ENDS_AFTER
            .checked_sub(Duration::from_millis(1))
            .unwrap();
        for (up, expected) in [(Duration::ZERO, 1), (short, 1), (RUN_ENDS_AFTER, 0)] {
            let mut r = PrefixRestarts::new(&[peer(Some(5))]);
            assert!(r.allow(PEER, start));
            r.established(PEER, start);
            assert_eq!(r.made(PEER), 1, "Established alone clears nothing");
            r.session_over(PEER, start + up);
            assert_eq!(r.made(PEER), expected, "up for {up:?}");
            // Down for a long time: not time spent Established.
            assert!(r.allow(PEER, start + 10 * RUN_ENDS_AFTER));
            assert_eq!(r.made(PEER), expected + 1, "up for {up:?}");
        }
        let mut r = PrefixRestarts::new(&[peer(Some(5))]);
        r.established(PEER, start);
        r.remove(PEER);
        r.configure(&peer(Some(5)));
        assert!(r.allow(PEER, start));
        r.session_over(PEER, start + RUN_ENDS_AFTER);
        assert_eq!(r.made(PEER), 1, "the removed peer's session");
    }
}
