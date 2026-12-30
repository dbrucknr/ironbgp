//! The scenarios: scripted events, and the outcome the quoted RFC text
//! requires. Expectations come from that text only. One a daemon does not
//! meet stays as it is; the difference is reported.
//!
//! Three senders, `A`, `B` and `C`, and one receiver, each in its own AS
//! unless a scenario says otherwise. `A` has the lowest address and `C` the
//! highest. `C` only sends markers (see `verdict`). Every scenario runs in
//! IPv4 and IPv6 unicast at once, except the malformed ones, which run once
//! per family so that one family's session reset cannot hide the other's
//! result.

use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, Ipv6Addr},
};

use super::{
    verdict::{Diff, SessionWant, Want},
    wire::{
        AGGREGATOR, AS_PATH, ATOMIC_AGGREGATE, Attrs, CLUSTER_LIST, COMMUNITIES, Defect,
        EXTENDED_COMMUNITIES, IGP, INCOMPLETE, LARGE_COMMUNITIES, LOCAL_PREF, MED, NEXT_HOP,
        OPTIONAL, OPTIONAL_TRANSITIVE, ORIGIN, ORIGINATOR_ID, PARTIAL, Prefix, RawAttr, Route,
        WELL_KNOWN, attr,
    },
};
use crate::configs::DAEMON_AS;

/// A sender, by index; the lowest index has the lowest address.
pub type Sender = usize;
pub const A: Sender = 0;
pub const B: Sender = 1;
pub const SENDERS: usize = 3;
pub const NAMES: [&str; SENDERS] = ["A", "B", "C"];

/// The receiver's AS and BGP Identifier.
pub const RECEIVER_AS: u32 = 65110;
pub const RECEIVER_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 4);

const fn community(asn: u32, value: u32) -> u32 {
    asn << 16 | value
}
/// The policy scenarios' communities: one removed, one added.
pub const REMOVED: u32 = community(65000, 666);
pub const ADDED: u32 = community(DAEMON_AS, 100);
/// On every route, naming its sender: no tie-breaker reads communities.
fn tag(s: Sender) -> u32 {
    community(65000, 1 + u32::try_from(s).expect("a sender"))
}
/// On a re-announcement, so that its arrival is visible.
const SECOND: u32 = community(65000, 99);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Speaker {
    pub asn: u32,
    pub id: Ipv4Addr,
}

/// The daemon's export policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Policy {
    None,
    /// Remove [`REMOVED`], add [`ADDED`], keep the rest.
    EditCommunities,
    /// Set the communities to [`ADDED`] alone.
    ReplaceCommunities,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Announce {
        from: Sender,
        prefix: Prefix,
        route: Route,
        defect: Option<Defect>,
    },
    /// One UPDATE with several prefixes of one family, so with one set of
    /// attributes for all of them.
    AnnounceTogether {
        from: Sender,
        prefixes: Vec<Prefix>,
        route: Route,
    },
    Withdraw {
        from: Sender,
        prefix: Prefix,
    },
    /// Closes the sender's TCP connection, with no NOTIFICATION.
    Drop(Sender),
    /// Brings a dropped sender's session up again.
    Connect(Sender),
}

/// Events sent together, and what must hold once they have been processed.
#[derive(Clone, Debug)]
pub struct Step {
    pub what: &'static str,
    pub events: Vec<Event>,
    pub want: Want,
}

/// Makes a scenario a negative control: a wrong expectation, or an altered
/// event stream, that must be reported as a difference in step `step`, by a
/// difference `caught_by` accepts.
#[derive(Clone, Copy, Debug)]
pub struct Control {
    pub step: usize,
    pub caught_by: fn(&Diff) -> bool,
}

#[derive(Clone, Debug)]
pub struct Scenario {
    pub name: String,
    pub clause: &'static str,
    /// The text the expectation comes from.
    pub quote: &'static str,
    pub speakers: [Speaker; SENDERS],
    pub policy: Policy,
    pub steps: Vec<Step>,
    pub control: Option<Control>,
}

/// Two test prefixes per family.
fn prefixes(n: u8) -> [Prefix; 2] {
    [
        Prefix::new(Ipv4Addr::new(203, 0, 113, n * 16), 28),
        Prefix::new(Ipv6Addr::new(0x2001, 0xdb8, n.into(), 0, 0, 0, 0, 0), 48),
    ]
}

fn speakers() -> [Speaker; SENDERS] {
    [1u8, 2, 3].map(|n| Speaker {
        asn: 65100 + u32::from(n),
        id: Ipv4Addr::new(10, 0, 0, n),
    })
}

/// `s`'s ordinary route: two ASes long, ORIGIN IGP, no MED.
fn route(s: Sender) -> Route {
    Route {
        origin: IGP,
        path: vec![speakers()[s].asn, 65201],
        med: None,
        communities: vec![tag(s)],
        extra: vec![],
    }
}

/// `r` as the daemon must send it to the receiver, an external peer in an AS
/// that is not `r`'s neighbour:
///
/// - ORIGIN "SHOULD NOT be changed by any other speaker" (RFC 4271 §5.1.1);
/// - its own AS prepended to the `AS_PATH` (§5.1.2 b);
/// - a MED "received from a neighboring AS MUST NOT be propagated to other
///   neighboring ASes" (§5.1.4);
/// - no `LOCAL_PREF` ("MUST NOT include this attribute in UPDATE messages it
///   sends to external peers", §5.1.5);
/// - COMMUNITIES, a transitive attribute (RFC 1997), and the further
///   attributes, unchanged without a policy.
fn sent_on(r: &Route) -> Attrs {
    let path: Vec<String> = std::iter::once(DAEMON_AS)
        .chain(r.path.iter().copied())
        .map(|a| a.to_string())
        .collect();
    Attrs {
        origin: Some(r.origin),
        as_path: path.join(" "),
        med: None,
        local_pref: None,
        communities: r.communities.iter().copied().collect(),
        others: r.extra.iter().map(|a| (a.code, a.value.clone())).collect(),
        partial: None,
    }
}

