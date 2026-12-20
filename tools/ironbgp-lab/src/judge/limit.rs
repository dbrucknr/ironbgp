//! The router's maximum-prefix limit crossed (#287), and ironbgpd's own
//! limit on originated routes (ADR-093) keeping a controller below it: what
//! each action of the limit does to the blocks already in place, what
//! ironbgpd does afterwards, and what brings the blocks back.
//!
//! The expected results are the vendors' and the RFCs' ([`returns`] and the
//! checks quote them), never what an earlier run showed. The checks are pure
//! functions of the harness's record ([`Limited`]) and the session capture;
//! the second half of the file drives the lab. `lab/frr-judge/README.md`,
//! "The router's maximum-prefix limit".

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::checks::{Check, first_opens, n_exchanged};
use super::driver::{Mutant, Req, Try};
use super::model::{Family, Net, refused};
use super::router::Kind as Router;
use super::scenarios::{Ctx, attrs, refused_prefix, small};
use super::wire::{Capture, Kind};
use crate::exec::{docker_exec, now, run};

/// The router's limit, per family. A value made up for the lab.
pub const ROUTER_LIMIT: usize = 100;
/// ironbgpd's own limit, per family, in `limit-own`.
pub const OWN_LIMIT: usize = 90;
/// The routes in place before the limit is crossed: each family is below
/// the limit, and the two together are above it.
const BASE: [(Family, usize); 2] = [(Family::Ipv4, 80), (Family::Ipv6, 60)];
/// The IPv4 burst that crosses it.
const BURST: usize = 40;
/// The wait the `limit-timer` routers are given before the session may come
/// back: the shortest all three accept.
const TIMER_S: f64 = 60.0;

/// What the router is configured to do at its limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Action {
    /// Log, and take every route.
    Warn,
    /// End the session, with no time set for its return.
    Teardown,
    /// End the session and allow it back after `TIMER_S`.
    Timer,
    /// Keep the session and drop what is over the limit (XR, Junos).
    Discard,
    /// Keep the session and hide what is over the limit (Junos).
    Hide,
}

/// A limit scenario.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    At(Action),
    /// Which routes the limit counts ([`Counted`]).
    Counts,
    /// ironbgpd's own limit below the router's.
    Own,
}

impl Mode {
    /// Whether the scenario ends the session by crossing the limit.
    #[must_use]
    pub fn ends_sessions(self) -> bool {
        matches!(
            self,
            Mode::At(Action::Teardown | Action::Timer) | Mode::Counts
        )
    }

    /// What the router's limit does in it.
    #[must_use]
    pub fn router_action(self) -> Action {
        match self {
            Mode::At(a) => a,
            Mode::Counts | Mode::Own => Action::Teardown,
        }
    }

    /// Whether one of the judge's other verdicts holds in it. Where the limit
    /// ends sessions, requests are made while there is none for a minute or
    /// more, and a session can end inside its first update: the latency and
    /// End-of-RIB verdicts are about neither.
    #[must_use]
    pub fn keeps(self, id: &str) -> bool {
        !self.ends_sessions()
            || !(id.starts_with("judge.latency.") || id.starts_with("judge.gr.eor."))
    }

    /// The verdicts a run of it declares, beside the judge's own.
    #[must_use]
    pub fn declared(self) -> &'static [&'static str] {
        match self {
            Mode::At(Action::Teardown | Action::Timer) => &[ROUTER, RECOVERY, VISIBLE],
            Mode::At(_) => &[ROUTER, RECOVERY],
            Mode::Counts => &[COUNTS],
            Mode::Own => &[OWN],
        }
    }
}

/// Which routes a limit statement counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Counted {
    /// Every route received, those the import policy refuses included.
    Received,
    /// Only the routes the import policy accepts.
    Accepted,
}

/// The limit statements `router` has, by what its documentation says they
/// count.
///
/// - FRR: "If force is set, then ALL prefixes are counted for maximum
///   instead of accepted only".
/// - IOS XR: one statement. Cisco says "the number of prefixes that are
///   received from a neighbor for a given address family", without saying
///   whether refused ones count; draft-sas-idr-maxprefix-inbound-05's table of
///   implementations has it as a limit after the import policy, and no other.
///   `limit-teardown` shows that the same statement does end the session.
/// - Junos: `accepted-prefix-limit` is "identical to the prefix-limit
///   functionality except that it operates against accepted prefixes rather
///   than received prefixes".
#[must_use]
pub fn statements(router: Router) -> &'static [Counted] {
    match router {
        Router::Frr => &[Counted::Accepted, Counted::Received],
        Router::Xrd => &[Counted::Accepted],
        Router::Vjunos => &[Counted::Received, Counted::Accepted],
    }
}

/// When a torn down session may come back, by the router's documentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Returns {
    /// Not until an operator clears it.
    AfterClear,
    /// By itself, as soon as either side dials.
    AtOnce,
    /// By itself, once the configured time has passed.
    AfterTimer,
}

/// - IOS XR: "the peer stays down until the clear bgp command is issued".
/// - Junos: "After the session is torn down, it is reestablished in a short
///   time unless you include the idle-timeout statement."
/// - FRR documents only that "the BGP session will be destroyed"; its
///   `show bgp neighbors` then says "Peer had exceeded the max. no. of
///   prefixes configured" and names `clear ip bgp` as the way back.
#[must_use]
pub fn returns(router: Router, action: Action) -> Returns {
    match (action, router) {
        (Action::Timer, _) => Returns::AfterTimer,
        (_, Router::Vjunos) => Returns::AtOnce,
        (_, Router::Frr | Router::Xrd) => Returns::AfterClear,
    }
}

// ── Configuration ────────────────────────────────────────────────────────────

/// The limit statement of one family, as `router` writes it.
fn statement(router: Router, action: Action, counted: Counted) -> String {
    let n = ROUTER_LIMIT;
    match router {
        Router::Frr => format!(
            "maximum-prefix {n}{}{}",
            match action {
                Action::Warn => " warning-only",
                Action::Timer => " restart 1",
                _ => "",
            },
            if counted == Counted::Received {
                " force"
            } else {
                ""
            }
        ),
        Router::Xrd => format!(
            "maximum-prefix {n} 75{}",
            match action {
                Action::Warn => " warning-only",
                Action::Timer => " restart 1",
                Action::Discard => " discard-extra-paths",
                _ => "",
            }
        ),
        Router::Vjunos => format!(
            "{} {{ maximum {n};{} }}",
            junos_statement(counted),
            match action {
                Action::Warn => "",
                Action::Teardown => " teardown 75;",
                Action::Timer => " teardown { 75; idle-timeout 1; }",
                Action::Discard => " drop-excess 75;",
                Action::Hide => " hide-excess 75;",
            }
        ),
    }
}

fn junos_statement(counted: Counted) -> &'static str {
    match counted {
        Counted::Received => "prefix-limit",
        Counted::Accepted => "accepted-prefix-limit",
    }
}

/// FRR's line for a limit that ends the session, counting `counted`.
#[must_use]
pub fn frr_line(counted: Counted) -> String {
    format!(
        "neighbor 198.51.100.2 {}",
        statement(Router::Frr, Action::Teardown, counted)
    )
}

/// Junos's statements to replace the limit on `old` routes by one on `new`,
/// both ending the session.
#[must_use]
pub fn junos_change(old: Counted, new: Counted) -> String {
    let (old, new) = (junos_statement(old), junos_statement(new));
    ["inet", "inet6"]
        .map(|f| {
            let at = format!("protocols bgp group speaker family {f} unicast");
            format!(
                "delete {at} {old}; set {at} {new} maximum {ROUTER_LIMIT}; set {at} {new} teardown 75"
            )
        })
        .join("; ")
}

/// The router's configuration with the limit in both families, or with none
/// (`None`, the `router-limit:1` control).
///
/// # Errors
///
/// When the configuration does not have both families where expected.
pub fn router_config(
    conf: &str,
    router: Router,
    limit: Option<(Action, Counted)>,
) -> Result<String, String> {
    let Some((action, counted)) = limit else {
        return Ok(conf.to_owned());
    };
    let line = statement(router, action, counted);
    let twice = |conf: &str, from: &str, to: &str| {
        if conf.matches(from).count() == 2 {
            Ok(conf.replace(from, to))
        } else {
            Err(format!(
                "the router's configuration does not have {:?} twice",
                from.trim()
            ))
        }
    };
    match router {
        Router::Frr => {
            let at = "  neighbor 198.51.100.2 activate\n";
            twice(conf, at, &format!("{at}  neighbor 198.51.100.2 {line}\n"))
        }
        Router::Xrd => {
            let c = twice(
                conf,
                "   maximum-prefix 4000000 95 warning-only\n",
                &format!("   {line}\n"),
            )?;
            // "The discard extra paths configuration cannot co-exist with the
            // soft reconfig configuration."
            if action == Action::Discard {
                twice(&c, "   soft-reconfiguration inbound always\n", "")
            } else {
                Ok(c)
            }
        }
        Router::Vjunos => twice(
            conf,
            "                unicast;\n",
            &format!(
                "                unicast {{\n                    {line}\n                }}\n"
            ),
        ),
    }
}

