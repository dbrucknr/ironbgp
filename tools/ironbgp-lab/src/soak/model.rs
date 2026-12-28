//! The controller's own list: what the router must hold, folded from the
//! requests alone, and its comparison with a table read from the router.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};

use super::records::{Ask, Checkpoint, Set};
use crate::judge::model::{
    Attrs, Family, Net, Origin, PeerRoute, SPEAKER_AS, SPEAKER_V4, community, peer_route,
};

/// The full table: /32s from 100.64.0.0/10 (RFC 6598), which holds
/// 4,194,304.
const BULK: u32 = u32::from_be_bytes([100, 64, 0, 0]);
pub const BULK_MAX: usize = 1 << 22;
/// The single changes' /32s, from 198.18.0.0/15 (RFC 2544).
const POOL: u32 = u32::from_be_bytes([198, 18, 0, 0]);
pub const POOL_MAX: usize = 1 << 17;
/// The probe addresses, at the sink. Each has a control beside it that is
/// never blocked.
pub const HELD: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 20);
pub const HELD_CONTROL: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 21);
pub const TOGGLE: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 10);
pub const TOGGLE_CONTROL: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 11);
/// The probe addresses blocked while a load is being sent: this one and those
/// after it. The toggled address's control serves them too.
const IN_LOAD: u32 = u32::from_be_bytes([203, 0, 113, 32]);
pub const IN_LOAD_MAX: usize = 8;
const SETS: [Set; 5] = [Set::Bulk, Set::Pool, Set::Held, Set::Toggle, Set::InLoad];
/// The next hop the router's import policy gives a block of a probe address:
/// its discard route (`lab/soak/router/frr.conf`).
pub const DISCARD: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

/// The blackhole community of the lab.
pub const BLOCK: u16 = 666;
/// Versions start here in the second community, clear of `BLOCK`.
const VERSION_BASE: u16 = 1000;

/// The prefix of member `i` of `set`.
#[must_use]
pub fn net(set: Set, i: usize) -> Net {
    let at = u32::try_from(i).unwrap_or(u32::MAX);
    let addr = match set {
        Set::Bulk => Ipv4Addr::from(BULK.wrapping_add(at)),
        Set::Pool => Ipv4Addr::from(POOL.wrapping_add(at)),
        Set::Held => HELD,
        Set::Toggle => TOGGLE,
        Set::InLoad => Ipv4Addr::from(IN_LOAD.wrapping_add(at)),
    };
    Net {
        addr: IpAddr::V4(addr),
        len: 32,
    }
}

/// Which member of which set a prefix is.
#[must_use]
pub fn locate(addr: Ipv4Addr, len: u8) -> Option<(Set, usize)> {
    if len != 32 {
        return None;
    }
    let v = u32::from(addr);
    let within =
        |base: u32, max: usize| v.checked_sub(base).map(|d| d as usize).filter(|d| *d < max);
    if addr == HELD {
        Some((Set::Held, 0))
    } else if addr == TOGGLE {
        Some((Set::Toggle, 0))
    } else if let Some(i) = within(IN_LOAD, IN_LOAD_MAX) {
        Some((Set::InLoad, i))
    } else if let Some(i) = within(BULK, BULK_MAX) {
        Some((Set::Bulk, i))
    } else {
        within(POOL, POOL_MAX).map(|i| (Set::Pool, i))
    }
}

/// What the controller asks for at `version`: the block community and one
/// that names the version, so that a stale route is told from a current one.
#[must_use]
pub fn attrs(version: u16) -> Attrs {
    Attrs {
        origin: Origin::Incomplete,
        communities: vec![
            community(speaker_as(), BLOCK),
            community(speaker_as(), VERSION_BASE.wrapping_add(version)),
        ],
        ..Attrs::plain()
    }
}

#[allow(clippy::cast_possible_truncation)]
fn speaker_as() -> u16 {
    SPEAKER_AS as u16
}

/// The members of a set a request names, in order.
pub fn members(ask: &Ask, size: usize) -> impl Iterator<Item = usize> + use<> {
    let (first, step, size) = (ask.first, ask.step, size.max(1));
    (0..ask.count).map(move |k| (first + k * step) % size)
}

/// The version each address is announced with, 0 when it is not.
#[derive(Clone, Debug)]
pub struct List {
    bulk: Vec<u16>,
    pool: Vec<u16>,
    held: Vec<u16>,
    toggle: Vec<u16>,
    in_load: Vec<u16>,
}

impl List {
    #[must_use]
    pub fn new(routes: usize, pool: usize) -> Self {
        List {
            bulk: vec![0; routes],
            pool: vec![0; pool],
            held: vec![0],
            toggle: vec![0],
            in_load: vec![0; IN_LOAD_MAX],
        }
    }