fn announce(from: Sender, prefix: Prefix, route: &Route) -> Event {
    Event::Announce {
        from,
        prefix,
        route: route.clone(),
        defect: None,
    }
}

/// Routes the receiver must hold, exactly, with every session up.
fn holds(routes: impl IntoIterator<Item = (Prefix, Attrs)>) -> Want {
    Want {
        routes: routes.into_iter().collect::<BTreeMap<_, _>>(),
        sessions: [SessionWant::Up; SENDERS],
    }
}

fn scenario(name: &str, clause: &'static str, quote: &'static str, steps: Vec<Step>) -> Scenario {
    Scenario {
        name: name.into(),
        clause,
        quote,
        speakers: speakers(),
        policy: Policy::None,
        steps,
        control: None,
    }
}

/// The scenarios, then the negative controls.
pub fn all() -> Vec<Scenario> {
    let mut v = tie_breakers();
    v.push(older_route_does_not_win());
    v.extend(withdrawals());
    v.push(peer_flap());
    v.extend(shared_attributes());
    v.extend(partial_bit());
    v.extend(policies());
    v.extend(malformed());
    v.extend(controls());
    v
}

/// Two routes to the same prefixes, `win`'s preferred by the rule named.
/// Both arrival orders are tried: prefixes 1 get the loser's route first,
/// prefixes 2 the winner's.
fn contest(win: (Sender, &Route), lose: (Sender, &Route)) -> Vec<Step> {
    let [first, second] = [prefixes(1), prefixes(2)];
    let mut one = Vec::new();
    let mut two = Vec::new();
    let mut before = Vec::new();
    let mut after = Vec::new();
    for p in first {
        one.push(announce(lose.0, p, lose.1));
        two.push(announce(win.0, p, win.1));
        before.push((p, sent_on(lose.1)));
        after.push((p, sent_on(win.1)));
    }
    for p in second {
        one.push(announce(win.0, p, win.1));
        two.push(announce(lose.0, p, lose.1));
        before.push((p, sent_on(win.1)));
        after.push((p, sent_on(win.1)));
    }
    vec![
        Step {
            what: "one route per prefix",
            events: one,
            want: holds(before),
        },
        Step {
            what: "the competing route added",
            events: two,
            want: holds(after),
        },
    ]
}

/// One scenario per rule of RFC 4271 §9.1.2.2 that external routes to
/// directly connected next hops can reach. Except for the last two rules,
/// `B` wins: by BGP Identifier and by address `A` would, so a daemon that
/// skips the rule under test picks the other route.
fn tie_breakers() -> Vec<Scenario> {
    let (a, b) = (route(A), route(B));
    let longer = Route {
        path: vec![speakers()[A].asn, 65201, 65202],
        ..a.clone()
    };
    let incomplete = Route {
        origin: INCOMPLETE,
        ..a.clone()
    };
    let med = |r: &Route, med| Route { med, ..r.clone() };
    // The same neighbouring AS for both senders.
    let same_as = |r: &Route| Route {
        path: vec![speakers()[A].asn, 65201],
        ..r.clone()
    };
    let mut same_as_speakers = speakers();
    same_as_speakers[B].asn = same_as_speakers[A].asn;
    let mut lower_id = speakers();
    lower_id[A].id = Ipv4Addr::new(10, 0, 0, 20);
    let mut same_id = speakers();
    same_id[B].id = same_id[A].id;

    let med_rule = "Remove from consideration routes with less-preferred MULTI_EXIT_DISC \
                    attributes. MULTI_EXIT_DISC is only comparable between routes learned from \
                    the same neighboring AS";
    vec![
        scenario(
            "best path: shortest AS_PATH",
            "RFC 4271 §9.1.2.2 a",
            "Remove from consideration all routes that are not tied for having the smallest \
             number of AS numbers present in their AS_PATH attributes.",
            contest((B, &b), (A, &longer)),
        ),
        scenario(
            "best path: lowest ORIGIN",
            "RFC 4271 §9.1.2.2 b",
            "Remove from consideration all routes that are not tied for having the lowest \
             Origin number in their Origin attribute.",
            contest((B, &b), (A, &incomplete)),
        ),
        Scenario {
            speakers: same_as_speakers,
            ..scenario(
                "best path: lowest MED, same neighbouring AS",
                "RFC 4271 §9.1.2.2 c",
                med_rule,
                contest((B, &med(&same_as(&b), Some(50))), (A, &med(&a, Some(100)))),
            )
        },
        Scenario {
            speakers: same_as_speakers,
            ..scenario(
                "best path: no MED is the lowest MED",
                "RFC 4271 §9.1.2.2 c",
                "Routes that do not have the MULTI_EXIT_DISC attribute are considered to have \
                 the lowest possible MULTI_EXIT_DISC value.",
                contest((B, &same_as(&b)), (A, &med(&a, Some(100)))),
            )
        },
        scenario(
            "best path: MED of different neighbouring ASes not compared",
            "RFC 4271 §9.1.2.2 c",
            med_rule,
            contest((A, &med(&a, Some(100))), (B, &med(&b, Some(50)))),
        ),
        Scenario {
            speakers: lower_id,
            ..scenario(
                "best path: lowest BGP Identifier",
                "RFC 4271 §9.1.2.2 f",
                "Remove from consideration all routes other than the route that was advertised \
                 by the BGP speaker with the lowest BGP Identifier value.",
                contest((B, &b), (A, &a)),
            )
        },
        // RFC 6286 §2.1 requires identifiers to be unique within an AS
        // only; these two senders are in different ones.
        Scenario {
            speakers: same_id,
            ..scenario(
                "best path: lowest peer address",
                "RFC 4271 §9.1.2.2 g",
                "Prefer the route received from the lowest peer address.",
                contest((A, &a), (B, &b)),
            )
        },
    ]
}