/// The speaker's configuration: no bound on retries, as the operator guide
/// advises for one router per daemon, `/metrics`, and in `limit-own`
/// ironbgpd's own limits.
///
/// # Errors
///
/// When the file has no `[daemon]` section.
pub fn speaker_config(conf: &str, own: bool) -> Result<String, String> {
    let at = conf
        .find("[daemon]\n")
        .ok_or("the speaker's configuration has no [daemon] section")?
        + "[daemon]\n".len();
    let limits = if own {
        format!("max_originated_routes_v4 = {OWN_LIMIT}\nmax_originated_routes_v6 = {OWN_LIMIT}\n")
    } else {
        String::new()
    };
    // `[[peers]]` is the file's last table, so a line at its end is the peer's.
    Ok(format!(
        "{}metrics_port = 9179\n{limits}{}\nautomatic_retry_limit = 0\n",
        &conf[..at],
        &conf[at..]
    ))
}

// ── The record ───────────────────────────────────────────────────────────────

/// One family at the router, at one reading.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Seen {
    /// Routes of the speaker's it has selected (XR: its RIB's).
    pub total: usize,
    /// Of the routes in place before the limit was crossed and still wanted.
    pub base: usize,
    pub base_wanted: usize,
    /// Wanted, not refused by policy, and not held.
    pub missing: usize,
    /// Held and not wanted.
    pub extra: usize,
    pub stale: usize,
    /// The same in its forwarding table (XR: CEF), where the lab has one:
    /// all of them, and of the base.
    pub fib: Option<(usize, usize)>,
    /// Probes through the router to addresses under base blocks: sent, and
    /// answered, which a block in force prevents (vJunos).
    pub probes: Option<(usize, usize)>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Reading {
    pub phase: String,
    /// When it began and ended: the tables were read one after another.
    pub from: f64,
    pub to: f64,
    pub established: bool,
    pub families: BTreeMap<Family, Seen>,
}

/// `limit-counts`: one statement's turn.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Turn {
    pub counted: Counted,
    /// When routes the import policy refuses took the count of received
    /// routes, and not of accepted ones, over the limit; when one more that
    /// the policy accepts followed; and when all were withdrawn.
    pub over_at: f64,
    pub one_more_at: f64,
    pub below_at: f64,
}

/// `limit-own`: one call of the controller.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Call {
    pub name: String,
    /// By ADR-093's rule and the count before the call.
    pub want_refused: bool,
    /// The status code of a refusal, and whether it had the
    /// `OriginationLimitExceeded` detail with the lab's limit in it.
    pub refused: Option<(String, bool)>,
    /// ironbgpd originated exactly the controller's table afterwards.
    pub originated_exact: bool,
    /// The router held exactly the controller's table afterwards.
    pub router_exact: bool,
}

/// What ironbgpd told an operator while the blocks were gone.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Told {
    /// Log lines, at the default log level, that name the cause.
    pub log: Vec<String>,
    pub metrics: Vec<String>,
    pub readyz: String,
}

/// What the harness did and saw.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Limited {
    /// When the burst that crosses the limit was sent.
    pub crossed_at: f64,
    /// When the controller withdrew enough to be below it again.
    pub below_at: f64,
    /// When an operator cleared the session, or asked the router to have
    /// the routes sent again, because nothing had recovered by itself.
    pub acted_at: Option<f64>,
    /// When the router first held exactly the controller's table with the
    /// session up, after `below_at` and before any act; and after the act.
    pub by_itself_at: Option<f64>,
    pub after_act_at: Option<f64>,
    pub readings: Vec<Reading>,
    /// Readings that failed after every attempt. Any fails the verdicts: what
    /// the router held then is not known.
    pub errors: Vec<String>,
    /// Attempts that failed, the ones a later attempt made good included: a
    /// table that changes between a reply and its count is read again.
    #[serde(default)]
    pub retried: Vec<String>,
    pub turns: Vec<Turn>,
    pub calls: Vec<Call>,
    pub told: Option<Told>,
}

// ── The verdicts ─────────────────────────────────────────────────────────────

/// What the router did at its limit.
pub const ROUTER: &str = "judge.limit.router";
/// What brought the controller's table back.
pub const RECOVERY: &str = "judge.limit.recovery";
/// Whether ironbgpd's log and metrics show the cause.
pub const VISIBLE: &str = "judge.limit.visible";
/// Which routes the limit counts.
pub const COUNTS: &str = "judge.limit.counts";
/// ironbgpd's own limit kept the session and every block.
pub const OWN: &str = "judge.limit.own";

/// Seconds a router gets to remove a dead session's routes from its tables.
/// The outages judged are tens of seconds long.
const REMOVAL_S: f64 = 5.0;

/// One session on the wire.
#[derive(Debug, Clone, Copy, Serialize)]
struct Session {
    stream: u64,
    /// Its first message, and the speaker's first UPDATE or End-of-RIB.
    from: f64,
    up: f64,
    /// The router's NOTIFICATION, else the first FIN or RST.
    end: Option<f64>,
    /// The router ended it for its limit, and wrapped that in a Hard Reset.
    limit: bool,
    hard: bool,
}

fn sessions(cap: &Capture) -> Vec<Session> {
    let mut v: Vec<Session> = cap
        .sessions()
        .into_iter()
        .filter_map(|stream| {
            let on = || cap.msgs.iter().filter(move |m| m.stream == stream);
            let notice = cap
                .notices
                .iter()
                .find(|n| n.stream == stream && !n.from_speaker);
            Some(Session {
                stream,
                from: on().map(|m| m.t).reduce(f64::min)?,
                up: on()
                    .filter(|m| {
                        m.from_speaker && matches!(m.kind, Kind::Update { .. } | Kind::EndOfRib(_))
                    })
                    .map(|m| m.t)
                    .reduce(f64::min)?,
                end: notice
                    .map(|n| n.t)
                    .or_else(|| cap.closes.get(&stream).copied()),
                // RFC 4486 §4: "Maximum Number of Prefixes Reached", Cease
                // (6) subcode 1; RFC 8538 §3.1: a Hard Reset (9) carries
                // the code and subcode of the message it wraps.
                limit: notice.is_some_and(|n| n.inner.unwrap_or((n.code, n.subcode)) == (6, 1)),
                hard: notice.is_some_and(|n| (n.code, n.subcode) == (6, 9)),
            })
        })
        .collect();
    v.sort_by(|a, b| a.from.total_cmp(&b.from));
    v
}

/// The most IPv4 routes the speaker had announced and not withdrawn at once
/// on `stream`, as the capture shows them.
fn most_announced(cap: &Capture, stream: u64, f: Family) -> usize {
    let mut held = BTreeSet::new();
    let mut most = 0;
    for m in cap
        .msgs
        .iter()
        .filter(|m| m.stream == stream && m.from_speaker)
    {
        if let Kind::Update {
            withdrawn,
            announced,
        } = &m.kind
        {
            for p in withdrawn {
                held.remove(p);
            }
            for (p, _) in announced.iter().filter(|(p, _)| p.family() == f) {
                held.insert(*p);
                most = most.max(held.len());
            }
        }
    }
    most
}

/// ROUTE-REFRESH messages from the router in `from..to`.
fn refreshes(cap: &Capture, from: f64, to: f64) -> usize {
    cap.msgs
        .iter()
        .filter(|m| !m.from_speaker && matches!(m.kind, Kind::RouteRefresh(_)))
        .filter(|m| m.t >= from && m.t < to)
        .count()
}

fn verdict(id: &str, problems: &[String], detail: serde_json::Value) -> Check {
    Check {
        id: id.to_owned(),
        pass: problems.is_empty(),
        reason: match problems.first() {
            None => String::new(),
            Some(first) => format!("{} problem(s); first: {first}", problems.len()),
        },
        detail,
    }
}