    fn set(&self, set: Set) -> &Vec<u16> {
        match set {
            Set::Bulk => &self.bulk,
            Set::Pool => &self.pool,
            Set::Held => &self.held,
            Set::Toggle => &self.toggle,
            Set::InLoad => &self.in_load,
        }
    }

    /// Applies a request: the last one wins.
    pub fn apply(&mut self, ask: &Ask) {
        let v = match ask.set {
            Set::Bulk => &mut self.bulk,
            Set::Pool => &mut self.pool,
            Set::Held => &mut self.held,
            Set::Toggle => &mut self.toggle,
            Set::InLoad => &mut self.in_load,
        };
        for i in members(ask, v.len()) {
            v[i] = if ask.announce { ask.version } else { 0 };
        }
    }

    /// The version `set`'s member `i` is announced with; 0 when it is not.
    #[must_use]
    pub fn version(&self, set: Set, i: usize) -> u16 {
        self.set(set).get(i).copied().unwrap_or(0)
    }

    /// How many routes the router must hold.
    #[must_use]
    pub fn len(&self) -> usize {
        SETS.iter()
            .map(|s| self.set(*s).iter().filter(|v| **v != 0).count())
            .sum()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Whether the addresses of `set` are probed, and so discarded by when blocked.
fn is_probe(set: Set) -> bool {
    matches!(set, Set::Held | Set::Toggle | Set::InLoad)
}

/// The route the router must hold for an address of `set` at `version`, a
/// block of a probe address having `probe_hop` as its next hop.
fn wanted(set: Set, version: u16, probe_hop: Ipv4Addr) -> PeerRoute {
    let mut r = peer_route(Family::Ipv4, &attrs(version));
    if is_probe(set) {
        r.next_hop = IpAddr::V4(probe_hop);
    }
    r
}

/// Compares a table with the list, a route at a time.
pub struct Comparison<'a> {
    list: &'a List,
    seen: HashMap<Set, Vec<bool>>,
    wanted: HashMap<(bool, u16), PeerRoute>,
    probe_hop: Ipv4Addr,
    out: Checkpoint,
}

const EXAMPLES: usize = 10;

impl<'a> Comparison<'a> {
    #[must_use]
    pub fn new(list: &'a List) -> Self {
        Comparison {
            list,
            seen: SETS
                .into_iter()
                .map(|s| (s, vec![false; list.set(s).len()]))
                .collect(),
            wanted: HashMap::new(),
            probe_hop: DISCARD,
            out: Checkpoint {
                expected: list.len(),
                ..Checkpoint::default()
            },
        }
    }

    /// For a reader that gives every route the next hop it was received with
    /// and says apart whether the router discards by it (`judge::junos`).
    #[must_use]
    pub fn as_received(list: &'a List) -> Self {
        Comparison {
            probe_hop: SPEAKER_V4,
            ..Self::new(list)
        }
    }

    fn example(&mut self, text: impl FnOnce() -> String) {
        if self.out.examples.len() < EXAMPLES {
            self.out.examples.push(text());
        }
    }

    /// One route the router holds.
    pub fn route(&mut self, net: Net, got: &PeerRoute) {
        self.out.held += 1;
        let at = match net.addr {
            IpAddr::V4(a) => locate(a, net.len),
            IpAddr::V6(_) => None,
        };
        let version = at.map_or(0, |(s, i)| self.list.version(s, i));
        let Some((set, i)) = at.filter(|_| version != 0) else {
            self.out.extra += 1;
            self.example(|| format!("{net}: held, not asked for"));
            return;
        };
        let seen = self.seen.entry(set).or_default();
        if std::mem::replace(&mut seen[i], true) {
            self.out.extra += 1;
            self.example(|| format!("{net}: held twice"));
            return;
        }
        let hop = self.probe_hop;
        let want = self
            .wanted
            .entry((is_probe(set), version))
            .or_insert_with(|| wanted(set, version, hop));
        if want != got {
            let text = format!("{net}: want {want:?}, got {got:?}");
            self.out.wrong_attributes += 1;
            self.example(|| text);
        }
    }

    /// A route the router holds and does not use. Nobody asked for such a
    /// state; if the route is on the list, it is missing as well.
    pub fn unused(&mut self, what: &str) {
        self.out.held += 1;
        self.out.extra += 1;
        self.example(|| format!("{what}: held, not used"));
    }

