//! What the receiver has been sent, compared with what must hold. Pure, so
//! every verdict is tested without a daemon.
//!
//! **Markers.** A daemon that has sent nothing yet looks like one that
//! rightly sends nothing. So after each step's events every sender whose
//! session should be up announces one more route per family, a marker. A
//! sender's UPDATEs are processed in order, so a marker at the receiver
//! means that sender's events have been processed. A step is met only once
//! every marker has arrived.

use std::{
    collections::BTreeMap,
    fmt,
    net::{Ipv4Addr, Ipv6Addr},
};

use super::{
    cases::{Control, NAMES, SENDERS, Sender},
    wire::{self, Attrs, Prefix},
};

/// A sender's marker prefixes for a step, IPv4 and IPv6.
pub fn markers(step: usize, from: Sender) -> [Prefix; 2] {
    let n = u8::try_from(1 + step * SENDERS + from).expect("a scenario has few steps");
    [
        Prefix::new(Ipv4Addr::new(192, 0, 2, n), 32),
        Prefix::new(
            Ipv6Addr::new(0x2001, 0xdb8, 0xffff, 0, 0, 0, 0, n.into()),
            128,
        ),
    ]
}

fn is_marker(p: &Prefix) -> bool {
    matches!(p.len, 32 | 128)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionWant {
    Up,
    /// Closed by the harness: nothing to check.
    Down,
    /// Ended by the daemon with this NOTIFICATION code and subcode.
    Reset(u8, u8),
}

/// What must hold after a step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Want {
    /// Exactly the routes the receiver holds, markers aside.
    pub routes: BTreeMap<Prefix, Attrs>,
    pub sessions: [SessionWant; SENDERS],
}

/// A session as the sender's or receiver's end sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Session {
    pub up: bool,
    pub notification: Option<(u8, u8)>,
}

impl fmt::Display for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.up, self.notification) {
            (true, _) => write!(f, "up"),
            (false, Some((c, s))) => write!(f, "ended by NOTIFICATION {c}/{s}"),
            (false, None) => write!(f, "closed without a NOTIFICATION"),
        }
    }
}

/// The routes the receiver holds, from the UPDATEs it was sent.
#[derive(Debug, Default)]
pub struct Seen {
    pub routes: BTreeMap<Prefix, Attrs>,
    /// Whether any route other than a marker was ever announced.
    any_route: bool,
    errors: Vec<String>,
}

impl Seen {
    pub fn apply(&mut self, body: &[u8]) {
        let u = match wire::decode(body) {
            Ok(u) => u,
            Err(e) => {
                self.errors.push(e);
                return;
            }
        };
        for p in &u.withdrawn {
            self.routes.remove(p);
        }
        for p in u.announced {
            self.any_route |= !is_marker(&p);
            self.routes.insert(p, u.attrs.clone());
        }
    }
}

/// One way an outcome differs from what must hold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Diff {
    /// A route the receiver must hold and does not.
    Missing(Prefix),
    /// A route the receiver holds and must not.
    Unexpected { prefix: Prefix, as_path: String },
    Attribute {
        prefix: Prefix,
        field: &'static str,
        want: String,
        got: String,
    },
    Session {
        who: &'static str,
        want: String,
        got: String,
    },
    /// This sender's marker did not arrive.
    Marker { from: &'static str, prefix: Prefix },
    /// The receiver was sent an UPDATE it cannot read.
    Unreadable(String),
    /// No route but markers was sent in the whole scenario.
    NothingObserved,
}

impl fmt::Display for Diff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(p) => write!(f, "{p} missing"),
            Self::Unexpected { prefix, as_path } => {
                write!(f, "{prefix} still held or wrongly sent (AS_PATH {as_path})")
            }
            Self::Attribute {
                prefix,
                field,
                want,
                got,
            } => write!(f, "{prefix} {field}: want {want}, got {got}"),
            Self::Session { who, want, got } => {
                write!(f, "session {who}: want {want}, got {got}")
            }
            Self::Marker { from, prefix } => write!(f, "{from}'s marker {prefix} missing"),
            Self::Unreadable(e) => write!(f, "an unreadable UPDATE: {e}"),
            Self::NothingObserved => write!(f, "no route observed in the whole scenario"),
        }
    }
}