/// The limit verdicts of a run: `None` when the scenario did not get as far
/// as recording anything, which fails them all.
#[must_use]
pub fn checks(mode: Mode, router: Router, c: Option<&Limited>, cap: &Capture) -> Vec<Check> {
    let Some(c) = c else {
        return mode
            .declared()
            .iter()
            .map(|id| {
                verdict(
                    id,
                    &["the scenario did not get to its end".to_owned()],
                    serde_json::Value::Null,
                )
            })
            .collect();
    };
    match mode {
        Mode::At(a @ (Action::Teardown | Action::Timer)) => vec![
            ended(returns(router, a), c, cap),
            came_back(returns(router, a), c, cap),
            visible(c),
        ],
        Mode::At(a) => vec![stayed(a, c, cap), filled(a, c, cap)],
        Mode::Counts => vec![counts(router, c, cap)],
        Mode::Own => vec![own(c, cap)],
    }
}

/// The problems of the state before the limit is crossed: the session up
/// and every route of the base held, with the two families together over
/// the limit and each below it. Without that, nothing after it is about the
/// crossing.
fn base_problems(c: &Limited) -> Vec<String> {
    let Some(r) = c.readings.iter().find(|r| r.phase == "base") else {
        return vec!["no reading of the base table".into()];
    };
    let whole = r.established
        && r.families.len() == 2
        && r.families.values().all(|s| {
            s.missing == 0 && s.extra == 0 && s.base > 0 && s.probes.is_none_or(|p| p.1 == 0)
        });
    let total: usize = r.families.values().map(|s| s.total).sum();
    let mut out = Vec::new();
    if !whole {
        out.push(format!("the base table was not in place: {r:?}"));
    }
    if total <= ROUTER_LIMIT || r.families.values().any(|s| s.total >= ROUTER_LIMIT) {
        out.push(format!(
            "the base table ({total} routes) does not show that the families are counted apart"
        ));
    }
    if let Some(e) = c.errors.first() {
        out.push(format!(
            "{} reading(s) of the router failed; first: {e}",
            c.errors.len()
        ));
    }
    out
}

/// `judge.limit.router` where the limit ends the session. The router sent a
/// Cease, Maximum Number of Prefixes Reached (RFC 4486 §4: "the speaker MUST
/// send to the neighbor a NOTIFICATION message with the Error Code Cease and
/// the Error Subcode "Maximum Number of Prefixes Reached""); then, until the
/// next session, it held none of the speaker's routes (RFC 4271 §8.2.2), or
/// all of them, stale, where RFC 8538 §4 has the sender of a NOTIFICATION
/// "follow the rules for the Receiving Speaker": the "N" bit exchanged and
/// no Hard Reset. The session stayed down for as long as its documentation
/// says ([`Returns`]), and where it came back with the table still too large
/// it ended again.
#[allow(clippy::too_many_lines)]
fn ended(back: Returns, c: &Limited, cap: &Capture) -> Check {
    let mut problems = base_problems(c);
    let all = sessions(cap);
    let opens = first_opens(cap);
    let Some(first) = all.iter().rev().find(|s| s.up < c.crossed_at).copied() else {
        problems.push("no session before the limit was crossed".into());
        return verdict(ROUTER, &problems, json!({"sessions": all}));
    };
    let sent = most_announced(cap, first.stream, Family::Ipv4);
    if sent <= ROUTER_LIMIT {
        problems.push(format!(
            "the speaker announced {sent} IPv4 routes at most: the limit of {ROUTER_LIMIT} was not crossed"
        ));
    }
    let end = match first.end {
        Some(t) if first.limit && t >= c.crossed_at && t < c.below_at => t,
        _ => {
            problems.push(format!(
                "the router did not end the session with Cease, Maximum Number of Prefixes Reached: {first:?}"
            ));
            return verdict(ROUTER, &problems, json!({"sessions": all}));
        }
    };
    let keeps = n_exchanged(&opens, first.stream) && !first.hard;
    // Readings taken whole while no session was up, and the routes had had
    // time to go.
    let down: Vec<&Reading> = c
        .readings
        .iter()
        .filter(|r| r.from >= end + REMOVAL_S && r.to < c.below_at)
        .filter(|r| {
            all.iter()
                .all(|s| r.to < s.from || s.end.is_some_and(|e| r.from >= e + REMOVAL_S))
        })
        .collect();
    if down.is_empty() {
        problems.push("no reading of the router while the session was down".into());
    }
    for r in &down {
        for (f, s) in &r.families {
            let f = f.name();
            if keeps {
                if s.base != s.base_wanted || s.stale != s.total {
                    problems.push(format!(
                        "{f}: retention was due (RFC 8538 §4) and {} of {} base routes are held, {} of {} stale",
                        s.base, s.base_wanted, s.stale, s.total
                    ));
                }
            } else if s.total > 0 || s.fib.is_some_and(|x| x.0 > 0) {
                problems.push(format!(
                    "{f}: {} route(s) still selected and {:?} in the forwarding table with the session down",
                    s.total, s.fib
                ));
            }
            if let Some((n, answered)) = s.probes
                && answered != if keeps { 0 } else { n }
            {
                problems.push(format!(
                    "{f}: {answered} of {n} probes to blocked addresses were answered with the session down"
                ));
            }
        }
    }
    // Until the table is small enough again.
    let later: Vec<&Session> = all
        .iter()
        .filter(|s| s.up > end && s.up < c.below_at)
        .collect();
    match back {
        Returns::AfterClear if !later.is_empty() => problems.push(format!(
            "{} session(s) came up before anyone cleared it",
            later.len()
        )),
        Returns::AtOnce if later.len() < 2 => problems.push(format!(
            "the session came back {} time(s) with the table too large: the flap is not shown",
            later.len()
        )),
        Returns::AfterTimer => {
            if later.is_empty() {
                problems.push("the session did not come back after the configured time".into());
            }
            // After every teardown, the last one's return below the limit
            // included, until an operator clears it. The router's clock starts
            // when it ends the session, so its NOTIFICATION's arrival is at
            // most a moment late.
            for w in all.windows(2) {
                let (Some(ended), next) = (w[0].end, w[1].up) else {
                    continue;
                };
                if w[0].limit
                    && ended >= end
                    && next < ended + TIMER_S - 2.0
                    && c.acted_at.is_none_or(|t| next < t)
                {
                    problems.push(format!(
                        "the session came back {:.1} s after it ended, before the configured {TIMER_S} s",
                        next - ended
                    ));
                }
            }
        }
        _ => {}
    }
    for s in &later {
        // One that came up just before the withdrawal may not have been over
        // the limit yet.
        if !s.limit && s.up < c.below_at - REMOVAL_S {
            problems.push(format!(
                "a session came back with the table too large and was not ended for it: {s:?}"
            ));
        }
    }
    let others: BTreeSet<(u8, u8)> = cap
        .notices
        .iter()
        .filter(|n| !n.from_speaker && n.t > end)
        .map(|n| (n.code, n.subcode))
        .collect();
    let detail = json!({
        "sessions": all, "retention_due": keeps, "readings_while_down": down.len(),
        "ended_after_s": end - c.crossed_at,
        "returned_after_s": later.iter().scan(end, |last, s| {
            let gap = s.up - *last;
            *last = s.end.unwrap_or(s.up);
            Some(gap)
        }).collect::<Vec<_>>(),
        "notifications_from_the_router_afterwards": others,
    });
    verdict(ROUTER, &problems, detail)
}

/// `judge.limit.recovery` where the limit ends the session: with the
/// controller back below the limit and ironbgpd left alone, the router came
/// to hold exactly the controller's table by itself, or, where its
/// documentation says an operator must clear it, only after that.
fn came_back(back: Returns, c: &Limited, cap: &Capture) -> Check {
    let mut problems = Vec::new();
    match back {
        Returns::AfterClear => {
            if let Some(t) = c.by_itself_at {
                problems.push(format!(
                    "the table came back {:.1} s after the withdrawal, with nobody clearing the session",
                    t - c.below_at
                ));
            }
            if c.acted_at.is_none() || c.after_act_at.is_none() {
                problems.push("the table did not come back after the session was cleared".into());
            }
        }
        Returns::AtOnce | Returns::AfterTimer => {
            if c.by_itself_at.is_none() {
                problems.push("the table did not come back by itself after the withdrawal".into());
            }
        }
    }
    let detail = json!({
        "by_itself_after_s": c.by_itself_at.map(|t| t - c.below_at),
        "after_clear_s": c.after_act_at.zip(c.acted_at).map(|(t, a)| t - a),
        "sessions": sessions(cap),
    });
    verdict(RECOVERY, &problems, detail)
}

