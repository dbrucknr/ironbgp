//! A peer corrected after it was refused (#164, #283): the verdicts
//! `judge.corrected_peer.refused` (the precondition: the speaker refused
//! the wrong router, more than once) and `judge.corrected_peer.recovered`
//! (after the correction a session came up by the speaker's own retry and
//! the router held exactly the desired set). They are separate so that a
//! control for the missing retry is caught by what happens after the
//! correction, not by a refused phase that fell short.
//!
//! The router's OPEN carries the wrong AS, so the speaker refuses it; the
//! router's configuration is then corrected, and nothing is done to
//! ironbgpd. The per-peer session owns retry after a protocol failure
//! (#164's contract; ADR-023: an `IdleHoldTimer` that doubles from 1 s to at
//! most 60 s, and a bound only after a peer's refusing Cease, which a Bad
//! Peer AS is not), so a session must come up again by itself, and the
//! router must end with exactly the desired set. The router is passive in
//! this scenario: it never dials, so only the speaker's retry can bring the
//! session back.
//!
//! A pure function of the harness's record ([`Corrected`]) and the session
//! capture, tested here against hand-made inputs, each with the defect it
//! must catch.

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::checks::Check;
use super::wire::{Capture, Kind};

/// What the harness did and saw.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Corrected {
    /// When the router was given the wrong AS.
    pub wrong_at: f64,
    /// When its configuration was corrected.
    pub corrected_at: f64,
    /// How long the harness waited for the session after the correction.
    pub window_s: f64,
    /// The first read of the router's table after the new session that
    /// held exactly the desired set: when the read began and ended.
    pub table_at: Option<(f64, f64)>,
}

/// The precondition's verdict: refusals while the router was wrong.
pub const REFUSED: &str = "judge.corrected_peer.refused";
/// The recovery's verdict: a session and the desired table after the
/// correction.
pub const RECOVERED: &str = "judge.corrected_peer.recovered";

/// One connection, by its first message.
fn first_msg(cap: &Capture, stream: u64) -> Option<f64> {
    cap.msgs
        .iter()
        .filter(|m| m.stream == stream)
        .map(|m| m.t)
        .reduce(f64::min)
}