/// `B`, with the lowest identifier, holds the best route by a shorter path
/// and then lengthens it until it equals `A`'s older one. Rule f chooses `B`,
/// and so does RFC 5004 §3, which keeps "the existing best path": only a
/// preference for the older route chooses `A`.
fn older_route_does_not_win() -> Scenario {
    let longer = |s: Sender| Route {
        path: vec![speakers()[s].asn, 65201, 65202],
        ..route(s)
    };
    let mut first = announce_all(A, &longer(A));
    first.extend(announce_all(B, &route(B)));
    let mut lower_id = speakers();
    lower_id[A].id = Ipv4Addr::new(10, 0, 0, 20);
    Scenario {
        speakers: lower_id,
        ..scenario(
            "best path: the best route, announced again as an equal, stays best",
            "RFC 4271 §9.1.2.2 f; RFC 5004 §3",
            "Remove from consideration all routes other than the route that was advertised by \
             the BGP speaker with the lowest BGP Identifier value.",
            vec![
                Step {
                    what: "B's path shorter",
                    events: first,
                    want: all_hold(&route(B)),
                },
                Step {
                    what: "B's path as long as A's",
                    events: announce_all(B, &longer(B)),
                    want: all_hold(&longer(B)),
                },
            ],
        )
    }
}

/// `A`'s route is preferred to `B`'s, by a shorter `AS_PATH`.
fn preferred_and_fallback() -> (Route, Route) {
    let fallback = Route {
        path: vec![speakers()[B].asn, 65201, 65202],
        ..route(B)
    };
    (route(A), fallback)
}

fn withdraw_all(from: Sender) -> Vec<Event> {
    prefixes(1)
        .map(|prefix| Event::Withdraw { from, prefix })
        .to_vec()
}

fn announce_all(from: Sender, r: &Route) -> Vec<Event> {
    prefixes(1).map(|p| announce(from, p, r)).to_vec()
}

fn all_hold(r: &Route) -> Want {
    holds(prefixes(1).map(|p| (p, sent_on(r))))
}

fn withdrawals() -> Vec<Scenario> {
    let (best, fallback) = preferred_and_fallback();
    let again = Route {
        communities: vec![tag(A), SECOND],
        ..best.clone()
    };
    let mut both = announce_all(A, &best);
    both.extend(announce_all(B, &fallback));
    vec![
        scenario(
            "withdraw: the next-best route replaces the withdrawn one",
            "RFC 4271 §9",
            "the previously advertised routes, whose destinations (expressed as IP prefixes) are \
             contained in this field, SHALL be removed from the Adj-RIB-In. This BGP speaker SHALL run its Decision Process \
             because the previously advertised route is no longer available for use.",
            vec![
                Step {
                    what: "both routes announced",
                    events: both,
                    want: all_hold(&best),
                },
                Step {
                    what: "the best withdrawn",
                    events: withdraw_all(A),
                    want: all_hold(&fallback),
                },
                Step {
                    what: "the best announced again",
                    events: announce_all(A, &best),
                    want: all_hold(&best),
                },
            ],
        ),
        scenario(
            "withdraw: the only route is withdrawn, then announced again",
            "RFC 4271 §9.2",
            "newly unfeasible routes for which there is no replacement route SHALL be \
             advertised to its peers by means of an UPDATE message.",
            vec![
                Step {
                    what: "announced",
                    events: announce_all(A, &best),
                    want: all_hold(&best),
                },
                Step {
                    what: "withdrawn",
                    events: withdraw_all(A),
                    want: holds([]),
                },
                Step {
                    what: "announced again, with another community",
                    events: announce_all(A, &again),
                    want: all_hold(&again),
                },
            ],
        ),
    ]
}

/// `A` alone has prefixes 2, and the best of two routes to prefixes 1.
fn peer_flap() -> Scenario {
    let (best, fallback) = preferred_and_fallback();
    let mut first = announce_all(A, &best);
    first.extend(prefixes(2).map(|p| announce(A, p, &best)));
    let mut events = first.clone();
    events.extend(announce_all(B, &fallback));
    let mut again = vec![Event::Connect(A)];
    again.extend(first);
    let with_a = || {
        holds(
            prefixes(1)
                .into_iter()
                .chain(prefixes(2))
                .map(|p| (p, sent_on(&best))),
        )
    };
    let mut without_a = all_hold(&fallback);
    without_a.sessions[A] = SessionWant::Down;
    scenario(
        "peer flap: a lost peer's routes go, and return with it",
        "RFC 4271 §3.1",
        "the BGP speaker connection can be closed, which implicitly removes all routes the pair \
         of speakers had advertised to each other from service.",
        vec![
            Step {
                what: "every session up",
                events,
                want: with_a(),
            },
            Step {
                what: "A's connection closed",
                events: vec![Event::Drop(A)],
                want: without_a,
            },
            Step {
                what: "A back, with the same routes",
                events: again,
                want: with_a(),
            },
        ],
    )
}

/// A type IANA has not assigned, so that no daemon recognises it.
const UNRECOGNISED: u8 = 98;