/// `judge.limit.router` where the session stays: no session ended, no block
/// in place before was lost, at any reading, and over the limit the router
/// held every route (a warning), or as many as the limit (RFC 4271 §6.7:
/// "discards new address prefixes from the neighbor (while maintaining the
/// BGP connection with the neighbor)").
fn stayed(action: Action, c: &Limited, cap: &Capture) -> Check {
    let mut problems = base_problems(c);
    let all = sessions(cap);
    match all[..] {
        [s] if s.end.is_none() => {
            let sent = most_announced(cap, s.stream, Family::Ipv4);
            if sent <= ROUTER_LIMIT {
                problems.push(format!(
                    "the speaker announced {sent} IPv4 routes at most: the limit was not crossed"
                ));
            }
        }
        _ => problems.push(format!("the session did not survive: {all:?}")),
    }
    let want = if action == Action::Warn {
        BASE[0].1 + BURST
    } else {
        ROUTER_LIMIT
    };
    let over: Vec<&Reading> = c.readings.iter().filter(|r| r.phase == "over").collect();
    if over.is_empty() {
        problems.push("no reading while over the limit".into());
    }
    for r in &c.readings {
        for (f, s) in &r.families {
            if !r.established
                || s.base != s.base_wanted
                || s.fib.is_some_and(|x| x.1 != s.base_wanted)
                || s.probes.is_some_and(|p| p.1 > 0)
            {
                problems.push(format!(
                    "{}, {}: a block already in place was lost: {s:?}",
                    r.phase,
                    f.name()
                ));
            }
        }
    }
    // Routes can still be arriving at the first readings.
    if let Some(r) = over.last() {
        let s = r.families.get(&Family::Ipv4).cloned().unwrap_or_default();
        if s.total != want || s.fib.is_some_and(|x| x.0 != want) {
            problems.push(format!(
                "over the limit the router held {} IPv4 routes ({:?} in the forwarding table), not {want}",
                s.total, s.fib
            ));
        }
    }
    let detail =
        json!({"sessions": all, "readings": c.readings.len(), "held_over_the_limit": want});
    verdict(ROUTER, &problems, detail)
}

/// `judge.limit.recovery` where the session stays. After a warning nothing is
/// to recover. Routes the router discarded are not held once there is room
/// again, until it asks for them: BGP sends a route once, and a speaker
/// sends it again unchanged only for a ROUTE-REFRESH (RFC 2918 §4), so
/// neither the room nor the controller repeating its request brings them
/// back. Hidden routes: Junos documents that "those routes are kept as
/// hidden" until the table is refreshed.
fn filled(action: Action, c: &Limited, cap: &Capture) -> Check {
    let mut problems = Vec::new();
    let mut detail = json!({});
    if action == Action::Warn {
        if c.by_itself_at.is_none() {
            problems.push("the router did not come to the controller's table".into());
        }
    } else {
        let act = c.acted_at.unwrap_or(f64::MAX);
        let asked = refreshes(cap, c.below_at, act);
        let last = c
            .readings
            .iter()
            .rfind(|r| r.phase == "room" || r.phase == "asked-again");
        let missing = last
            .and_then(|r| r.families.get(&Family::Ipv4))
            .map(|s| s.missing);
        let gone = BASE[0].1 + BURST - ROUTER_LIMIT;
        match (asked, missing) {
            (_, None) => problems.push("no reading once there was room again".into()),
            (0, Some(m)) if m != gone => problems.push(format!(
                "{m} route(s) missing once there was room, not the {gone} discarded, and the router had not asked for them"
            )),
            _ => {}
        }
        if c.after_act_at.is_none() && c.by_itself_at.is_none() {
            problems.push("the discarded routes did not come back after the refresh".into());
        }
        detail = json!({
            "missing_with_room_again": missing,
            "refreshes_by_itself": asked,
            "refreshes_after_the_act": c.acted_at.map(|t| refreshes(cap, t, f64::MAX)),
        });
    }
    verdict(RECOVERY, &problems, detail)
}

/// `judge.limit.visible`: at the default log level ironbgpd logged the
/// router's reason by name, and `/metrics` counts a session ended by the
/// peer's NOTIFICATION.
fn visible(c: &Limited) -> Check {
    let mut problems = Vec::new();
    let t = c.told.clone().unwrap_or_default();
    if t.log.is_empty() {
        problems.push("no log line names Maximum Number of Prefixes Reached".into());
    }
    if !t.metrics.iter().any(|l| {
        l.starts_with("ironbgpd_bgp_sessions_terminated_total")
            && l.contains("reason=\"notification\"")
            && l.rsplit(' ').next().and_then(|n| n.parse::<f64>().ok()) >= Some(1.0)
    }) {
        problems.push("no session counted as ended by the peer's NOTIFICATION".into());
    }
    verdict(VISIBLE, &problems, json!({"told": t}))
}

/// `judge.limit.counts`: with the count of received routes over the limit
/// and that of accepted ones below it, a statement that counts received
/// routes ended the session for its limit, and one that counts accepted
/// routes did not. FRR counts refused routes but compares the count only when
/// an accepted one arrives (`bgp_maximum_prefix_overflow`'s one caller on the
/// update path, 10.7.1), which its documentation leaves out: so one accepted
/// route follows the refused ones, and the detail says which of the two ended
/// the session.
fn counts(router: Router, c: &Limited, cap: &Capture) -> Check {
    let mut problems = base_problems(c);
    let all = sessions(cap);
    let want = statements(router);
    if c.turns.iter().map(|t| t.counted).collect::<Vec<_>>() != want {
        problems.push(format!(
            "{} of {} statements tried",
            c.turns.len(),
            want.len()
        ));
    }
    let mut seen = Vec::new();
    for t in &c.turns {
        let Some(s) = all.iter().rev().find(|s| s.up < t.over_at) else {
            problems.push(format!("{:?}: no session", t.counted));
            continue;
        };
        if most_announced(cap, s.stream, Family::Ipv4) <= ROUTER_LIMIT {
            problems.push(format!("{:?}: the limit was not crossed", t.counted));
        }
        let ended = s.end.is_some_and(|e| e < t.below_at);
        if ended != (t.counted == Counted::Received) || (ended && !s.limit) {
            problems.push(format!(
                "a limit documented to count {:?} routes: ended {ended}, for its limit {}",
                t.counted, s.limit
            ));
        }
        seen.push(json!({
            "counts": t.counted,
            "ended_the_session": ended,
            "by_refused_routes_alone": ended && s.end.is_some_and(|e| e < t.one_more_at),
        }));
    }
    verdict(
        COUNTS,
        &problems,
        json!({"statements": seen, "sessions": all}),
    )
}

/// `judge.limit.own`: every call that would pass ironbgpd's limit was
/// refused with `RESOURCE_EXHAUSTED` and the detail, every other accepted;
/// after each, ironbgpd and the router held exactly the controller's table;
/// the wire never carried more than the limit, and the session was the same
/// one throughout.
fn own(c: &Limited, cap: &Capture) -> Check {
    let mut problems = base_problems(c);
    for k in &c.calls {
        match (&k.refused, k.want_refused) {
            (None, false) => {}
            (Some((code, true)), true) if code == "ResourceExhausted" => {}
            (got, want) => problems.push(format!("{}: refusal wanted {want}, got {got:?}", k.name)),
        }
        if !k.originated_exact {
            problems.push(format!(
                "{}: ironbgpd's table is not the controller's",
                k.name
            ));
        }
        if !k.router_exact {
            problems.push(format!(
                "{}: the router does not hold the controller's table",
                k.name
            ));
        }
    }
    if c.calls.iter().filter(|k| k.want_refused).count() < 3 {
        problems.push("fewer than three calls past the limit: nothing is shown".into());
    }
    let all = sessions(cap);
    let mut most = 0;
    match all[..] {
        [s] if s.end.is_none() => {
            most = most_announced(cap, s.stream, Family::Ipv4);
            if most != OWN_LIMIT {
                problems.push(format!(
                    "{most} IPv4 routes announced at most, where the controller filled {OWN_LIMIT}"
                ));
            }
        }
        _ => problems.push(format!("the session did not survive: {all:?}")),
    }
    let detail = json!({"calls": c.calls, "most_announced_ipv4": most, "sessions": all});
    verdict(OWN, &problems, detail)
}

/// How often a reading of the router is tried before it counts as failed.
const ATTEMPTS: usize = 3;

// ── Driving the lab ──────────────────────────────────────────────────────────

/// What the router holds from the speaker in one family.
pub struct Held {
    pub selected: BTreeSet<Net>,
    pub stale: usize,
    pub fib: Option<BTreeSet<Net>>,
}

fn announce(f: Family, range: std::ops::Range<usize>, v: u16) -> Vec<Req> {
    range
        .map(|i| Req::Announce(small(f, i), attrs(i, v)))
        .collect()
}

fn withdraw(f: Family, range: std::ops::Range<usize>) -> Vec<Req> {
    range.map(|i| Req::Withdraw(small(f, i))).collect()
}

async fn sleep(s: f64) {
    tokio::time::sleep(Duration::from_secs_f64(s.max(0.0))).await;
}