fn communities(a: &Attrs) -> String {
    let v: Vec<String> = a
        .communities
        .iter()
        .map(|c| format!("{}:{}", c >> 16, c & 0xffff))
        .collect();
    format!("[{}]", v.join(" "))
}

fn attribute_name(code: u8) -> &'static str {
    match code {
        wire::ATOMIC_AGGREGATE => "attribute 6",
        wire::AGGREGATOR => "attribute 7",
        wire::ORIGINATOR_ID => "attribute 9",
        wire::CLUSTER_LIST => "attribute 10",
        wire::LARGE_COMMUNITIES => "attribute 32",
        _ => "another attribute",
    }
}

fn attribute_diffs(prefix: Prefix, want: &Attrs, got: &Attrs) -> Vec<Diff> {
    let opt = |v: Option<u32>| v.map_or("none".into(), |v| v.to_string());
    let origin = |a: &Attrs| opt(a.origin.map(u32::from));
    let mut fields = vec![
        ("ORIGIN", origin(want), origin(got)),
        ("AS_PATH", want.as_path.clone(), got.as_path.clone()),
        ("MULTI_EXIT_DISC", opt(want.med), opt(got.med)),
        ("LOCAL_PREF", opt(want.local_pref), opt(got.local_pref)),
        ("COMMUNITIES", communities(want), communities(got)),
    ];
    let codes: std::collections::BTreeSet<u8> = want
        .others
        .keys()
        .chain(got.others.keys())
        .copied()
        .collect();
    for code in codes {
        let hex = |a: &Attrs| {
            a.others
                .get(&code)
                .map_or("absent".into(), |v| format!("type {code} {v:02x?}"))
        };
        fields.push((attribute_name(code), hex(want), hex(got)));
    }
    if want.partial.is_some() {
        let types = |a: &Attrs| {
            format!(
                "on types {:?}",
                a.partial.iter().flatten().collect::<Vec<_>>()
            )
        };
        fields.push(("Partial bit", types(want), types(got)));
    }
    fields
        .into_iter()
        .filter(|(_, want, got)| want != got)
        .map(|(field, want, got)| Diff::Attribute {
            prefix,
            field,
            want,
            got,
        })
        .collect()
}

/// Every way what the receiver holds after step `step`, and the sessions,
/// differ from `want`.
pub fn compare(
    step: usize,
    want: &Want,
    seen: &Seen,
    senders: &[Session; SENDERS],
    receiver: Session,
) -> Vec<Diff> {
    let mut out = Vec::new();
    for (from, (want, got)) in want.sessions.iter().zip(senders).enumerate() {
        let (ok, want_text) = match *want {
            SessionWant::Up => (got.up, "up".to_string()),
            SessionWant::Down => (true, String::new()),
            SessionWant::Reset(c, s) => (
                !got.up && got.notification == Some((c, s)),
                format!("NOTIFICATION {c}/{s}"),
            ),
        };
        if !ok {
            out.push(Diff::Session {
                who: NAMES[from],
                want: want_text,
                got: got.to_string(),
            });
        }
        if *want == SessionWant::Up {
            for p in markers(step, from) {
                if !seen.routes.contains_key(&p) {
                    out.push(Diff::Marker {
                        from: NAMES[from],
                        prefix: p,
                    });
                }
            }
        }
    }
    if !receiver.up {
        out.push(Diff::Session {
            who: "receiver",
            want: "up".into(),
            got: receiver.to_string(),
        });
    }
    out.extend(seen.errors.iter().cloned().map(Diff::Unreadable));
    for (p, attrs) in &want.routes {
        match seen.routes.get(p) {
            None => out.push(Diff::Missing(*p)),
            Some(got) => out.extend(attribute_diffs(*p, attrs, got)),
        }
    }
    for (p, attrs) in &seen.routes {
        if !is_marker(p) && !want.routes.contains_key(p) {
            out.push(Diff::Unexpected {
                prefix: *p,
                as_path: attrs.as_path.clone(),
            });
        }
    }
    out
}