/// The Partial bit of optional transitive attributes on their way through.
fn partial_bit() -> Vec<Scenario> {
    let passed_on = |name, quote, r: Route, partial: &[u8]| {
        let mut want = sent_on(&r);
        want.partial = Some(partial.iter().copied().collect());
        // Sent with flags of its own, but read as any COMMUNITIES.
        if let Some(v) = want.others.remove(&COMMUNITIES) {
            let values = v.as_chunks::<4>().0;
            want.communities = values.iter().map(|c| u32::from_be_bytes(*c)).collect();
        }
        scenario(
            name,
            "RFC 4271 §5",
            quote,
            vec![Step {
                what: "announce",
                events: announce_all(A, &r),
                want: holds(prefixes(1).map(|p| (p, want.clone()))),
            }],
        )
    };
    let kept = OPTIONAL_TRANSITIVE | PARTIAL;
    vec![
        passed_on(
            "partial bit: set by an earlier AS, it is kept",
            "If a path with a recognized, transitive optional attribute is accepted and passed \
             along to other BGP peers and the Partial bit in the Attribute Flags octet is set to \
             1 by some previous AS, it MUST NOT be set back to 0 by the current AS.",
            Route {
                communities: vec![],
                extra: vec![
                    // AS 65201, 192.0.2.1.
                    attr(kept, AGGREGATOR, [0, 0, 0xfe, 0xb1, 192, 0, 2, 1]),
                    attr(kept, COMMUNITIES, tag(A).to_be_bytes()),
                    // Route target 65201:1.
                    attr(kept, EXTENDED_COMMUNITIES, [0, 2, 0xfe, 0xb1, 0, 0, 0, 1]),
                    attr(
                        kept,
                        LARGE_COMMUNITIES,
                        [0, 0, 0xfe, 0xb1, 0, 0, 0, 1, 0, 0, 0, 2],
                    ),
                ],
                ..route(A)
            },
            &[
                AGGREGATOR,
                COMMUNITIES,
                EXTENDED_COMMUNITIES,
                LARGE_COMMUNITIES,
            ],
        ),
        passed_on(
            "partial bit: set on an unrecognised attribute",
            "If a path with an unrecognized transitive optional attribute is accepted and passed \
             to other BGP peers, then the unrecognized transitive optional attribute of that path \
             MUST be passed, along with the path, to other BGP peers with the Partial bit in the \
             Attribute Flags octet set to 1.",
            Route {
                extra: vec![attr(OPTIONAL_TRANSITIVE, UNRECOGNISED, [1, 2, 3])],
                ..route(A)
            },
            &[UNRECOGNISED],
        ),
    ]
}

/// Which prefixes the shared-attribute scenarios announce together.
const TOGETHER: [u8; 3] = [1, 2, 3];

/// Two UPDATEs, one a family, each with every prefix of [`TOGETHER`].
fn together(from: Sender, r: &Route) -> Vec<Event> {
    [0, 1]
        .map(|family| Event::AnnounceTogether {
            from,
            prefixes: TOGETHER.map(|n| prefixes(n)[family]).to_vec(),
            route: r.clone(),
        })
        .to_vec()
}

/// What `TOGETHER`'s prefixes must be held with, in both families; `None`
/// for one the receiver must not hold.
fn each_holds(routes: [Option<&Route>; 3]) -> Want {
    holds(TOGETHER.into_iter().zip(routes).flat_map(|(n, r)| {
        let sent = r.map(sent_on);
        prefixes(n)
            .into_iter()
            .filter_map(move |p| Some((p, sent.clone()?)))
    }))
}

/// Routes announced in one UPDATE, whose attributes a daemon may store once
/// for all of them, then changed, replaced and withdrawn one at a time: each
/// is still a route of its own.
#[allow(clippy::too_many_lines)] // a table
fn shared_attributes() -> Vec<Scenario> {
    let (best, fallback) = preferred_and_fallback();
    let step = |what, events, want| Step { what, events, want };
    let again = |from, n, r: &Route| prefixes(n).map(|p| announce(from, p, r)).to_vec();
    let gone = |from, n| {
        prefixes(n)
            .map(|prefix| Event::Withdraw { from, prefix })
            .to_vec()
    };
    let community = Route {
        communities: vec![tag(A), SECOND],
        ..best.clone()
    };
    let origin = Route {
        origin: INCOMPLETE,
        ..best.clone()
    };
    let path = Route {
        path: vec![speakers()[A].asn, 65201, 65202, 65203],
        ..best.clone()
    };
    let changed = scenario(
        "shared attributes: changing one route of an UPDATE leaves the others",
        "RFC 4271 §3.1",
        "The replacement route carries new (changed) attributes and has the same address prefix \
         as the original route.",
        vec![
            step(
                "three routes in one UPDATE",
                together(A, &best),
                each_holds([Some(&best); 3]),
            ),
            step(
                "the first with another community",
                again(A, 1, &community),
                each_holds([Some(&community), Some(&best), Some(&best)]),
            ),
            step(
                "the second with another ORIGIN",
                again(A, 2, &origin),
                each_holds([Some(&community), Some(&origin), Some(&best)]),
            ),
            step(
                "the third with another AS_PATH",
                again(A, 3, &path),
                each_holds([Some(&community), Some(&origin), Some(&path)]),
            ),
            step(
                "the first as it was",
                again(A, 1, &best),
                each_holds([Some(&best), Some(&origin), Some(&path)]),
            ),
            step(
                "all three alike again, in one UPDATE",
                together(A, &best),
                each_holds([Some(&best); 3]),
            ),
        ],
    );
    let withdrawn = scenario(
        "shared attributes: withdrawing one route of an UPDATE leaves the others",
        "RFC 4271 §3.1",
        "the IP prefix that expresses the destination for a previously advertised route can be \
         advertised in the WITHDRAWN ROUTES field in the UPDATE message, thus marking the \
         associated route as being no longer available for use",
        vec![
            step(
                "three routes in one UPDATE",
                together(A, &best),
                each_holds([Some(&best); 3]),
            ),
            step(
                "the second withdrawn",
                gone(A, 2),
                each_holds([Some(&best), None, Some(&best)]),
            ),
            step(
                "the first withdrawn",
                gone(A, 1),
                each_holds([None, None, Some(&best)]),
            ),
            step("the last withdrawn", gone(A, 3), holds([])),
            step(
                "the second announced again",
                again(A, 2, &best),
                each_holds([None, Some(&best), None]),
            ),
        ],
    );
    let mut both = together(A, &best);
    both.extend(together(B, &fallback));
    let mut without_a = each_holds([Some(&fallback); 3]);
    without_a.sessions[A] = SessionWant::Down;
    let mut back = vec![Event::Connect(A)];
    back.extend(together(A, &best));
    let replaced = scenario(
        "shared attributes: the next-best route replaces one route of an UPDATE",
        "RFC 4271 §9",
        "if the NLRI of the new route is identical to the one the route currently has stored in \
         the Adj-RIB-In, then the new route SHALL replace the older route in the Adj-RIB-In, \
         thus implicitly withdrawing the older route from service.",
        vec![
            step(
                "two senders, one UPDATE each",
                both,
                each_holds([Some(&best); 3]),
            ),
            step(
                "the best of the first withdrawn",
                gone(A, 1),
                each_holds([Some(&fallback), Some(&best), Some(&best)]),
            ),
            step(
                "the best of the second made the longer",
                again(A, 2, &path),
                each_holds([Some(&fallback), Some(&fallback), Some(&best)]),
            ),
            step("A's connection closed", vec![Event::Drop(A)], without_a),
            step(
                "A back, with one UPDATE",
                back,
                each_holds([Some(&best); 3]),
            ),
        ],
    );
    vec![changed, withdrawn, replaced]
}