/// `judge.corrected_peer.refused` and `.recovered`: while the router claimed the wrong AS the
/// speaker refused its OPEN (a NOTIFICATION from the speaker after the
/// router's OPEN, on a connection that never carried an UPDATE), more than
/// once; after the correction a session came up (an UPDATE or End-of-RIB
/// from the speaker on a connection begun after it) within the harness's
/// window, and the router then held exactly the desired set.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn corrected_peer_checks(c: &Corrected, cap: &Capture) -> [Check; 2] {
    // Problems of the refused phase (and of the record), then of the
    // recovery.
    let mut problems = Vec::new();
    if !(c.wrong_at > 0.0 && c.corrected_at > c.wrong_at) {
        problems.push(format!(
            "no misconfiguration recorded (wrong at {:.3}, corrected at {:.3})",
            c.wrong_at, c.corrected_at
        ));
    }
    let sessions = cap.sessions();
    // Connections refused by the speaker while the router was wrong.
    let mut streams: Vec<u64> = cap.msgs.iter().map(|m| m.stream).collect();
    streams.sort_unstable();
    streams.dedup();
    let refused: Vec<(u64, f64)> = streams
        .iter()
        .filter(|s| !sessions.contains(s))
        .filter_map(|s| {
            let on: Vec<_> = cap.msgs.iter().filter(|m| m.stream == *s).collect();
            let open = on
                .iter()
                .filter(|m| !m.from_speaker && matches!(m.kind, Kind::Open(_)))
                .map(|m| m.t)
                .reduce(f64::min)?;
            let note = on
                .iter()
                .filter(|m| m.from_speaker && matches!(m.kind, Kind::Notification))
                .map(|m| m.t)
                .reduce(f64::min)?;
            (note >= open && open >= c.wrong_at && open < c.corrected_at).then_some((*s, open))
        })
        .collect();
    if refused.len() < 2 {
        problems.push(format!(
            "{} OPEN(s) refused by the speaker while the router was wrong: fewer than two, so the retry while refused is not shown",
            refused.len()
        ));
    }
    let gaps: Vec<f64> = refused.windows(2).map(|w| w[1].1 - w[0].1).collect();
    let refused_problems = std::mem::take(&mut problems);
    // The first session after the correction.
    let after = sessions
        .iter()
        .filter_map(|s| first_msg(cap, *s).map(|t| (*s, t)))
        .filter(|(_, t)| *t >= c.corrected_at)
        .min_by(|a, b| a.1.total_cmp(&b.1));
    let established = after.and_then(|(s, _)| {
        let ka = |side: bool| {
            cap.msgs
                .iter()
                .filter(|m| m.stream == s && m.from_speaker == side)
                .filter(|m| matches!(m.kind, Kind::Keepalive))
                .map(|m| m.t)
                .reduce(f64::min)
        };
        Some(ka(true)?.max(ka(false)?))
    });
    match after {
        None => problems.push(format!(
            "no session after the correction at {:.3}, in the {} s the harness waited: the speaker did not retry",
            c.corrected_at, c.window_s
        )),
        Some((s, t)) => {
            if !cap
                .msgs
                .iter()
                .any(|m| m.stream == s && m.from_speaker && matches!(m.kind, Kind::Open(_)))
            {
                problems.push(format!("session {s} at {t:.3} has no OPEN from the speaker"));
            }
            match established {
                None => problems.push(format!(
                    "session {s} at {t:.3}: no KEEPALIVE each way, so not shown Established"
                )),
                Some(e) if e > c.corrected_at + c.window_s => problems.push(format!(
                    "session {s} Established at {e:.3}, {:.3} s after the correction: later than the {} s window",
                    e - c.corrected_at,
                    c.window_s
                )),
                Some(_) => {}
            }
        }
    }
    if after.is_some() && c.table_at.is_none() {
        problems.push("the router never held exactly the desired set after the new session".into());
    }
    let detail = json!({
        "wrong_at": c.wrong_at, "corrected_at": c.corrected_at, "window_s": c.window_s,
        "refused": refused.iter().map(|(s, t)| json!({"stream": s, "router_open": t})).collect::<Vec<_>>(),
        "seconds_between_refused_attempts": gaps,
        "session_after": after.map(|(s, t)| json!({"stream": s, "first_message": t})),
        "correction_to_first_message_s": after.map(|(_, t)| t - c.corrected_at),
        "correction_to_established_s": established.map(|t| t - c.corrected_at),
        "correction_to_table_s": c.table_at.map(|(_, b)| b - c.corrected_at),
        "table_read": c.table_at,
        "refused_problems": refused_problems,
        "recovery_problems": problems,
    });
    let check = |id: &str, problems: &[String]| {
        let n = problems.len();
        Check {
            id: id.into(),
            pass: n == 0,
            reason: if n == 0 {
                String::new()
            } else {
                format!("{n} problem(s); first: {}", problems[0])
            },
            detail: detail.clone(),
        }
    };
    [
        check(REFUSED, &refused_problems),
        check(RECOVERED, &problems),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both verdicts as one: passes when both do; the first failure's
    /// reason; the shared detail.
    fn corrected_peer_check(c: &Corrected, cap: &Capture) -> Check {
        let [a, b] = corrected_peer_checks(c, cap);
        let failed = if a.pass { b.clone() } else { a.clone() };
        Check {
            id: "both".into(),
            pass: a.pass && b.pass,
            reason: failed.reason,
            detail: a.detail,
        }
    }

    /// The live `no-retry` control (`stop-restarts:3`), as the capture shows
    /// it: three refused attempts while the router is wrong (streams 1 to
    /// 3), the fourth restart never armed, so nothing after the correction.
    /// It must fail `.recovered` and pass `.refused`: the control is caught
    /// by the missing recovery, not by a short refused phase (Codex on
    /// #616).
    #[test]
    fn the_no_retry_control_fails_on_the_recovery_alone() {
        let (c, mut cap) = record();
        cap.msgs.retain(|m| m.stream <= 3);
        let mut c = c;
        c.table_at = None;
        let [refused, recovered] = corrected_peer_checks(&c, &cap);
        assert_eq!(
            (refused.id.as_str(), recovered.id.as_str()),
            (REFUSED, RECOVERED)
        );
        assert!(refused.pass, "{}", refused.reason);
        assert!(!recovered.pass);
        assert!(
            recovered.reason.contains("did not retry"),
            "{}",
            recovered.reason
        );
        // As the control sweep judges it: caught on `.recovered`, with no
        // harness or observer failure.
        let failures = [crate::verdict::Failure::Failed {
            id: recovered.id.clone(),
            reason: recovered.reason.clone(),
        }];
        assert!(crate::judge::run::control_case(RECOVERED, false, &failures).is_ok());
    }

    /// A short refused phase fails `.refused` only: it is no evidence of
    /// the recovery either way.
    #[test]
    fn one_refusal_fails_the_precondition_not_the_recovery() {
        let (c, mut cap) = record();
        cap.msgs.retain(|m| !(1..=3).contains(&m.stream));
        let [refused, recovered] = corrected_peer_checks(&c, &cap);
        assert!(
            !refused.pass && refused.reason.contains("fewer than two"),
            "{}",
            refused.reason
        );
        assert!(recovered.pass, "{}", recovered.reason);
    }

    #[test]
    fn a_recovery_after_the_window_fails() {
        // Codex on #616: the window is a bound on the captured Established
        // time, not only on the harness's wait.
        let (mut c, cap) = record();
        c.window_s = 1.02; // Established at 41.03, 1.03 s after 40.0
        let check = corrected_peer_check(&c, &cap);
        assert!(!check.pass, "{}", check.reason);
        assert!(check.reason.contains("later than the"), "{}", check.reason);
        c.window_s = 1.04;
        assert!(corrected_peer_check(&c, &cap).pass);
    }
    use crate::judge::model::Family;
    use crate::judge::wire::Msg;

    fn msg(t: f64, stream: u64, from_speaker: bool, kind: Kind) -> Msg {
        Msg {
            t,
            stream,
            from_speaker,
            kind,
        }
    }

    /// A session (stream 0) up to 10; the router is made wrong at 10 and
    /// corrected at 40. The speaker dials at 11, 13, 17, 25 (streams 1 to 4)
    /// and refuses each OPEN; at 41 it dials (stream 5) and the session
    /// comes up, End-of-RIB at 41.5; the table read matched at 42 to 43.
    fn record() -> (Corrected, Capture) {
        let c = Corrected {
            wrong_at: 10.0,
            corrected_at: 40.0,
            window_s: 180.0,
            table_at: Some((42.0, 43.0)),
        };
        let mut msgs = vec![
            msg(1.0, 0, true, Kind::Open(None)),
            msg(1.0, 0, false, Kind::Open(None)),
            msg(2.0, 0, true, Kind::EndOfRib(Family::Ipv4)),
            msg(10.0, 0, false, Kind::Notification),
        ];
        for (i, t) in [11.0, 13.0, 17.0, 25.0].iter().enumerate() {
            let s = i as u64 + 1;
            msgs.push(msg(*t, s, true, Kind::Open(None)));
            msgs.push(msg(t + 0.01, s, false, Kind::Open(None)));
            msgs.push(msg(t + 0.02, s, true, Kind::Notification));
        }
        msgs.extend([
            msg(41.0, 5, true, Kind::Open(None)),
            msg(41.01, 5, false, Kind::Open(None)),
            msg(41.02, 5, true, Kind::Keepalive),
            msg(41.03, 5, false, Kind::Keepalive),
            msg(41.5, 5, true, Kind::EndOfRib(Family::Ipv4)),
        ]);
        msgs.sort_by(|a, b| a.t.total_cmp(&b.t));
        (
            c,
            Capture {
                msgs,
                ..Capture::default()
            },
        )
    }

    #[test]
    fn a_peer_corrected_and_dialled_again_passes() {
        let (c, cap) = record();
        let k = corrected_peer_check(&c, &cap);
        assert!(k.pass, "{}", k.reason);
        assert_eq!(k.detail["refused"].as_array().unwrap().len(), 4);
        // The retry's pace, as ADR-023 doubles it: 2, 4, 8 s.
        let gaps: Vec<f64> = k.detail["seconds_between_refused_attempts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| g.as_f64().unwrap())
            .collect();
        assert_eq!(gaps.len(), 3);
        for (g, want) in gaps.iter().zip([2.0, 4.0, 8.0]) {
            assert!((g - want).abs() < 1e-9, "{gaps:?}");
        }
        assert!((k.detail["correction_to_established_s"].as_f64().unwrap() - 1.03).abs() < 1e-9);
    }

    /// Control: the speaker stopped retrying (the `stop-restarts` mutant):
    /// no session after the correction.
    #[test]
    fn no_retry_after_the_correction_fails() {
        let (c, mut cap) = record();
        cap.msgs.retain(|m| m.stream != 5);
        let k = corrected_peer_check(&c, &cap);
        assert!(!k.pass);
        assert!(k.reason.contains("did not retry"), "{}", k.reason);
    }

    /// Control: a session that came up before the correction (the router
    /// never refused, or the record is wrong) is not one after it.
    #[test]
    fn a_session_before_the_correction_does_not_count() {
        let (mut c, cap) = record();
        c.corrected_at = 50.0;
        let k = corrected_peer_check(&c, &cap);
        assert!(!k.pass);
        assert!(
            k.reason.contains("no session after the correction"),
            "{}",
            k.reason
        );
    }

    /// Control: no refused OPEN (the misconfiguration did nothing): the
    /// scenario shows no recovery.
    #[test]
    fn without_a_refusal_the_scenario_shows_nothing() {
        let (c, mut cap) = record();
        cap.msgs
            .retain(|m| !(m.from_speaker && matches!(m.kind, Kind::Notification)));
        let k = corrected_peer_check(&c, &cap);
        assert!(!k.pass);
        assert!(k.reason.contains("refused by the speaker"), "{}", k.reason);
    }

    /// Controls: the table never matched; the new session never reached
    /// Established; no misconfiguration recorded.
    #[test]
    fn an_incomplete_recovery_fails() {
        let (mut c, cap) = record();
        c.table_at = None;
        assert!(
            corrected_peer_check(&c, &cap)
                .reason
                .contains("never held exactly")
        );
        let (c, mut cap) = record();
        cap.msgs
            .retain(|m| !(m.stream == 5 && !m.from_speaker && matches!(m.kind, Kind::Keepalive)));
        assert!(
            corrected_peer_check(&c, &cap)
                .reason
                .contains("Established")
        );
        let (mut c, cap) = record();
        c.wrong_at = 0.0;
        assert!(!corrected_peer_check(&c, &cap).pass);
    }

    // ---- Survivors of cargo-mutants (#617). ----

    /// README: `.refused` counts the router's OPENs "the speaker refused
    /// ... while it was wrong", and fails on fewer than two. A refusal is
    /// the speaker's NOTIFICATION answering the router's OPEN (RFC 4271
    /// §6.2: "If the Autonomous System field of the OPEN message is
    /// unacceptable, then the Error Subcode MUST be set to Bad Peer AS"), on
    /// an OPEN the router sent after it was made wrong. Each variant takes
    /// one of `record`'s four refusals (streams 1 to 4) away; two left
    /// still pass, one does not.
    #[test]
    fn a_refusal_is_the_speakers_notification_to_the_routers_open_while_wrong() {
        let refused = |c: &Corrected, cap: &Capture| {
            let [r, _] = corrected_peer_checks(c, cap);
            (r.pass, r.detail["refused"].as_array().unwrap().len())
        };
        let (c, cap) = record();
        let of = |msgs: &Vec<Msg>| {
            let mut msgs = msgs.clone();
            msgs.sort_by(|a, b| a.t.total_cmp(&b.t));
            Capture {
                msgs,
                ..Capture::default()
            }
        };
        assert_eq!(refused(&c, &cap), (true, 4));
        // Stream 1: no OPEN from the router (the speaker's OPEN and its
        // NOTIFICATION only).
        let mut msgs = cap.msgs.clone();
        msgs.retain(|m| !(m.stream == 1 && !m.from_speaker && matches!(m.kind, Kind::Open(_))));
        assert_eq!(refused(&c, &of(&msgs)), (true, 3));
        // Stream 2: the speaker's NOTIFICATION came before the router's
        // OPEN, so it answers something else.
        for m in &mut msgs {
            if m.stream == 2 && m.from_speaker && matches!(m.kind, Kind::Notification) {
                m.t = 12.9;
            }
        }
        assert_eq!(refused(&c, &of(&msgs)), (true, 2));
        // Stream 3: the router's OPEN came before it was made wrong.
        msgs.retain(|m| m.stream != 3);
        msgs.extend([
            msg(5.0, 3, true, Kind::Open(None)),
            msg(5.01, 3, false, Kind::Open(None)),
            msg(5.02, 3, true, Kind::Notification),
        ]);
        assert_eq!(refused(&c, &of(&msgs)), (false, 1));
        // Two refusals are enough ("fewer than two" fails).
        let mut msgs = cap.msgs.clone();
        msgs.retain(|m| !(3..=4).contains(&m.stream));
        assert_eq!(refused(&c, &of(&msgs)), (true, 2));
    }

    /// The new session must show the speaker's own OPEN (the session the
    /// speaker's retry brought up), on that session, not on another.
    #[test]
    fn the_session_after_the_correction_needs_the_speakers_open_on_it() {
        let (c, mut cap) = record();
        cap.msgs
            .retain(|m| !(m.stream == 5 && m.from_speaker && matches!(m.kind, Kind::Open(_))));
        let [refused, recovered] = corrected_peer_checks(&c, &cap);
        assert!(refused.pass, "{}", refused.reason);
        assert!(!recovered.pass);
        assert!(
            recovered.reason.contains("has no OPEN from the speaker"),
            "{}",
            recovered.reason
        );
    }

    /// README: `.recovered` fails when the KEEPALIVEs each way came "later
    /// than the 180 s window", measured from the correction.
    #[test]
    fn the_window_is_counted_from_the_correction() {
        let (c, cap) = record();
        // Established at 41.03, 1.03 s after the correction at 40.
        assert!(corrected_peer_checks(&c, &cap)[1].pass);
        // The same session 200 s later: Established 201.03 s after the
        // correction, past the 180 s window.
        let mut msgs = cap.msgs.clone();
        for m in &mut msgs {
            if m.stream == 5 {
                m.t += 200.0;
            }
        }
        let late = Capture {
            msgs,
            ..Capture::default()
        };
        let [_, recovered] = corrected_peer_checks(&c, &late);
        assert!(
            !recovered.pass && recovered.reason.contains("201.030 s after the correction"),
            "{}",
            recovered.reason
        );
    }
}