/// A scenario's outcome for one daemon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Matches,
    /// The first step (its index) that did not hold, and how.
    Differs(usize, Vec<Diff>),
    /// No outcome: the daemon or a session did not start.
    CouldNotRun(String),
    /// The daemon has no setting for what the scenario needs.
    NotExpressible(&'static str),
}

/// The verdict of a scenario whose steps `steps` in all gave `failed`, the
/// first step that did not hold, if any. One in which no route was ever
/// observed proves nothing, whatever its steps expected.
pub fn judge(failed: Option<(usize, Vec<Diff>)>, steps: usize, seen: &Seen) -> Verdict {
    match failed {
        Some((step, diffs)) => Verdict::Differs(step, diffs),
        None if !seen.any_route => {
            Verdict::Differs(steps.saturating_sub(1), vec![Diff::NothingObserved])
        }
        None => Verdict::Matches,
    }
}

/// Whether a control was caught: a difference in its step, of its kind.
pub fn caught(control: &Control, verdict: &Verdict) -> bool {
    matches!(verdict, Verdict::Differs(step, diffs)
        if *step == control.step && diffs.iter().any(control.caught_by))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reference::{
        cases::{self, A, B, Event, Scenario},
        wire::{NextHops, Route, announce, withdraw},
    };

    const UP: Session = Session {
        up: true,
        notification: None,
    };
    const NH: NextHops = NextHops {
        v4: Ipv4Addr::new(198, 18, 0, 1),
        v6: Ipv6Addr::LOCALHOST,
    };

    fn named(name: &str) -> Scenario {
        cases::all()
            .into_iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("no {name}"))
    }

    fn send(seen: &mut Seen, p: Prefix, a: &Attrs) {
        let flags = |code: &u8| {
            let partial = a.partial.iter().flatten().any(|c| c == code);
            wire::OPTIONAL_TRANSITIVE | if partial { wire::PARTIAL } else { 0 }
        };
        // Sent here, not by `announce`, which gives them no Partial bit.
        let communities: Vec<u8> = a.communities.iter().flat_map(|c| c.to_be_bytes()).collect();
        let r = Route {
            origin: a.origin.unwrap(),
            path: a.as_path.split(' ').map(|n| n.parse().unwrap()).collect(),
            med: a.med,
            communities: vec![],
            extra: std::iter::once((&wire::COMMUNITIES, &communities))
                .filter(|(_, v)| !v.is_empty())
                .chain(&a.others)
                .map(|(c, v)| wire::attr(flags(c), *c, v.clone()))
                .collect(),
        };
        seen.apply(&announce(&[p], &r, NH, None)[19..]);
    }

    fn send_markers(seen: &mut Seen, step: usize, want: &Want) {
        let attrs = Attrs {
            origin: Some(0),
            as_path: "65002 65101".into(),
            ..Attrs::default()
        };
        for (from, w) in want.sessions.iter().enumerate() {
            if *w == SessionWant::Up {
                for p in markers(step, from) {
                    send(seen, p, &attrs);
                }
            }
        }
    }

    /// Plays the UPDATEs of a daemon that does what each step wants.
    fn play_correctly(s: &Scenario) -> Verdict {
        let mut seen = Seen::default();
        for (i, step) in s.steps.iter().enumerate() {
            let gone: Vec<Prefix> = seen
                .routes
                .keys()
                .filter(|p| !is_marker(p) && !step.want.routes.contains_key(p))
                .copied()
                .collect();
            for p in gone {
                seen.apply(&withdraw(p)[19..]);
            }
            for (p, a) in &step.want.routes {
                send(&mut seen, *p, a);
            }
            send_markers(&mut seen, i, &step.want);
            let sessions = step.want.sessions.map(|w| match w {
                SessionWant::Up => UP,
                SessionWant::Down => Session {
                    up: false,
                    notification: None,
                },
                SessionWant::Reset(c, s) => Session {
                    up: false,
                    notification: Some((c, s)),
                },
            });
            let diffs = compare(i, &step.want, &seen, &sessions, UP);
            if !diffs.is_empty() {
                return judge(Some((i, diffs)), s.steps.len(), &seen);
            }
        }
        judge(None, s.steps.len(), &seen)
    }

    #[test]
    fn the_wanted_outcome_matches_in_every_scenario() {
        for s in cases::all().iter().filter(|s| s.control.is_none()) {
            assert_eq!(play_correctly(s), Verdict::Matches, "{}", s.name);
        }
    }

    /// The first step of the first scenario, met, for the tests to break.
    fn met() -> (Want, Seen) {
        let want = named("best path: shortest AS_PATH").steps[0].want.clone();
        let mut seen = Seen::default();
        for (p, a) in &want.routes {
            send(&mut seen, *p, a);
        }
        send_markers(&mut seen, 0, &want);
        assert_eq!(compare(0, &want, &seen, &[UP; 3], UP), []);
        (want, seen)
    }

    #[test]
    fn an_empty_table_is_never_a_match() {
        let (want, _) = met();
        let diffs = compare(0, &want, &Seen::default(), &[UP; 3], UP);
        assert_eq!(
            diffs
                .iter()
                .filter(|d| matches!(d, Diff::Missing(_)))
                .count(),
            4
        );
        assert_eq!(
            diffs
                .iter()
                .filter(|d| matches!(d, Diff::Marker { .. }))
                .count(),
            6
        );
        // Not even where nothing is expected: the markers are.
        let nothing = Want {
            routes: BTreeMap::new(),
            ..want
        };
        assert_eq!(
            compare(0, &nothing, &Seen::default(), &[UP; 3], UP).len(),
            6
        );
    }

    #[test]
    fn a_scenario_with_markers_only_observed_nothing() {
        let mut seen = Seen::default();
        let want = Want {
            routes: BTreeMap::new(),
            sessions: [SessionWant::Up; SENDERS],
        };
        send_markers(&mut seen, 0, &want);
        assert_eq!(compare(0, &want, &seen, &[UP; 3], UP), []);
        assert_eq!(
            judge(None, 1, &seen),
            Verdict::Differs(0, vec![Diff::NothingObserved])
        );
    }

    #[test]
    fn a_withdrawn_route_is_missing_and_one_kept_is_unexpected() {
        let (mut want, mut seen) = met();
        let p = *want.routes.keys().next().unwrap();
        seen.apply(&withdraw(p)[19..]);
        assert_eq!(compare(0, &want, &seen, &[UP; 3], UP), [Diff::Missing(p)]);
        let a = want.routes.remove(&p).unwrap();
        send(&mut seen, p, &a);
        assert!(matches!(
            compare(0, &want, &seen, &[UP; 3], UP)[..],
            [Diff::Unexpected { prefix, .. }] if prefix == p
        ));
    }

    /// Each normalised attribute is compared: changing it alone is one
    /// difference that names it.
    #[test]
    fn each_attribute_difference_is_named() {
        type Change = fn(&mut Attrs);
        let (want, seen) = met();
        let p = *want.routes.keys().next().unwrap();
        let changes: [(&str, Change); 7] = [
            ("ORIGIN", |a| a.origin = Some(2)),
            ("AS_PATH", |a| a.as_path.push_str(" 1")),
            ("MULTI_EXIT_DISC", |a| a.med = Some(0)),
            ("LOCAL_PREF", |a| a.local_pref = Some(100)),
            ("COMMUNITIES", |a| a.communities.clear()),
            ("attribute 9", |a| {
                a.others.insert(9, vec![1]);
            }),
            ("Partial bit", |a| a.partial = Some([8].into())),
        ];
        for (name, change) in changes {
            let mut want = want.clone();
            change(want.routes.get_mut(&p).unwrap());
            let diffs = compare(0, &want, &seen, &[UP; 3], UP);
            assert!(
                matches!(&diffs[..], [Diff::Attribute { field, prefix, .. }]
                    if *field == name && *prefix == p),
                "{name}: {diffs:?}"
            );
        }
    }

    #[test]
    fn a_session_must_end_as_expected() {
        let (want, seen) = met();
        let ended = |notification| Session {
            up: false,
            notification,
        };
        // Up expected.
        let diffs = compare(0, &want, &seen, &[ended(Some((3, 1))), UP, UP], UP);
        assert!(matches!(diffs[..], [Diff::Session { who: "A", .. }]));
        // The receiver's own session.
        let diffs = compare(0, &want, &seen, &[UP; 3], ended(None));
        assert!(matches!(
            diffs[..],
            [Diff::Session {
                who: "receiver",
                ..
            }]
        ));
        // A reset expected: only that code and subcode will do.
        let mut reset = want;
        reset.sessions[A] = SessionWant::Reset(3, 1);
        for (got, ok) in [
            (UP, false),
            (ended(None), false),
            (ended(Some((3, 10))), false),
            (ended(Some((3, 1))), true),
        ] {
            let diffs = compare(0, &reset, &seen, &[got, UP, UP], UP);
            assert_eq!(diffs.is_empty(), ok, "{got}: {diffs:?}");
        }
    }

    #[test]
    fn an_unreadable_update_is_a_difference() {
        let (want, mut seen) = met();
        seen.apply(&[0, 0, 0, 9, 1]);
        assert!(matches!(
            compare(0, &want, &seen, &[UP; 3], UP)[..],
            [Diff::Unreadable(_)]
        ));
    }

    /// A daemon that behaves exactly as the unaltered scenario wants is
    /// reported as different by every control made with a wrong
    /// expectation. (Controls with altered events need a daemon.)
    #[test]
    fn a_wrong_expectation_is_caught_and_a_right_one_is_not() {
        for (control, of) in [
            (
                "control: the longer AS_PATH expected to win",
                "best path: shortest AS_PATH",
            ),
            (
                "control: the communities expected unchanged",
                "export policy: one community removed, one added",
            ),
        ] {
            let (c, right) = (named(control), named(of));
            let mark = c.control.unwrap();
            let mut seen = Seen::default();
            for (p, a) in &right.steps[mark.step].want.routes {
                send(&mut seen, *p, a);
            }
            let want = &c.steps[mark.step].want;
            send_markers(&mut seen, mark.step, want);
            let diffs = compare(mark.step, want, &seen, &[UP; 3], UP);
            let verdict = judge(Some((mark.step, diffs)), c.steps.len(), &seen);
            assert!(caught(&mark, &verdict), "{control}: {verdict:?}");

            assert!(!caught(&mark, &Verdict::Matches));
            assert!(!caught(&mark, &Verdict::CouldNotRun("x".into())));
            let elsewhere = Verdict::Differs(mark.step, vec![Diff::NothingObserved]);
            assert!(!caught(&mark, &elsewhere));
        }
    }

    #[test]
    fn markers_are_distinct_and_never_test_prefixes() {
        let all = cases::all();
        let steps = all.iter().map(|s| s.steps.len()).max().unwrap();
        let mut seen = std::collections::BTreeSet::new();
        for step in 0..steps {
            for from in [A, B, 2] {
                for p in markers(step, from) {
                    assert!(is_marker(&p) && seen.insert(p));
                }
            }
        }
        for e in all.iter().flat_map(|s| &s.steps).flat_map(|s| &s.events) {
            match e {
                Event::Announce { prefix, .. } | Event::Withdraw { prefix, .. } => {
                    assert!(!is_marker(prefix));
                }
                Event::AnnounceTogether { prefixes, .. } => {
                    assert!(!prefixes.iter().any(is_marker));
                }
                Event::Drop(_) | Event::Connect(_) => {}
            }
        }
    }
}