/// Probes through vJunos, from the source to the sink, to the addresses of
/// three base blocks of each family: how many answered.
async fn probes(ctx: &Ctx<'_>) -> Result<BTreeMap<Family, (usize, usize)>, String> {
    let mut out = BTreeMap::new();
    if ctx.opts.router != Router::Vjunos {
        return Ok(out);
    }
    // The last of the base: never withdrawn.
    let addrs: Vec<(Family, String)> = BASE
        .iter()
        .flat_map(|(f, n)| {
            (n - 3..*n).map(|i| (*f, super::junos::address_in(&small(*f, i)).to_string()))
        })
        .collect();
    let source = ctx.lab.container("source");
    let mut args = vec!["exec", &source, "fping", "-a", "-r", "0", "-t", "1000"];
    args.extend(addrs.iter().map(|a| a.1.as_str()));
    // fping exits 1 when an address does not answer, which a block wants; 2
    // or more when it could not ask.
    let o = run("docker", &args, Duration::from_secs(30)).await?;
    if !matches!(o.status, Some(0 | 1)) {
        return Err(format!("fping exited {:?}: {}", o.status, o.stderr.trim()));
    }
    let alive: BTreeSet<&str> = o.stdout.lines().map(str::trim).collect();
    for (f, a) in &addrs {
        let e = out.entry(*f).or_insert((0, 0));
        e.0 += 1;
        e.1 += usize::from(alive.contains(a.as_str()));
    }
    Ok(out)
}

impl Ctx<'_> {
    /// One reading of the router, against the controller's table as it now
    /// stands. A reading the router could not answer whole is recorded as an
    /// error and counts for nothing.
    async fn look(&self, c: &mut Limited, phase: &str) {
        let wanted: BTreeSet<Net> = self
            .driver
            .wanted
            .keys()
            .filter(|p| !refused(p))
            .copied()
            .collect();
        let mut from;
        let mut left = ATTEMPTS;
        let read = loop {
            from = now();
            let established = self.router.established().await;
            let (held, probes) = tokio::join!(self.router.held(), probes(self));
            let read = held.and_then(|h| Ok((established, h, probes?)));
            left -= 1;
            match &read {
                Err(e) if left > 0 => c.retried.push(format!("{phase} at {from:.3}: {e}")),
                _ => break read,
            }
        };
        match read {
            Err(e) => c.errors.push(format!("{phase} at {from:.3}: {e}")),
            Ok((established, held, probes)) => {
                let families = BASE
                    .iter()
                    .filter_map(|(f, n)| {
                        let h = held.get(f)?;
                        let want: BTreeSet<Net> = wanted
                            .iter()
                            .filter(|p| p.family() == *f)
                            .copied()
                            .collect();
                        let base: BTreeSet<Net> = (0..*n)
                            .map(|i| small(*f, i))
                            .filter(|p| want.contains(p))
                            .collect();
                        Some((
                            *f,
                            Seen {
                                total: h.selected.len(),
                                base: base.intersection(&h.selected).count(),
                                base_wanted: base.len(),
                                missing: want.difference(&h.selected).count(),
                                extra: h.selected.difference(&want).count(),
                                stale: h.stale,
                                fib: h
                                    .fib
                                    .as_ref()
                                    .map(|x| (x.len(), base.intersection(x).count())),
                                probes: probes.get(f).copied(),
                            },
                        ))
                    })
                    .collect();
                c.readings.push(Reading {
                    phase: phase.to_owned(),
                    from,
                    to: now(),
                    established,
                    families,
                });
            }
        }
    }

    /// Readings one after another for `secs`.
    async fn watch(&self, c: &mut Limited, phase: &str, secs: f64) {
        let until = now() + secs;
        while now() < until {
            self.look(c, phase).await;
            sleep(1.0).await;
        }
    }

    /// Until the router holds exactly the controller's table with the
    /// session up: when a reading first showed it.
    async fn holds_all(&self, c: &mut Limited, phase: &str, secs: f64) -> Option<f64> {
        let until = now() + secs;
        while now() < until {
            self.look(c, phase).await;
            if let Some(r) = c.readings.last()
                && r.phase == phase
                && r.established
                && r.families.len() == 2
                && r.families
                    .values()
                    .all(|s| s.missing == 0 && s.extra == 0 && s.stale == 0)
            {
                return Some(r.to);
            }
            sleep(1.0).await;
        }
        None
    }

    async fn told(&self) -> Result<Told, String> {
        let netns = self.lab.container("netns");
        let get = |url: &'static str| {
            let netns = netns.clone();
            async move {
                docker_exec(
                    &netns,
                    &["curl", "-s", "-m", "10", url],
                    Duration::from_secs(30),
                )
                .await
                .map(|o| o.stdout)
            }
        };
        let metrics = get("http://127.0.0.1:9179/metrics").await?;
        let readyz = get("http://127.0.0.1:9180/readyz").await?;
        let log = run(
            "docker",
            &["logs", &self.lab.container("speaker")],
            Duration::from_secs(60),
        )
        .await?;
        Ok(Told {
            log: format!("{}{}", log.stdout, log.stderr)
                .lines()
                .filter(|l| l.contains("Maximum Number of Prefixes Reached"))
                .take(4)
                .map(str::to_owned)
                .collect(),
            metrics: metrics
                .lines()
                .filter(|l| {
                    l.starts_with("ironbgpd_bgp_session_up{")
                        || l.starts_with("ironbgpd_bgp_sessions_terminated_total{")
                        || l.starts_with("ironbgpd_health_degraded{")
                })
                .filter(|l| !l.ends_with(" 0") || l.contains("session_up"))
                .map(str::to_owned)
                .collect(),
            readyz,
        })
    }
}

/// Drives a limit scenario and records it in `ctx.limited`.
///
/// # Errors
///
/// When a request or a lab action fails.
pub async fn drive(ctx: &mut Ctx<'_>, mode: Mode) -> Result<(), String> {
    let sessions_before = ctx.router.sessions_so_far().await?;
    let mut c = Limited::default();
    for (f, n) in BASE {
        ctx.driver.apply("base", announce(f, 0..n, 0)).await?;
    }
    if ctx.holds_all(&mut c, "base", 60.0).await.is_none() {
        ctx.limited = Some(c);
        return Err("the router does not hold the base table".into());
    }
    // Only the whole table counts as the base.
    let last = c.readings.pop();
    c.readings.clear();
    c.readings.extend(last);
    match mode {
        Mode::At(action) => cross(ctx, &mut c, action).await?,
        Mode::Counts => count(ctx, &mut c).await?,
        Mode::Own => own_limit(ctx, &mut c).await?,
    }
    // The router's own count of the sessions it has had, for
    // `judge.sessions` to compare with those on the wire.
    ctx.sessions += ctx.router.sessions_so_far().await? - sessions_before;
    ctx.limited = Some(c);
    Ok(())
}

/// How long ironbgpd's longest wait between two dials is (`idle_hold_time`
/// doubles to 60 s), with room for the dial and the table.
const REDIAL_S: f64 = 90.0;

async fn cross(ctx: &mut Ctx<'_>, c: &mut Limited, action: Action) -> Result<(), String> {
    let n4 = BASE[0].1;
    c.crossed_at = now();
    ctx.driver
        .apply("burst", announce(Family::Ipv4, n4..n4 + BURST, 0))
        .await?;
    let ends = matches!(action, Action::Teardown | Action::Timer);
    let watch = match action {
        Action::Teardown => 150.0,
        // The timer, then ironbgpd's next dial, then the second teardown.
        Action::Timer => TIMER_S + 2.0 * REDIAL_S,
        _ => 20.0,
    };
    ctx.watch(c, "over", watch).await;
    if ends {
        c.told = Some(ctx.told().await?);
    }
    c.below_at = now();
    if !matches!(ctx.opts.mutant, Some(Mutant::LimitNoWithdraw(_))) {
        // A teardown: the burst goes. Otherwise base blocks, which the router
        // holds, so that there is room for those it discarded.
        let range = if ends { n4..n4 + BURST } else { 0..30 };
        ctx.driver
            .apply("below", withdraw(Family::Ipv4, range))
            .await?;
    }
    if action == Action::Warn {
        c.by_itself_at = ctx.holds_all(c, "below", 30.0).await;
        return Ok(());
    }
    if ends {
        let wait = if action == Action::Timer {
            TIMER_S + 2.0 * REDIAL_S
        } else {
            2.0 * REDIAL_S
        };
        c.by_itself_at = ctx.holds_all(c, "below", wait).await;
        if c.by_itself_at.is_none() {
            ctx.driver.note("clear", "router: clear bgp")?;
            c.acted_at = Some(now());
            ctx.router.clear().await?;
            c.after_act_at = ctx.holds_all(c, "cleared", 2.0 * REDIAL_S).await;
        }
        return Ok(());
    }
    ctx.watch(c, "room", 30.0).await;
    // The controller asks again for what it wants and the router lacks.
    let again: Vec<Req> = ctx
        .driver
        .wanted
        .iter()
        .filter(|(p, _)| p.family() == Family::Ipv4)
        .map(|(p, a)| Req::Announce(*p, a.clone()))
        .collect();
    ctx.driver.apply("asked-again", again).await?;
    ctx.watch(c, "asked-again", 10.0).await;
    ctx.driver
        .note("refresh", "router: the speaker's routes asked for again")?;
    c.acted_at = Some(now());
    ctx.router.refresh_in().await?;
    c.after_act_at = ctx.holds_all(c, "refreshed", 60.0).await;
    Ok(())
}