const COMMUNITY_POLICY: &str = "A BGP speaker receiving a route with the COMMUNITIES path \
                                attribute may modify this attribute according to the local policy.";

fn policies() -> Vec<Scenario> {
    let sent = Route {
        communities: vec![tag(A), REMOVED],
        ..route(A)
    };
    let steps = |communities: Vec<u32>| {
        let expected = Route {
            communities,
            ..sent.clone()
        };
        vec![Step {
            what: "announced through the export policy",
            events: announce_all(A, &sent),
            want: all_hold(&expected),
        }]
    };
    vec![
        Scenario {
            policy: Policy::EditCommunities,
            ..scenario(
                "export policy: one community removed, one added",
                "RFC 1997",
                COMMUNITY_POLICY,
                steps(vec![tag(A), ADDED]),
            )
        },
        Scenario {
            policy: Policy::ReplaceCommunities,
            ..scenario(
                "export policy: the communities replaced",
                "RFC 1997",
                COMMUNITY_POLICY,
                steps(vec![ADDED]),
            )
        },
    ]
}

/// The reaction RFC 7606 requires.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reaction {
    TreatAsWithdraw,
    /// The malformed attribute dropped, the rest of the UPDATE used.
    Discard,
    /// NOTIFICATION with this code and subcode.
    Reset(u8, u8),
}

struct Malformed {
    name: &'static str,
    clause: &'static str,
    quote: &'static str,
    defect: Defect,
    reaction: Reaction,
    /// IPv4, IPv6.
    families: [bool; 2],
}

const BOTH: [bool; 2] = [true, true];
const V4: [bool; 2] = [true, false];
const V6: [bool; 2] = [false, true];

/// `AS_PATH` octets: `tail` after a correct sequence, so that the path still
/// starts with the sender's AS.
fn path_then(tail: &[u8]) -> RawAttr {
    let mut v = vec![2, 2];
    v.extend(speakers()[A].asn.to_be_bytes());
    v.extend(65201u32.to_be_bytes());
    v.extend(tail);
    attr(WELL_KNOWN, AS_PATH, v)
}

#[allow(clippy::too_many_lines)] // a table
fn treated_as_withdraw() -> Vec<Malformed> {
    let origin = "The attribute is considered malformed if its length is not 1 or if it has an \
                  undefined value [RFC4271]. An UPDATE message with a malformed ORIGIN attribute \
                  SHALL be handled using the approach of \"treat-as-withdraw\".";
    let as_path = "An UPDATE message with a malformed AS_PATH attribute SHALL be handled using \
                   the approach of \"treat-as-withdraw\".";
    let case = |name, clause, quote, defect, families| Malformed {
        name,
        clause,
        quote,
        defect,
        reaction: Reaction::TreatAsWithdraw,
        families,
    };
    let replace = |flags, code, value: &[u8]| Defect::Replace(attr(flags, code, value));
    vec![
        case(
            "ORIGIN value 3",
            "RFC 7606 §7.1",
            origin,
            replace(WELL_KNOWN, ORIGIN, &[3]),
            BOTH,
        ),
        case(
            "ORIGIN length 2",
            "RFC 7606 §7.1",
            origin,
            replace(WELL_KNOWN, ORIGIN, &[0, 0]),
            BOTH,
        ),
        case(
            "ORIGIN flagged optional",
            "RFC 7606 §3 c",
            "If the value of either the Optional or Transitive bits in the Attribute Flags is in \
             conflict with their specified values, then the attribute MUST be treated as \
             malformed and the \"treat-as-withdraw\" approach used",
            replace(OPTIONAL_TRANSITIVE, ORIGIN, &[IGP]),
            BOTH,
        ),
        case(
            "ORIGIN missing",
            "RFC 7606 §3 d",
            "If any of the well-known mandatory attributes are not present in an UPDATE message, \
             then \"treat-as-withdraw\" MUST be used.",
            Defect::Omit(ORIGIN),
            BOTH,
        ),
        case(
            "AS_PATH segment type 9",
            "RFC 7606 §7.2",
            as_path,
            Defect::Replace(path_then(&[9, 1, 0, 0, 0xfe, 0xb2])),
            BOTH,
        ),
        case(
            "AS_PATH segment overrun",
            "RFC 7606 §7.2",
            as_path,
            Defect::Replace(path_then(&[2, 2, 0, 0, 0xfe, 0xb2])),
            BOTH,
        ),
        case(
            "AS_PATH segment of length zero",
            "RFC 7606 §7.2",
            as_path,
            Defect::Replace(path_then(&[2, 0])),
            BOTH,
        ),
        case(
            "NEXT_HOP length 5",
            "RFC 7606 §7.3",
            "The attribute is considered malformed if its length is not 4 [RFC4271]. An UPDATE \
             message with a malformed NEXT_HOP attribute SHALL be handled using the approach of \
             \"treat-as-withdraw\".",
            replace(WELL_KNOWN, NEXT_HOP, &[198, 18, 0, 1, 0]),
            V4,
        ),
        case(
            "MULTI_EXIT_DISC length 3",
            "RFC 7606 §7.4",
            "The attribute is considered malformed if its length is not 4 [RFC4271]. An UPDATE \
             message with a malformed MULTI_EXIT_DISC attribute SHALL be handled using the \
             approach of \"treat-as-withdraw\".",
            replace(OPTIONAL, MED, &[0, 0, 1]),
            BOTH,
        ),
        case(
            "COMMUNITIES length 5",
            "RFC 7606 §7.8",
            "The Community attribute SHALL be considered malformed if its length is not a \
             non-zero multiple of 4. An UPDATE message with a malformed Community attribute \
             SHALL be handled using the approach of \"treat-as-withdraw\".",
            replace(OPTIONAL_TRANSITIVE, COMMUNITIES, &[0xfd, 0xe8, 0, 1, 0]),
            BOTH,
        ),
        case(
            "LARGE_COMMUNITIES length 11",
            "RFC 8092 §6",
            "A BGP UPDATE message with a malformed BGP Large Communities attribute SHALL be \
             handled using the approach of \"treat-as-withdraw\"",
            replace(OPTIONAL_TRANSITIVE, LARGE_COMMUNITIES, &[0; 11]),
            BOTH,
        ),
        case(
            "last attribute overruns the attributes",
            "RFC 7606 §4",
            "the length of the last encountered path attribute would cause the Total Attribute \
             Length to be exceeded [...] the \"treat-as-withdraw\" approach MUST be used",
            Defect::AttributeOverrun,
            BOTH,
        ),
    ]
}