    /// The comparison, with the routes the router did not hold.
    #[must_use]
    pub fn finish(mut self) -> Checkpoint {
        for set in SETS {
            for i in 0..self.seen[&set].len() {
                if !self.seen[&set][i] && self.list.version(set, i) != 0 {
                    self.out.missing += 1;
                    self.example(|| format!("{}: not held", net(set, i)));
                }
            }
        }
        self.out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(set: Set, announce: bool, first: usize, step: usize, count: usize, version: u16) -> Ask {
        Ask {
            seq: 0,
            t: 0.0,
            set,
            announce,
            first,
            step,
            count,
            version,
        }
    }

    /// Ten routes, two single addresses and the held one; what an eBGP peer
    /// must hold for them written out by hand.
    fn list() -> List {
        let mut l = List::new(10, 4);
        l.apply(&ask(Set::Bulk, true, 0, 1, 10, 3));
        l.apply(&ask(Set::Pool, true, 1, 2, 2, 1));
        l.apply(&ask(Set::Held, true, 0, 1, 1, 1));
        l
    }

    fn held(addr: &str, version: u32, next_hop: &str) -> (Net, PeerRoute) {
        (
            Net::parse(&format!("{addr}/32")).unwrap(),
            PeerRoute {
                origin: Origin::Incomplete,
                as_path: "64496".into(),
                next_hop: next_hop.parse().unwrap(),
                med: None,
                local_pref: None,
                communities: [64496 * 65536 + 666, 64496 * 65536 + 1000 + version].into(),
                large: [].into(),
                other: vec![],
            },
        )
    }

    fn table() -> Vec<(Net, PeerRoute)> {
        let mut t: Vec<_> = (0..10)
            .map(|i| held(&format!("100.64.0.{i}"), 3, "198.51.100.2"))
            .collect();
        t.push(held("198.18.0.1", 1, "198.51.100.2"));
        t.push(held("198.18.0.3", 1, "198.51.100.2"));
        t.push(held("203.0.113.20", 1, "192.0.2.1"));
        t
    }

    fn compare(l: &List, t: &[(Net, PeerRoute)]) -> Checkpoint {
        let mut c = Comparison::new(l);
        for (n, r) in t {
            c.route(*n, r);
        }
        c.finish()
    }

    #[test]
    fn an_equal_table_has_no_difference() {
        let c = compare(&list(), &table());
        assert_eq!((c.expected, c.held), (13, 13));
        assert_eq!((c.missing, c.extra, c.wrong_attributes), (0, 0, 0), "{c:?}");
    }

    #[test]
    fn each_kind_of_difference_is_counted() {
        let mut t = table();
        t.remove(4);
        let c = compare(&list(), &t);
        assert_eq!((c.missing, c.extra, c.wrong_attributes), (1, 0, 0));
        assert_eq!(c.examples, ["100.64.0.4/32: not held"]);

        let mut t = table();
        t.push(held("198.18.0.2", 1, "198.51.100.2"));
        t.push(held("192.0.2.77", 1, "198.51.100.2"));
        t.push(t[0].clone());
        let c = compare(&list(), &t);
        assert_eq!((c.missing, c.extra, c.wrong_attributes), (0, 3, 0));

        // An extra community, an old version, the wrong next hop.
        let mut t = table();
        t[0].1.communities.insert(13);
        t[1] = held("100.64.0.1", 2, "198.51.100.2");
        t[12] = held("203.0.113.20", 1, "198.51.100.2");
        let c = compare(&list(), &t);
        assert_eq!((c.missing, c.extra, c.wrong_attributes), (0, 0, 3));
    }

    #[test]
    fn the_last_request_wins_and_scattered_members_wrap() {
        let mut l = list();
        // 8, 1, 4 of 10.
        l.apply(&ask(Set::Bulk, false, 8, 3, 3, 0));
        assert_eq!(l.version(Set::Bulk, 1), 0);
        assert_eq!(l.version(Set::Bulk, 4), 0);
        assert_eq!(l.len(), 10);
        l.apply(&ask(Set::Bulk, true, 8, 3, 3, 4));
        assert_eq!(l.version(Set::Bulk, 8), 4);
        assert_eq!(l.version(Set::Bulk, 0), 3);
        assert_eq!(l.len(), 13);
    }

    #[test]
    fn locate_undoes_net() {
        for (s, i) in [
            (Set::Bulk, 0),
            (Set::Bulk, BULK_MAX - 1),
            (Set::Pool, 300),
            (Set::Held, 0),
            (Set::Toggle, 0),
            (Set::InLoad, 0),
            (Set::InLoad, IN_LOAD_MAX - 1),
        ] {
            let n = net(s, i);
            let IpAddr::V4(a) = n.addr else { panic!() };
            assert_eq!(locate(a, n.len), Some((s, i)));
        }
        assert_eq!(locate(Ipv4Addr::new(192, 0, 2, 1), 32), None);
        assert_eq!(locate(Ipv4Addr::new(100, 64, 0, 0), 24), None);
    }
}