async fn count(ctx: &mut Ctx<'_>, c: &mut Limited) -> Result<(), String> {
    for (i, counted) in statements(ctx.opts.router).iter().enumerate() {
        if i > 0 {
            ctx.driver.note(
                "statement",
                &format!("router: a limit on {counted:?} routes"),
            )?;
            let old = statements(ctx.opts.router)[i - 1];
            ctx.router.count_instead(old, *counted).await?;
            // Changing it can reset the session.
            sleep(5.0).await;
            if ctx
                .holds_all(c, "statement", 2.0 * REDIAL_S)
                .await
                .is_none()
            {
                return Err(format!("no table after the change to {counted:?}"));
            }
        }
        let mut over: Vec<Net> = (0..BURST)
            .map(|k| refused_prefix(Family::Ipv4, k))
            .collect();
        let over_at = now();
        ctx.driver
            .apply(
                "over",
                over.iter()
                    .enumerate()
                    .map(|(k, p)| Req::Announce(*p, attrs(k, 0)))
                    .collect(),
            )
            .await?;
        ctx.watch(c, "over", 15.0).await;
        let one_more = small(Family::Ipv4, BASE[0].1);
        over.push(one_more);
        let one_more_at = now();
        ctx.driver
            .apply("one-more", vec![Req::Announce(one_more, attrs(0, 0))])
            .await?;
        ctx.watch(c, "one-more", 15.0).await;
        let below_at = now();
        ctx.driver
            .apply("below", over.into_iter().map(Req::Withdraw).collect())
            .await?;
        c.turns.push(Turn {
            counted: *counted,
            over_at,
            one_more_at,
            below_at,
        });
        sleep(2.0).await;
        if !ctx.router.established().await {
            ctx.router.clear().await?;
        }
        if ctx.holds_all(c, "below", 2.0 * REDIAL_S).await.is_none() {
            return Err(format!("{counted:?}: the table did not come back"));
        }
    }
    Ok(())
}