fn discarded() -> Vec<Malformed> {
    let local_pref = "if the LOCAL_PREF attribute is received from an external neighbor, it SHALL \
                      be discarded using the approach of \"attribute discard\"";
    let case = |name, clause, quote, bad| Malformed {
        name,
        clause,
        quote,
        defect: Defect::Append(bad),
        reaction: Reaction::Discard,
        families: BOTH,
    };
    vec![
        case(
            "LOCAL_PREF length 3 from an external peer",
            "RFC 7606 §7.5",
            local_pref,
            attr(WELL_KNOWN, LOCAL_PREF, [0, 0, 200]),
        ),
        case(
            "ATOMIC_AGGREGATE length 1",
            "RFC 7606 §7.6",
            "The attribute SHALL be considered malformed if its length is not 0 [RFC4271]. An \
             UPDATE message with a malformed ATOMIC_AGGREGATE attribute SHALL be handled using \
             the approach of \"attribute discard\".",
            attr(WELL_KNOWN, ATOMIC_AGGREGATE, [0]),
        ),
        case(
            "AGGREGATOR length 7",
            "RFC 7606 §7.7",
            "An UPDATE message with a malformed AGGREGATOR attribute SHALL be handled using the \
             approach of \"attribute discard\".",
            attr(
                OPTIONAL_TRANSITIVE,
                AGGREGATOR,
                [0, 0, 0xfe, 0x4d, 10, 0, 0],
            ),
        ),
        case(
            "ORIGINATOR_ID length 3 from an external peer",
            "RFC 7606 §7.9",
            "if the ORIGINATOR_ID attribute is received from an external neighbor, it SHALL be \
             discarded using the approach of \"attribute discard\"",
            attr(OPTIONAL, ORIGINATOR_ID, [10, 0, 0]),
        ),
        case(
            "CLUSTER_LIST length 3 from an external peer",
            "RFC 7606 §7.10",
            "if the CLUSTER_LIST attribute is received from an external neighbor, it SHALL be \
             discarded using the approach of \"attribute discard\"",
            attr(OPTIONAL, CLUSTER_LIST, [10, 0, 0]),
        ),
        case(
            "COMMUNITIES twice",
            "RFC 7606 §3 g",
            "If any other attribute (whether recognized or unrecognized) appears more than once \
             in an UPDATE message, then all the occurrences of the attribute other than the \
             first one SHALL be discarded and the UPDATE message will continue to be processed.",
            attr(OPTIONAL_TRANSITIVE, COMMUNITIES, REMOVED.to_be_bytes()),
        ),
    ]
}

fn session_resets() -> Vec<Malformed> {
    let case = |name, clause, quote, defect, subcode, families| Malformed {
        name,
        clause,
        quote,
        defect,
        reaction: Reaction::Reset(3, subcode),
        families,
    };
    vec![
        case(
            "Total Attribute Length too large",
            "RFC 7606 §3 b",
            "If the Withdrawn Routes Length or Total Attribute Length is too large (i.e., if \
             Withdrawn Routes Length + Total Attribute Length + 23 exceeds the message Length), \
             then the Error Subcode MUST be set to Malformed Attribute List.",
            Defect::TotalLengthTooLarge,
            1,
            BOTH,
        ),
        case(
            "MP_REACH_NLRI twice",
            "RFC 7606 §3 g",
            "If the MP_REACH_NLRI attribute or the MP_UNREACH_NLRI [RFC4760] attribute appears \
             more than once in the UPDATE message, then a NOTIFICATION message MUST be sent \
             with the Error Subcode \"Malformed Attribute List\".",
            Defect::MpReachTwice,
            1,
            V6,
        ),
        case(
            "IPv4 prefix length 33",
            "RFC 7606 §3 j and §5.3; RFC 4271 §6.3",
            "The NLRI field in the UPDATE message is checked for syntactic validity. If the \
             field is syntactically incorrect, then the Error Subcode MUST be set to Invalid \
             Network Field.",
            Defect::PrefixLength33,
            10,
            V4,
        ),
    ]
}

/// A correct route, then a re-announcement with the defect, then (if the
/// session must have survived) a correct one again.
fn malformed_steps(prefix: Prefix, defect: &Defect, reaction: Reaction) -> Vec<Step> {
    let first = route(A);
    let changed = Route {
        communities: vec![tag(A), SECOND],
        ..route(A)
    };
    let mut want = match reaction {
        Reaction::Discard => holds([(prefix, sent_on(&changed))]),
        Reaction::TreatAsWithdraw | Reaction::Reset(..) => holds([]),
    };
    if let Reaction::Reset(code, subcode) = reaction {
        want.sessions[A] = SessionWant::Reset(code, subcode);
    }
    let mut steps = vec![
        Step {
            what: "a correct route",
            events: vec![announce(A, prefix, &first)],
            want: holds([(prefix, sent_on(&first))]),
        },
        Step {
            what: "the malformed UPDATE",
            events: vec![Event::Announce {
                from: A,
                prefix,
                route: changed,
                defect: Some(defect.clone()),
            }],
            want,
        },
    ];
    if !matches!(reaction, Reaction::Reset(..)) {
        steps.push(Step {
            what: "a correct route again",
            events: vec![announce(A, prefix, &first)],
            want: holds([(prefix, sent_on(&first))]),
        });
    }
    steps
}

fn malformed() -> Vec<Scenario> {
    let mut out = Vec::new();
    for m in treated_as_withdraw()
        .into_iter()
        .chain(discarded())
        .chain(session_resets())
    {
        let reaction = match m.reaction {
            Reaction::TreatAsWithdraw => "treat-as-withdraw",
            Reaction::Discard => "attribute discard",
            Reaction::Reset(..) => "session reset",
        };
        for ((prefix, family), wanted) in prefixes(1)
            .into_iter()
            .zip(["IPv4", "IPv6"])
            .zip(m.families)
        {
            if wanted {
                out.push(scenario(
                    &format!("{reaction}: {} ({family})", m.name),
                    m.clause,
                    m.quote,
                    malformed_steps(prefix, &m.defect, m.reaction),
                ));
            }
        }
    }
    out.push(local_pref_does_not_win());
    out
}

/// A well-formed `LOCAL_PREF` from an external peer, on the route that must
/// lose: discarded means it has no part in the choice either.
fn local_pref_does_not_win() -> Scenario {
    let (best, other) = preferred_and_fallback();
    let other_with_pref = |prefix| Event::Announce {
        from: B,
        prefix,
        route: other.clone(),
        defect: Some(Defect::Append(attr(
            WELL_KNOWN,
            LOCAL_PREF,
            500u32.to_be_bytes(),
        ))),
    };
    scenario(
        "attribute discard: LOCAL_PREF 500 from an external peer does not win",
        "RFC 7606 §7.5",
        "if the LOCAL_PREF attribute is received from an external neighbor, it SHALL be \
         discarded using the approach of \"attribute discard\"",
        vec![
            Step {
                what: "the longer path, with LOCAL_PREF 500",
                events: prefixes(1).map(other_with_pref).to_vec(),
                want: all_hold(&other),
            },
            Step {
                what: "the shorter path, without",
                events: announce_all(A, &best),
                want: all_hold(&best),
            },
        ],
    )
}

fn by_name(name: &str) -> Scenario {
    tie_breakers()
        .into_iter()
        .chain([older_route_does_not_win()])
        .chain(withdrawals())
        .chain([peer_flap()])
        .chain(shared_attributes())
        .chain(partial_bit())
        .chain(policies())
        .chain(malformed())
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("no scenario {name:?}"))
}

/// One wrong expectation or altered event stream per class of verdict. A
/// harness that misses one cannot be believed about that class.
#[allow(clippy::too_many_lines)] // a table
fn controls() -> Vec<Scenario> {
    let control = |name: &str, of: &str, step, caught_by, alter: &dyn Fn(&mut Scenario)| {
        let mut s = by_name(of);
        s.name = format!("control: {name}");
        s.control = Some(Control { step, caught_by });
        alter(&mut s);
        s
    };
    // The step that sends the malformed UPDATE.
    let bad = 1;
    vec![
        control(
            "the longer AS_PATH expected to win",
            "best path: shortest AS_PATH",
            1,
            |d| {
                matches!(
                    d,
                    Diff::Attribute {
                        field: "AS_PATH",
                        ..
                    }
                )
            },
            &|s| {
                let longer = s.steps[0].want.routes[&prefixes(1)[0]].clone();
                for p in prefixes(1) {
                    s.steps[1].want.routes.insert(p, longer.clone());
                }
            },
        ),
        control(
            "the withdrawal never sent",
            "withdraw: the only route is withdrawn, then announced again",
            1,
            |d| matches!(d, Diff::Unexpected { .. }),
            &|s| s.steps[1].events.clear(),
        ),
        control(
            "the peer never lost",
            "peer flap: a lost peer's routes go, and return with it",
            1,
            |d| matches!(d, Diff::Unexpected { .. }),
            &|s| s.steps[1].events.clear(),
        ),
        control(
            "the change of one route expected on its UPDATE's others",
            "shared attributes: changing one route of an UPDATE leaves the others",
            1,
            |d| {
                matches!(
                    d,
                    Diff::Attribute {
                        field: "COMMUNITIES",
                        ..
                    }
                )
            },
            &|s| {
                let changed = s.steps[1].want.routes[&prefixes(1)[0]].clone();
                for a in s.steps[1].want.routes.values_mut() {
                    *a = changed.clone();
                }
            },
        ),
        control(
            "the Partial bit never set by an earlier AS",
            "partial bit: set by an earlier AS, it is kept",
            0,
            |d| {
                matches!(
                    d,
                    Diff::Attribute {
                        field: "Partial bit",
                        ..
                    }
                )
            },
            &|s| {
                for e in &mut s.steps[0].events {
                    if let Event::Announce { route, .. } = e {
                        for a in &mut route.extra {
                            a.flags &= !PARTIAL;
                        }
                    }
                }
            },
        ),
        control(
            "the communities expected unchanged",
            "export policy: one community removed, one added",
            0,
            |d| {
                matches!(
                    d,
                    Diff::Attribute {
                        field: "COMMUNITIES",
                        ..
                    }
                )
            },
            &|s| {
                for a in s.steps[0].want.routes.values_mut() {
                    a.communities = [tag(A), REMOVED].into();
                }
            },
        ),
        control(
            "treat-as-withdraw expected of a correct UPDATE",
            "treat-as-withdraw: ORIGIN value 3 (IPv4)",
            bad,
            |d| matches!(d, Diff::Unexpected { .. }),
            &remove_defects,
        ),
        control(
            "attribute discard expected of a correct ATOMIC_AGGREGATE",
            "attribute discard: ATOMIC_AGGREGATE length 1 (IPv4)",
            bad,
            |d| {
                matches!(
                    d,
                    Diff::Attribute {
                        field: "attribute 6",
                        ..
                    }
                )
            },
            &|s| {
                for e in &mut s.steps[1].events {
                    if let Event::Announce { defect, .. } = e {
                        *defect = Some(Defect::Append(attr(WELL_KNOWN, ATOMIC_AGGREGATE, [])));
                    }
                }
            },
        ),
        control(
            "a session reset expected of a correct UPDATE",
            "session reset: Total Attribute Length too large (IPv4)",
            bad,
            |d| matches!(d, Diff::Session { .. }),
            &remove_defects,
        ),
        control(
            "nothing announced, nothing expected",
            "withdraw: the only route is withdrawn, then announced again",
            0,
            |d| matches!(d, Diff::NothingObserved),
            &|s| {
                s.steps.truncate(1);
                s.steps[0].events.clear();
                s.steps[0].want.routes.clear();
            },
        ),
    ]
}