async fn own_limit(ctx: &mut Ctx<'_>, c: &mut Limited) -> Result<(), String> {
    let v4 = Family::Ipv4;
    let n = BASE[0].1;
    // Whether the call passes 90, from the counts beside it: 80 in place.
    let steps: Vec<(&str, bool, Vec<Req>)> = vec![
        // 80 + 25 = 105, though it would end at 80: past the router's limit too.
        (
            "replace 25, announcing first",
            true,
            announce(v4, 200..225, 0),
        ),
        ("burst", true, announce(v4, n..n + BURST, 0)),
        ("fill to the limit", false, announce(v4, n..OWN_LIMIT, 0)),
        ("one more", true, announce(v4, 300..301, 0)),
        ("change a route at the limit", false, announce(v4, 0..1, 1)),
        ("withdraw 10", false, withdraw(v4, n..OWN_LIMIT)),
        // Replace 20 in halves, each announced first: 90 at most.
        ("replace, first half", false, announce(v4, 200..210, 0)),
        ("replace, first half out", false, withdraw(v4, 0..10)),
        ("replace, second half", false, announce(v4, 210..220, 0)),
        ("replace, second half out", false, withdraw(v4, 10..20)),
    ];
    for (name, want_refused, reqs) in steps {
        let refused = if matches!(reqs.first(), Some(Req::Withdraw(_))) {
            ctx.driver.apply(name, reqs).await?;
            None
        } else {
            match ctx.driver.try_announce(name, reqs).await? {
                Try::Accepted => None,
                Try::Refused { code, limit } => Some((code, limit == Some(OWN_LIMIT as u64))),
            }
        };
        let originated_exact = ctx.driver.originated_exact().await?;
        // Long enough for a wrongly accepted burst to do its harm.
        sleep(3.0).await;
        let router_exact = ctx.holds_all(c, name, 15.0).await.is_some();
        c.calls.push(Call {
            name: name.to_owned(),
            want_refused,
            refused,
            originated_exact,
            router_exact,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::judge::wire::{GrCap, Msg, Notice};

    /// A defect put into a run's record.
    type Broken = fn(&mut Limited);

    const V4: Family = Family::Ipv4;
    const V6: Family = Family::Ipv6;

    fn net(i: usize) -> Net {
        small(V4, i)
    }

    fn msg(cap: &mut Capture, t: f64, stream: u64, from_speaker: bool, kind: Kind) {
        cap.msgs.push(Msg {
            t,
            stream,
            from_speaker,
            kind,
        });
    }

    fn announced(cap: &mut Capture, t: f64, stream: u64, range: std::ops::Range<usize>) {
        let route = std::sync::Arc::new(crate::judge::model::peer_route(V4, &attrs(0, 0)));
        msg(
            cap,
            t,
            stream,
            true,
            Kind::Update {
                withdrawn: vec![],
                announced: range.map(|i| (net(i), route.clone())).collect(),
            },
        );
    }

    /// A session that comes up at `t` with `n` IPv4 routes.
    fn session(cap: &mut Capture, t: f64, stream: u64, n: usize, notification_bit: bool) {
        let gr = notification_bit.then(|| GrCap {
            restart: false,
            notification: true,
            time: 120,
            afs: vec![],
        });
        msg(cap, t - 0.2, stream, true, Kind::Open(gr.clone()));
        msg(cap, t - 0.1, stream, false, Kind::Open(gr));
        announced(cap, t, stream, 0..n);
    }

    fn cease(cap: &mut Capture, t: f64, stream: u64, subcode: u8, inner: Option<(u8, u8)>) {
        msg(cap, t, stream, false, Kind::Notification);
        cap.notices.push(Notice {
            t,
            stream,
            from_speaker: false,
            code: 6,
            subcode,
            inner,
        });
        cap.closes.insert(stream, t + 0.01);
    }

    fn seen(total: usize, base: usize, fib: bool) -> Seen {
        Seen {
            total,
            base,
            base_wanted: base,
            fib: fib.then_some((total, base)),
            ..Seen::default()
        }
    }

    fn reading(phase: &str, from: f64, up: bool, v4: Seen, v6: Seen) -> Reading {
        Reading {
            phase: phase.into(),
            from,
            to: from + 1.0,
            established: up,
            families: [(V4, v4), (V6, v6)].into(),
        }
    }

    fn gone(base: usize) -> Seen {
        Seen {
            base_wanted: base,
            missing: base,
            fib: Some((0, 0)),
            probes: Some((3, 3)),
            ..Seen::default()
        }
    }

    /// The limit crossed at 20 and the session ended at 20.5; `later` are the
    /// sessions that came up with the table still too large, each ended 0.5 s
    /// later; below the limit at 200.
    fn torn_down(later: &[f64]) -> (Limited, Capture) {
        let mut cap = Capture::default();
        session(&mut cap, 1.0, 0, 80, false);
        announced(&mut cap, 20.1, 0, 80..120);
        cease(&mut cap, 20.5, 0, 1, None);
        for (i, t) in later.iter().enumerate() {
            let s = i as u64 + 1;
            session(&mut cap, *t, s, 120, false);
            cease(&mut cap, t + 0.5, s, 1, None);
        }
        let c = Limited {
            crossed_at: 20.0,
            below_at: 200.0,
            readings: vec![
                reading("base", 5.0, true, seen(80, 80, true), seen(60, 60, true)),
                reading("over", 30.0, false, gone(80), gone(60)),
                reading("over", 50.0, false, gone(80), gone(60)),
            ],
            ..Limited::default()
        };
        (c, cap)
    }

    fn router(r: Router, a: Action, c: &Limited, cap: &Capture) -> Check {
        checks(Mode::At(a), r, Some(c), cap).remove(0)
    }

    fn fails(c: &Check, with: &str) {
        assert!(!c.pass, "{} passed", c.id);
        assert!(c.reason.contains(with), "{}", c.reason);
    }

    #[test]
    fn a_session_ended_for_its_limit_and_down_until_cleared() {
        let (c, cap) = torn_down(&[]);
        for r in [Router::Frr, Router::Xrd] {
            let k = router(r, Action::Teardown, &c, &cap);
            assert!(k.pass, "{}", k.reason);
        }
        // Junos brings it back in a short time; here it never came.
        let k = router(Router::Vjunos, Action::Teardown, &c, &cap);
        fails(&k, "the flap is not shown");
        // A session nobody cleared.
        let (c, cap) = torn_down(&[90.0]);
        let k = router(Router::Xrd, Action::Teardown, &c, &cap);
        fails(&k, "before anyone cleared");
    }

    #[test]
    fn every_return_waits_for_the_timer() {
        let early = |later: &[f64]| {
            let (c, cap) = torn_down(later);
            router(Router::Frr, Action::Timer, &c, &cap)
        };
        let k = early(&[81.0, 142.0]);
        assert!(k.pass, "{}", k.reason);
        // The first waits, the second does not; nor does the one that comes
        // after the withdrawal (at 200 s).
        fails(&early(&[81.0, 90.0]), "before the configured");
        fails(&early(&[81.0, 190.0, 201.0]), "before the configured");
    }

    #[test]
    fn a_reading_that_failed_shows_nothing() {
        let (mut c, cap) = torn_down(&[]);
        c.retried = vec!["over at 30: the table changed".into()];
        assert!(router(Router::Frr, Action::Teardown, &c, &cap).pass);
        c.errors = vec!["over at 31: refused".into()];
        let k = router(Router::Frr, Action::Teardown, &c, &cap);
        fails(&k, "1 reading(s) of the router failed");
    }

    #[test]
    fn junos_flaps_while_the_table_is_too_large() {
        let (c, mut cap) = torn_down(&[22.0, 60.0, 150.0]);
        let k = router(Router::Vjunos, Action::Teardown, &c, &cap);
        // The first reading (30 to 31) and the second (50) are both outside
        // the sessions and the 5 s after each.
        assert!(k.pass, "{}", k.reason);
        // One of them left up, with the table too large.
        cap.notices.retain(|n| n.stream != 2);
        cap.closes.remove(&2);
        let k = router(Router::Vjunos, Action::Teardown, &c, &cap);
        fails(&k, "was not ended for it");
    }

    #[test]
    fn the_timer_holds_the_session_down_for_its_time() {
        let (c, cap) = torn_down(&[95.0]);
        let k = router(Router::Frr, Action::Timer, &c, &cap);
        assert!(k.pass, "{}", k.reason);
        let (c, cap) = torn_down(&[60.0]);
        let k = router(Router::Frr, Action::Timer, &c, &cap);
        fails(&k, "before the configured");
        let (c, cap) = torn_down(&[]);
        let k = router(Router::Frr, Action::Timer, &c, &cap);
        fails(&k, "did not come back");
    }

    /// RFC 4486 §4's MUST: another subcode, or a bare close, is not it. A
    /// Hard Reset that carries it is (RFC 8538 §3.1).
    #[test]
    fn the_reason_must_be_the_prefix_limit() {
        let (c, cap) = torn_down(&[]);
        for (subcode, inner, ok) in [
            (1, None, true),
            (9, Some((6, 1)), true),
            (9, Some((6, 2)), false),
            (2, None, false),
        ] {
            let mut cap2 = torn_down(&[]).1;
            cap2.notices[0].subcode = subcode;
            cap2.notices[0].inner = inner;
            let k = router(Router::Frr, Action::Teardown, &c, &cap2);
            assert_eq!(k.pass, ok, "{subcode} {inner:?}: {}", k.reason);
        }
        let mut closed = cap;
        closed.notices.clear();
        let k = router(Router::Frr, Action::Teardown, &c, &closed);
        fails(&k, "did not end the session with Cease");
    }

    #[test]
    fn routes_left_after_the_session_fail() {
        let (mut c, cap) = torn_down(&[]);
        c.readings[2].families.get_mut(&V6).unwrap().fib = Some((60, 60));
        let k = router(Router::Frr, Action::Teardown, &c, &cap);
        fails(&k, "ipv6: 0 route(s) still selected");
        let (mut c, cap) = torn_down(&[]);
        c.readings[1].families.get_mut(&V4).unwrap().probes = Some((3, 0));
        fails(
            &router(Router::Frr, Action::Teardown, &c, &cap),
            "0 of 3 probes",
        );
        // No reading while it was down: nothing is shown.
        let (mut c, cap) = torn_down(&[]);
        c.readings.truncate(1);
        fails(
            &router(Router::Frr, Action::Teardown, &c, &cap),
            "no reading",
        );
    }

    /// RFC 8538 §4: with "N" exchanged, the sender of a NOTIFICATION that is
    /// not a Hard Reset keeps the routes, stale; §3.2: after a Hard Reset it
    /// does not.
    #[test]
    fn retention_follows_the_n_bit_and_the_hard_reset() {
        let build = |hard: bool, kept: bool| {
            let mut cap = Capture::default();
            session(&mut cap, 1.0, 0, 120, true);
            let (subcode, inner) = if hard { (9, Some((6, 1))) } else { (1, None) };
            cease(&mut cap, 20.5, 0, subcode, inner);
            let (mut c, _) = torn_down(&[]);
            if kept {
                for r in &mut c.readings[1..] {
                    for (f, n) in BASE {
                        r.families.insert(
                            f,
                            Seen {
                                stale: n,
                                probes: Some((3, 0)),
                                ..seen(n, n, true)
                            },
                        );
                    }
                }
            }
            router(Router::Frr, Action::Teardown, &c, &cap)
        };
        assert!(build(true, false).pass);
        assert!(build(false, true).pass, "{}", build(false, true).reason);
        fails(&build(false, false), "retention was due");
        fails(&build(true, true), "still selected");
    }

    #[test]
    fn a_limit_not_crossed_shows_nothing() {
        let (c, mut cap) = torn_down(&[]);
        cap.msgs.retain(|m| (m.t - 20.1).abs() > 1e-9);
        fails(
            &router(Router::Frr, Action::Teardown, &c, &cap),
            "was not crossed",
        );
    }

    #[test]
    fn recovery_is_by_itself_or_by_the_clear_as_documented() {
        let at = |by_itself: Option<f64>, act: Option<f64>, after: Option<f64>| {
            let (mut c, cap) = torn_down(&[]);
            (c.by_itself_at, c.acted_at, c.after_act_at) = (by_itself, act, after);
            move |r, a| checks(Mode::At(a), r, Some(&c), &cap).remove(1)
        };
        let cleared = at(None, Some(300.0), Some(310.0));
        assert!(cleared(Router::Xrd, Action::Teardown).pass);
        fails(&cleared(Router::Xrd, Action::Timer), "did not come back by");
        fails(&cleared(Router::Vjunos, Action::Teardown), "by itself");
        let alone = at(Some(260.0), None, None);
        assert!(alone(Router::Xrd, Action::Timer).pass);
        assert!(alone(Router::Vjunos, Action::Teardown).pass);
        fails(&alone(Router::Frr, Action::Teardown), "nobody clearing");
        let never = at(None, Some(300.0), None);
        fails(
            &never(Router::Frr, Action::Teardown),
            "after the session was",
        );
    }

    /// 120 wanted and 100 held; then 30 base blocks withdrawn, the 20 still
    /// missing; then a refresh at 260 and all 90 held.
    fn discarded() -> (Limited, Capture) {
        let mut cap = Capture::default();
        session(&mut cap, 1.0, 0, 80, false);
        announced(&mut cap, 20.1, 0, 80..120);
        msg(&mut cap, 260.1, 0, false, Kind::RouteRefresh(Some(V4)));
        let missing = |n, s: Seen| Seen { missing: n, ..s };
        let v6 = || seen(60, 60, true);
        let c = Limited {
            crossed_at: 20.0,
            below_at: 200.0,
            acted_at: Some(260.0),
            after_act_at: Some(262.0),
            readings: vec![
                reading("base", 5.0, true, seen(80, 80, true), v6()),
                reading("over", 30.0, true, missing(20, seen(100, 80, true)), v6()),
                reading("room", 210.0, true, missing(20, seen(70, 50, true)), v6()),
            ],
            ..Limited::default()
        };
        (c, cap)
    }

    #[test]
    fn a_router_that_discards_keeps_the_session_and_the_blocks() {
        let (c, cap) = discarded();
        for k in checks(Mode::At(Action::Discard), Router::Xrd, Some(&c), &cap) {
            assert!(k.pass, "{}: {}", k.id, k.reason);
        }
        // The same tables from a router that only warns: 20 are missing.
        let k = router(Router::Xrd, Action::Warn, &c, &cap);
        fails(&k, "held 100 IPv4 routes");
        // A block that was in place went.
        let (mut c, cap) = discarded();
        c.readings[1].families.get_mut(&V4).unwrap().base = 79;
        fails(
            &router(Router::Xrd, Action::Discard, &c, &cap),
            "a block already in place was lost",
        );
        // The session ended.
        let (c, mut cap) = discarded();
        cease(&mut cap, 20.5, 0, 1, None);
        fails(
            &router(Router::Xrd, Action::Discard, &c, &cap),
            "did not survive",
        );
    }

    /// RFC 2918 §4: the routes come back for a ROUTE-REFRESH, and by nothing
    /// else.
    #[test]
    fn discarded_routes_return_only_when_asked_for() {
        let k = |c: &Limited, cap: &Capture| {
            checks(Mode::At(Action::Discard), Router::Xrd, Some(c), cap).remove(1)
        };
        let (mut c, mut cap) = discarded();
        c.readings[2].families.get_mut(&V4).unwrap().missing = 0;
        fails(&k(&c, &cap), "had not asked");
        // Asked for by the router itself: then they may.
        msg(&mut cap, 205.0, 0, false, Kind::RouteRefresh(Some(V4)));
        assert!(k(&c, &cap).pass);
        let (mut c, cap) = discarded();
        c.after_act_at = None;
        fails(&k(&c, &cap), "did not come back after the refresh");
    }

    #[test]
    fn the_cause_must_be_in_the_log_and_the_metrics() {
        let told = |log: &[&str], metrics: &[&str]| {
            visible(&Limited {
                told: Some(Told {
                    log: log.iter().map(ToString::to_string).collect(),
                    metrics: metrics.iter().map(ToString::to_string).collect(),
                    readyz: String::new(),
                }),
                ..Limited::default()
            })
        };
        let line = "WARN session down notification=Cease/Maximum Number of Prefixes Reached";
        let m = "ironbgpd_bgp_sessions_terminated_total{peer=\"x\",reason=\"notification\"} 1";
        assert!(told(&[line], &[m]).pass);
        fails(&told(&[], &[m]), "no log line");
        fails(&told(&[line], &[]), "no session counted");
        let none = m.replace("} 1", "} 0");
        fails(&told(&[line], &[&none]), "no session counted");
    }

    /// FRR: accepted first (the session stays), then received (it ends).
    #[test]
    fn what_a_limit_counts_shows_in_whether_it_ends_the_session() {
        let build = |ended: bool| {
            let mut cap = Capture::default();
            session(&mut cap, 1.0, 0, 80, false);
            announced(&mut cap, 20.1, 0, 80..120);
            // Ended for the limit after its turn: by the next statement.
            cease(&mut cap, 90.0, 0, 1, None);
            session(&mut cap, 100.0, 1, 120, false);
            if ended {
                cease(&mut cap, 110.0, 1, 1, None);
            }
            let (mut c, _) = torn_down(&[]);
            c.turns = vec![
                Turn {
                    counted: Counted::Accepted,
                    over_at: 20.0,
                    one_more_at: 30.0,
                    below_at: 40.0,
                },
                Turn {
                    counted: Counted::Received,
                    over_at: 105.0,
                    one_more_at: 120.0,
                    below_at: 130.0,
                },
            ];
            checks(Mode::Counts, Router::Frr, Some(&c), &cap).remove(0)
        };
        assert!(build(true).pass, "{}", build(true).reason);
        fails(&build(false), "documented to count Received");
    }

    fn own_run() -> (Limited, Capture) {
        let mut cap = Capture::default();
        session(&mut cap, 1.0, 0, 90, false);
        let call = |name: &str, want_refused: bool| Call {
            name: name.into(),
            want_refused,
            refused: want_refused.then(|| ("ResourceExhausted".to_owned(), true)),
            originated_exact: true,
            router_exact: true,
        };
        let (mut c, _) = torn_down(&[]);
        c.readings.truncate(1);
        c.calls = vec![
            call("a", true),
            call("b", true),
            call("c", false),
            call("d", true),
        ];
        (c, cap)
    }

    #[test]
    fn ironbgpds_own_limit_refuses_and_keeps_everything() {
        let k = |c: &Limited, cap: &Capture| checks(Mode::Own, Router::Frr, Some(c), cap).remove(0);
        let (c, cap) = own_run();
        assert!(k(&c, &cap).pass, "{}", k(&c, &cap).reason);
        let broken: [(&str, Broken); 6] = [
            ("refusal wanted true", |c| c.calls[0].refused = None),
            ("refusal wanted true", |c| {
                c.calls[0].refused = Some(("ResourceExhausted".into(), false));
            }),
            ("refusal wanted true", |c| {
                c.calls[0].refused = Some(("InvalidArgument".into(), true));
            }),
            ("refusal wanted false", |c| {
                c.calls[2].refused = Some(("ResourceExhausted".into(), true));
            }),
            ("ironbgpd's table", |c| c.calls[1].originated_exact = false),
            ("the router does not", |c| c.calls[1].router_exact = false),
        ];
        for (with, defect) in broken {
            let (mut c, cap) = own_run();
            defect(&mut c);
            fails(&k(&c, &cap), with);
        }
        let (c, mut cap) = own_run();
        announced(&mut cap, 30.0, 0, 90..105);
        fails(&k(&c, &cap), "105 IPv4 routes announced at most");
        let (c, mut cap) = own_run();
        cease(&mut cap, 30.0, 0, 1, None);
        fails(&k(&c, &cap), "did not survive");
    }

    /// A scenario that stopped early fails every verdict it declared.
    #[test]
    fn no_record_fails_every_limit_verdict() {
        for s in super::super::scenarios::Scenario::LIMITS {
            let mode = s.limit().unwrap();
            let got = checks(mode, Router::Vjunos, None, &Capture::default());
            let ids: Vec<&str> = got.iter().map(|c| c.id.as_str()).collect();
            assert_eq!(ids, mode.declared());
            assert!(got.iter().all(|c| !c.pass));
        }
    }

    /// The statements go into the lab's own configurations, in both
    /// families, as the vendors document them.
    #[test]
    fn the_limits_are_written_into_the_labs_configurations() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lab");
        let read = |p: &str| std::fs::read_to_string(root.join(p)).unwrap();
        let cases = [
            (
                Router::Frr,
                "frr-judge/router/frr.conf",
                Action::Timer,
                "maximum-prefix 100 restart 1\n",
            ),
            (
                Router::Frr,
                "frr-judge/router/frr.conf",
                Action::Warn,
                "maximum-prefix 100 warning-only\n",
            ),
            (
                Router::Xrd,
                "xrd-judge/router/xrd.cfg",
                Action::Teardown,
                "   maximum-prefix 100 75\n",
            ),
            (
                Router::Xrd,
                "xrd-judge/router/xrd.cfg",
                Action::Discard,
                "maximum-prefix 100 75 discard-extra-paths\n",
            ),
            (
                Router::Vjunos,
                "vjunos-judge/router/vjunos.conf",
                Action::Discard,
                "prefix-limit { maximum 100; drop-excess 75; }\n",
            ),
            (
                Router::Vjunos,
                "vjunos-judge/router/vjunos.conf",
                Action::Warn,
                "prefix-limit { maximum 100; }\n",
            ),
        ];
        for (r, file, action, want) in cases {
            let conf = read(file);
            let out = router_config(&conf, r, Some((action, statements(r)[0]))).unwrap();
            assert_eq!(out.matches(want).count(), 2, "{want}");
            assert_eq!(router_config(&conf, r, None).unwrap(), conf);
            assert_eq!(
                out.contains("   soft-reconfiguration inbound always\n"),
                r == Router::Xrd && action != Action::Discard
            );
        }
        assert!(
            router_config(
                "router bgp 1\n",
                Router::Frr,
                Some((Action::Warn, Counted::Accepted))
            )
            .is_err()
        );
        assert!(frr_line(Counted::Received).ends_with("maximum-prefix 100 force"));
        assert!(junos_change(Counted::Received, Counted::Accepted).contains(
            "delete protocols bgp group speaker family inet unicast prefix-limit; set protocols bgp group speaker family inet unicast accepted-prefix-limit maximum 100"
        ));
        let speaker = read("common/speaker/ironbgpd.toml");
        let own = speaker_config(&speaker, true).unwrap();
        let (daemon, peer) = own.split_once("[[peers]]").unwrap();
        assert!(daemon.contains("max_originated_routes_v4 = 90\n"));
        assert!(peer.ends_with("automatic_retry_limit = 0\n"));
        assert!(
            !speaker_config(&speaker, false)
                .unwrap()
                .contains("max_originated")
        );
    }
}