fn remove_defects(s: &mut Scenario) {
    for e in s.steps.iter_mut().flat_map(|s| &mut s.events) {
        if let Event::Announce { defect, .. } = e {
            *defect = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// §9.1.2.2's criteria, in its order, as numbers of which the lowest is
    /// preferred: written from the RFC for this test, for two routes.
    /// Returns the first criterion that decides, the winner, and whether
    /// every later one that also decides would choose the other route.
    fn decide(sp: &[Speaker; SENDERS], a: &Route, b: &Route) -> (char, Sender, bool) {
        let same_as = a.path[0] == b.path[0];
        let med = |r: &Route| if same_as { r.med.unwrap_or(0) } else { 0 };
        let criteria = [
            ('a', a.path.len(), b.path.len()),
            ('b', a.origin.into(), b.origin.into()),
            ('c', med(a) as usize, med(b) as usize),
            (
                'f',
                u32::from(sp[A].id) as usize,
                u32::from(sp[B].id) as usize,
            ),
            ('g', A, B),
        ];
        let mut deciding = criteria
            .iter()
            .filter(|(_, a, b)| a != b)
            .map(|(rule, a, b)| (*rule, if a < b { A } else { B }));
        let (rule, winner) = deciding.next().expect("addresses differ");
        (rule, winner, deciding.all(|(_, w)| w != winner))
    }

    /// Each tie-breaker scenario is decided by the rule its clause names,
    /// for the sender it expects, and a daemon that skips the rule would
    /// choose the other: a wrong result names the rule.
    #[test]
    fn each_tie_breaker_is_decided_by_the_rule_it_names() {
        for s in tie_breakers() {
            let mut sent: BTreeMap<Prefix, [Option<Route>; 2]> = BTreeMap::new();
            for e in s.steps.iter().flat_map(|s| &s.events) {
                let Event::Announce {
                    from,
                    prefix,
                    route,
                    ..
                } = e
                else {
                    panic!("{}: only announcements", s.name)
                };
                assert_eq!(route.path[0], s.speakers[*from].asn, "{}", s.name);
                sent.entry(*prefix).or_default()[*from] = Some(route.clone());
            }
            assert_eq!(sent.len(), 4, "{}", s.name);
            for (prefix, routes) in sent {
                let [Some(a), Some(b)] = routes else {
                    panic!("{}: both senders announce {prefix}", s.name)
                };
                let (rule, winner, discriminates) = decide(&s.speakers, &a, &b);
                let (winner, loser) = if winner == A { (&a, &b) } else { (&b, &a) };
                assert_eq!(
                    s.steps[1].want.routes[&prefix],
                    sent_on(winner),
                    "{}: {prefix}",
                    s.name
                );
                if s.name.contains("not compared") {
                    // Decided by the identifier because MED must not be.
                    assert_eq!(rule, 'f');
                    assert!(winner.med > loser.med);
                } else {
                    assert!(s.clause.ends_with(rule), "{}: decided by {rule}", s.name);
                    assert!(discriminates, "{}", s.name);
                }
            }
        }
    }

    #[test]
    fn names_are_unique_and_every_scenario_quotes_its_clause() {
        let all = all();
        let names: std::collections::BTreeSet<_> = all.iter().map(|s| &s.name).collect();
        assert_eq!(names.len(), all.len());
        for s in &all {
            assert!(s.clause.starts_with("RFC ") && !s.quote.is_empty());
            assert!(!s.steps.is_empty(), "{}", s.name);
        }
    }

    /// Every scenario that is not a control expects some route at some
    /// point: one that expects nothing throughout could only "pass" by
    /// observing nothing.
    #[test]
    fn every_scenario_expects_a_route() {
        for s in all().iter().filter(|s| s.control.is_none()) {
            assert!(
                s.steps.iter().any(|s| !s.want.routes.is_empty()),
                "{}",
                s.name
            );
        }
    }

    /// The issue's classes each have a control, and each differs from the
    /// scenario it was made from.
    #[test]
    fn controls_alter_their_scenario() {
        let all = all();
        let controls: Vec<_> = all.iter().filter(|s| s.control.is_some()).collect();
        assert_eq!(controls.len(), 10);
        for c in controls {
            assert!(
                c.control.expect("a control").step < c.steps.len(),
                "{}",
                c.name
            );
            let same = all.iter().any(|s| {
                s.control.is_none()
                    && s.steps.len() == c.steps.len()
                    && s.steps
                        .iter()
                        .zip(&c.steps)
                        .all(|(x, y)| x.events == y.events && x.want == y.want)
            });
            assert!(!same, "{} is an unaltered scenario", c.name);
        }
    }

    /// The attributes a route must arrive with, written out.
    #[test]
    fn what_is_sent_on_follows_rfc_4271_section_5() {
        let r = Route {
            med: Some(100),
            ..route(A)
        };
        let a = sent_on(&r);
        assert_eq!(a.as_path, "65002 65101 65201");
        assert_eq!((a.origin, a.med, a.local_pref), (Some(IGP), None, None));
        assert_eq!(a.communities, [0xfde8_0001].into());
    }
}
