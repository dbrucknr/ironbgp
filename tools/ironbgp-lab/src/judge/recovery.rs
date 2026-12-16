//! Host loss (#283): the verdict that the speaker's host was lost, not its
//! process killed (`judge.host_loss`), and the recovery timeline at the
//! receiving router (`judge.recovery`).
//!
//! The timeline is evidence, not a deadline: no maximum is set for any of
//! its intervals yet (#283, #612). `judge.recovery` fails only when a
//! milestone is missing or out of order, which means an observer failed or
//! the speaker never came back, never because an interval is long.
//!
//! Both are pure functions of the harness's record of the loss
//! ([`HostLoss`]) and of the session capture, tested here against
//! hand-made inputs, each with the defect it must catch.

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::checks::Check;
use super::model::Family;
use super::wire::{Capture, Kind};

/// What the harness did and saw around the loss of the speaker's host.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HostLoss {
    /// When the host was lost: its side of the link silenced (unless the
    /// `host-loss-noisy` control left it), just before its container was
    /// destroyed.
    pub lost_at: f64,
    /// When the destroyed container was gone.
    pub destroyed_at: f64,
    /// When the new container was requested, just before `docker run` (its
    /// entrypoint can start ironbgpd before the call returns): the recovery
    /// timeline's `back`. The path came back earlier, at `path_back_at`.
    pub back_at: f64,
    /// The speaker's container before and after (Docker IDs).
    pub old_container: String,
    pub new_container: String,
    /// The state directory's files when the new container was created:
    /// where the restart marker should be (detail only; the router's view
    /// of R is `judge.gr.open`).
    pub state_files: Vec<String>,
    /// The router's table read while the session was down: when, routes,
    /// of which stale (FRR with Graceful Restart).
    pub outage_read: Option<(f64, usize, usize)>,
    /// The first read of the router's table after the new session that
    /// held exactly the desired set: when the read began and ended.
    pub table_at: Option<(f64, f64)>,
    /// The negotiated Hold Time of the session the loss ended, from the
    /// router (seconds).
    pub hold: f64,
    /// The first time the router, polled every half second while the host
    /// was down, no longer reported the session Established: its own
    /// detection of the loss. A NOTIFICATION it sends then can stay queued
    /// behind the KEEPALIVEs the lost host never acknowledged, so the
    /// capture need not show it.
    #[serde(default)]
    pub router_down_at: Option<f64>,
    /// When the path came back: taken just before the speaker's side is no
    /// longer silenced (`host-loss-noisy` never silenced it; the instant is
    /// the same). From here the router's segments reach the speaker's
    /// namespace, which has no socket and no listener until the new
    /// container starts, so its kernel answers them with a RST: that is the
    /// end of `judge.host_loss`'s silent window, not `back_at`. Absent in
    /// records written before it existed; `back_at` stands in.
    #[serde(default)]
    pub path_back_at: Option<f64>,
}

/// The end of the silent window: when the path came back.
fn path_back(h: &HostLoss) -> f64 {
    h.path_back_at.unwrap_or(h.back_at)
}

/// The stream that carried the session the loss ended: the last one with a
/// message from the speaker before it.
fn old_stream(h: &HostLoss, cap: &Capture) -> Option<u64> {
    cap.msgs
        .iter()
        .filter(|m| m.from_speaker && m.t < h.lost_at)
        .max_by(|a, b| a.t.total_cmp(&b.t))
        .map(|m| m.stream)
}

/// The stream of the first session after the host came back: the first
/// one, by its first message, with an UPDATE or End-of-RIB from the speaker
/// and no message before `back_at`.
fn new_stream(h: &HostLoss, cap: &Capture) -> Option<(u64, f64)> {
    cap.sessions()
        .into_iter()
        .filter_map(|s| {
            let first = cap
                .msgs
                .iter()
                .filter(|m| m.stream == s)
                .map(|m| m.t)
                .reduce(f64::min)?;
            (first >= h.back_at).then_some((s, first))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1))
}

/// `judge.host_loss`: the loss was a host's, not a process's. From the
/// loss until the path came back (`path_back_at`) the speaker sent nothing,
/// not even a FIN or a RST (a killed process's kernel closes its sockets; a
/// lost host's does not), and from then on it said nothing on the old
/// connections but a RST (its kernel no longer knows them). A new container replaced the old one, and a
/// session was up before the loss.
#[must_use]
pub fn host_loss_check(h: &HostLoss, cap: &Capture) -> Check {
    let mut problems = Vec::new();
    let path = path_back(h);
    if !(h.lost_at > 0.0 && path > h.lost_at && h.back_at >= path) {
        problems.push(format!(
            "no outage recorded (lost at {:.3}, path back at {path:.3}, container requested at {:.3})",
            h.lost_at, h.back_at
        ));
    }
    if h.old_container.is_empty() || h.new_container.is_empty() {
        problems.push("the speaker's containers were not recorded".into());
    } else if h.old_container == h.new_container {
        problems.push(format!(
            "the speaker's container {} was not replaced",
            h.old_container
        ));
    }
    let old = old_stream(h, cap);
    if old.is_none() {
        problems.push("no session from the speaker before the loss".into());
    }
    let down = |t: f64| t >= h.lost_at && t < path;
    let spoke: Vec<String> = cap
        .msgs
        .iter()
        .filter(|m| m.from_speaker && down(m.t))
        .map(|m| format!("{:?} at {:.3} (stream {})", m.kind, m.t, m.stream))
        .collect();
    if !spoke.is_empty() {
        problems.push(format!(
            "{} BGP message(s) from the speaker while its host was down, e.g. {}",
            spoke.len(),
            spoke[0]
        ));
    }
    let closed: Vec<String> = cap
        .speaker_closes
        .iter()
        .filter(|c| down(c.t))
        .map(|c| {
            format!(
                "{} at {:.3} (stream {})",
                if c.fin { "FIN" } else { "RST" },
                c.t,
                c.stream
            )
        })
        .collect();
    if !closed.is_empty() {
        problems.push(format!(
            "the speaker closed {} connection(s) while its host was down, as a killed process does, not a lost host: {}",
            closed.len(),
            closed.join(", ")
        ));
    }
    // The old connections after the host came back: streams that carried
    // anything before the loss.
    let old_streams: std::collections::BTreeSet<u64> = cap
        .msgs
        .iter()
        .filter(|m| m.t < h.lost_at)
        .map(|m| m.stream)
        .collect();
    let after: Vec<String> = cap
        .msgs
        .iter()
        .filter(|m| m.from_speaker && m.t >= path && old_streams.contains(&m.stream))
        .map(|m| format!("{:?} at {:.3} (stream {})", m.kind, m.t, m.stream))
        .chain(
            cap.speaker_closes
                .iter()
                .filter(|c| c.fin && c.t >= path && old_streams.contains(&c.stream))
                .map(|c| format!("FIN at {:.3} (stream {})", c.t, c.stream)),
        )
        .collect();
    if !after.is_empty() {
        problems.push(format!(
            "the new host spoke on a connection of the old one: {}",
            after.join(", ")
        ));
    }
    let n = problems.len();
    Check {
        id: "judge.host_loss".into(),
        pass: n == 0,
        reason: if n == 0 {
            String::new()
        } else {
            format!("{n} problem(s); first: {}", problems[0])
        },
        detail: json!({
            "lost_at": h.lost_at, "destroyed_at": h.destroyed_at,
            "path_back_at": path, "back_at": h.back_at,
            "silent_window_s": path - h.lost_at,
            "old_container": h.old_container, "new_container": h.new_container,
            "old_stream": old, "state_files_at_recreation": h.state_files,
            "speaker_closes": cap.speaker_closes, "problems": problems,
        }),
    }
}

/// One milestone of the timeline.
#[derive(Debug, Clone, Serialize)]
pub struct Milestone {
    pub name: &'static str,
    pub t: Option<f64>,
    /// What the time was read from.
    pub source: String,
}

/// One interval between two milestones, labelled by what it was spent on.
#[derive(Debug, Clone, Serialize)]
pub struct Interval {
    pub from: &'static str,
    pub to: &'static str,
    pub seconds: f64,
    pub cause: String,
}

/// What the timeline is built from beside the capture.
pub struct TimelineInputs<'a> {
    pub loss: &'a HostLoss,
    /// Every ironbgpd start, in order (host time), across containers.
    pub starts: &'a [f64],
    /// Every `CompleteReplay` that answered: when it was called, outcome.
    pub replays: &'a [(f64, String)],
    /// Graceful Restart on: whether the router must keep the routes of the
    /// session the loss ended (`checks::retains`); `None` without it.
    pub retains: Option<bool>,
}

/// `judge.recovery`: the recovery timeline at the receiver (#283):
/// loss detected by the router, routes retained or flushed, path and peer
/// available, the next dial, Established, End-of-RIB, the desired table
/// installed at the router. Each interval is labelled by its cause where
/// the record shows it. Fails only when a milestone is missing or out of
/// order.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn recovery_check(inp: &TimelineInputs, cap: &Capture) -> Check {
    let h = inp.loss;
    let old = old_stream(h, cap);
    let new = new_stream(h, cap);
    let mut problems = Vec::new();

    // Loss detected by the router: the router itself no longer reporting
    // the session Established (polled), its NOTIFICATION on the old session
    // (a Hold Timer expiry, RFC 4271 §6.5), or the old connection closing,
    // or at the latest the new connection's OPEN (RFC 4724 §4.2: the
    // subsequent open connection is the indication).
    let speaker_last = old.and_then(|s| {
        cap.msgs
            .iter()
            .filter(|m| m.stream == s && m.from_speaker && m.t < h.lost_at)
            .map(|m| m.t)
            .reduce(f64::max)
    });
    let notification = old.and_then(|s| {
        cap.msgs
            .iter()
            .filter(|m| {
                m.stream == s
                    && !m.from_speaker
                    && m.t >= h.lost_at
                    && matches!(m.kind, Kind::Notification)
            })
            .map(|m| m.t)
            .reduce(f64::min)
    });
    let close = old
        .and_then(|s| cap.closes.get(&s).copied())
        .filter(|t| *t >= h.lost_at);
    let first_open = new.and_then(|(s, _)| {
        cap.msgs
            .iter()
            .filter(|m| m.stream == s && matches!(m.kind, Kind::Open(_)))
            .min_by(|a, b| a.t.total_cmp(&b.t))
            .map(|m| (m.t, m.from_speaker))
    });
    let detected = [
        h.router_down_at
            .filter(|t| *t >= h.lost_at)
            .map(|t| (t, "router")),
        notification.map(|t| (t, "notification")),
        close.map(|t| (t, "close")),
        first_open.map(|(t, _)| (t, "open")),
    ]
    .into_iter()
    .flatten()
    .min_by(|a, b| a.0.total_cmp(&b.0));
    let detected_cause = match detected {
        Some((t, "router")) => {
            let silent = speaker_last.map(|l| t - l);
            match silent {
                Some(s) if s >= h.hold - 1.0 && s <= h.hold + 3.0 => format!(
                    "the router's Hold Timer: the router stopped reporting the session Established {s:.1} s after the speaker's last message, the Hold Time being {} s (polled every 0.5 s)",
                    h.hold
                ),
                Some(s) => format!(
                    "the router stopped reporting the session Established {s:.1} s after the speaker's last message (Hold Time {} s; polled every 0.5 s)",
                    h.hold
                ),
                None => "the router stopped reporting the session Established".into(),
            }
        }
        Some((t, "notification")) => {
            let silent = speaker_last.map(|l| t - l);
            match silent {
                Some(s) if (s - h.hold).abs() <= 2.0 => format!(
                    "the router's Hold Timer: its NOTIFICATION came {s:.1} s after the speaker's last message, the Hold Time being {} s",
                    h.hold
                ),
                Some(s) => format!(
                    "the router's NOTIFICATION, {s:.1} s after the speaker's last message (Hold Time {} s)",
                    h.hold
                ),
                None => "the router's NOTIFICATION".into(),
            }
        }
        Some((_, "close")) => "the old connection closed (FIN or RST)".into(),
        Some(_) => "the new connection's OPEN (RFC 4724 §4.2)".into(),
        None => String::new(),
    };

    let start = inp.starts.iter().copied().find(|s| *s >= h.back_at);
    let replay = start.and_then(|s| {
        inp.replays
            .iter()
            .filter(|(t, o)| *t >= s && o == "Released")
            .map(|(t, _)| *t)
            .reduce(f64::min)
    });
    let established = new.and_then(|(s, _)| {
        let first_ka = |side: bool| {
            cap.msgs
                .iter()
                .filter(|m| m.stream == s && m.from_speaker == side)
                .filter(|m| matches!(m.kind, Kind::Keepalive))
                .map(|m| m.t)
                .reduce(f64::min)
        };
        Some(first_ka(true)?.max(first_ka(false)?))
    });
    let eor: Vec<(Family, f64)> = new
        .map(|(s, _)| {
            Family::ALL
                .iter()
                .filter_map(|f| {
                    cap.msgs
                        .iter()
                        .filter(|m| {
                            m.stream == s
                                && m.from_speaker
                                && matches!(m.kind, Kind::EndOfRib(g) if g == *f)
                        })
                        .map(|m| (*f, m.t))
                        .next()
                })
                .collect()
        })
        .unwrap_or_default();
    let installed = h.table_at.map(|(_, b)| b);

    let ms = vec![
        Milestone {
            name: "lost",
            t: (h.lost_at > 0.0).then_some(h.lost_at),
            source: "harness: the speaker's side silenced, its container destroyed".into(),
        },
        Milestone {
            name: "detected",
            t: detected.map(|d| d.0),
            source: format!("capture: {detected_cause}"),
        },
        Milestone {
            name: "back",
            t: (h.back_at > 0.0).then_some(h.back_at),
            source: format!(
                "harness: the new container requested ({:.3} s after the path was restored)",
                h.back_at - path_back(h)
            ),
        },
        Milestone {
            name: "started",
            t: start,
            source: "the new container's log: ironbgpd started".into(),
        },
        Milestone {
            name: "dial",
            t: first_open.map(|o| o.0),
            source: format!(
                "capture: the new session's first OPEN{}",
                match first_open {
                    Some((_, true)) => ", from the speaker",
                    Some((_, false)) => ", from the router",
                    None => "",
                }
            ),
        },
        Milestone {
            name: "established",
            t: established,
            source: "capture: the first KEEPALIVE each way on the new session".into(),
        },
        Milestone {
            name: "installed",
            t: installed,
            source: format!(
                "router: the first read of its table holding exactly the desired set{}",
                h.table_at
                    .map(|(a, b)| format!(", begun {a:.3}, done {b:.3}"))
                    .unwrap_or_default()
            ),
        },
    ];
    for m in &ms {
        if m.t.is_none() {
            problems.push(format!("milestone {:?} not observed", m.name));
        }
    }
    let at = |n: &str| ms.iter().find(|m| m.name == n).and_then(|m| m.t);
    for (a, b) in [
        ("lost", "detected"),
        ("lost", "back"),
        ("back", "started"),
        ("started", "dial"),
        ("dial", "established"),
        ("established", "installed"),
    ] {
        if let (Some(x), Some(y)) = (at(a), at(b))
            && y < x
        {
            problems.push(format!("{b} at {y:.3} comes before {a} at {x:.3}"));
        }
    }

    let retention = match inp.retains {
        Some(true) => {
            "retained, marked stale (RFC 4724 §4.2; after a Hold Timer expiry RFC 8538 §4, the N bit exchanged)"
        }
        Some(false) => {
            "flushed: the session ended in a NOTIFICATION without the N bit exchanged (RFC 4724 §4: normal BGP procedures)"
        }
        None => "flushed: no Graceful Restart",
    };
    let mut iv = Vec::new();
    let mut push = |from: &'static str, to: &'static str, cause: String| {
        if let (Some(x), Some(y)) = (at(from), at(to)) {
            iv.push(Interval {
                from,
                to,
                seconds: y - x,
                cause,
            });
        }
    };
    push("lost", "detected", detected_cause.clone());
    push(
        "lost",
        "back",
        "the host down: the scenario's choice, longer than the Hold Time".into(),
    );
    push(
        "back",
        "started",
        "the new container starting ironbgpd".into(),
    );
    push(
        "started",
        "dial",
        match replay {
            Some(r) => format!(
                "startup and the controller's replay: CompleteReplay called {:.1} s after the start (sessions held until then, ADR-019), then the next connection attempt (ConnectRetry or the router's connect timer)",
                r - start.unwrap_or(r)
            ),
            None => "startup, then the next connection attempt (ConnectRetry or the router's connect timer)".into(),
        },
    );
    push(
        "dial",
        "established",
        "handshake: OPEN and KEEPALIVE each way".into(),
    );
    push(
        "established",
        "installed",
        "the speaker's initial update (and End-of-RIB) and the router's installation, up to the read that saw it".into(),
    );
    push(
        "lost",
        "installed",
        "in all: from the loss to the desired table at the router".into(),
    );
    push(
        "detected",
        "installed",
        "from the router's detection to the desired table at the router".into(),
    );

    let n = problems.len();
    Check {
        id: "judge.recovery".into(),
        pass: n == 0,
        reason: if n == 0 {
            String::new()
        } else {
            format!("{n} problem(s); first: {}", problems[0])
        },
        detail: json!({
            "milestones": ms, "intervals": iv, "retention": retention,
            "outage_read": h.outage_read.map(|(t, routes, stale)| json!({"t": t, "routes": routes, "stale": stale})),
            "complete_replay": replay,
            "end_of_rib": eor.iter().map(|(f, t)| json!({"family": f.name(), "t": t})).collect::<Vec<_>>(),
            "old_stream": old, "new_stream": new.map(|n| n.0),
            "note": "evidence, not a deadline: no maximum is set for any interval (#283, #612)",
            "problems": problems,
        }),
    }
}

#[cfg(test)]
#[allow(clippy::float_cmp)]
mod tests {
    use super::*;
    use crate::judge::wire::{Msg, SpeakerClose};

    fn msg(t: f64, stream: u64, from_speaker: bool, kind: Kind) -> Msg {
        Msg {
            t,
            stream,
            from_speaker,
            kind,
        }
    }

    /// A host lost at 100 for 105 s behind a 90 s Hold Time: the old
    /// session (stream 0) had KEEPALIVEs each way up to 95; the router's
    /// Hold Timer sends a NOTIFICATION at 185; the host is back at 205, the
    /// new ironbgpd starts at 206, CompleteReplay at 208, the speaker's
    /// OPEN at 209 on stream 1, KEEPALIVEs at 209.1 and 209.2, End-of-RIB
    /// at 209.5, the table read matching at 210 to 211.
    fn timeline() -> (HostLoss, Capture, Vec<f64>, Vec<(f64, String)>) {
        let h = HostLoss {
            lost_at: 100.0,
            destroyed_at: 101.0,
            back_at: 205.0,
            path_back_at: Some(204.0),
            old_container: "aaa".into(),
            new_container: "bbb".into(),
            state_files: vec!["restart-marker".into()],
            outage_read: Some((206.5, 10, 10)),
            table_at: Some((210.0, 211.0)),
            hold: 90.0,
            router_down_at: None,
        };
        let mut msgs = vec![
            msg(1.0, 0, true, Kind::Open(None)),
            msg(1.0, 0, false, Kind::Open(None)),
            msg(2.0, 0, true, Kind::EndOfRib(Family::Ipv4)),
            msg(95.0, 0, true, Kind::Keepalive),
            msg(95.0, 0, false, Kind::Keepalive),
            msg(125.0, 0, false, Kind::Keepalive),
            msg(185.0, 0, false, Kind::Notification),
            msg(209.0, 1, true, Kind::Open(None)),
            msg(209.05, 1, false, Kind::Open(None)),
            msg(209.1, 1, true, Kind::Keepalive),
            msg(209.2, 1, false, Kind::Keepalive),
            msg(209.5, 1, true, Kind::EndOfRib(Family::Ipv4)),
            msg(209.5, 1, true, Kind::EndOfRib(Family::Ipv6)),
        ];
        msgs.sort_by(|a, b| a.t.total_cmp(&b.t));
        let mut cap = Capture {
            msgs,
            ..Capture::default()
        };
        cap.closes.insert(0, 185.0);
        (
            h,
            cap,
            vec![0.5, 206.0],
            vec![(0.8, "Released".into()), (208.0, "Released".into())],
        )
    }

    fn judge(h: &HostLoss, cap: &Capture, starts: &[f64], replays: &[(f64, String)]) -> Check {
        recovery_check(
            &TimelineInputs {
                loss: h,
                starts,
                replays,
                retains: Some(true),
            },
            cap,
        )
    }

    fn interval(c: &Check, from: &str, to: &str) -> (f64, String) {
        let i = c.detail["intervals"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["from"] == from && i["to"] == to)
            .unwrap_or_else(|| panic!("no {from}..{to} in {}", c.detail));
        (
            i["seconds"].as_f64().unwrap(),
            i["cause"].as_str().unwrap().to_owned(),
        )
    }

    #[test]
    fn a_silent_host_loss_passes() {
        let (h, cap, _, _) = timeline();
        let c = host_loss_check(&h, &cap);
        assert!(c.pass, "{}", c.reason);
    }

    /// Control: the container destroyed without silencing its side, so the
    /// dying process's kernel sent a FIN.
    /// Codex on #615: once the path is back, the router's retransmissions
    /// reach a namespace with no socket and no listener, whose kernel
    /// answers with a RST, before the new container is even requested
    /// (path back at 204, container at 205). That RST is not a killed
    /// process; a RST or a BGP message while the path was still silenced
    /// is.
    #[test]
    fn a_reset_after_the_path_is_back_but_before_the_container_passes() {
        let (h, mut cap, _, _) = timeline();
        cap.speaker_closes.push(SpeakerClose {
            stream: 0,
            t: 204.5,
            fin: false,
        });
        let c = host_loss_check(&h, &cap);
        assert!(c.pass, "{}", c.reason);

        let (h, mut cap, _, _) = timeline();
        cap.speaker_closes.push(SpeakerClose {
            stream: 0,
            t: 203.9,
            fin: false,
        });
        let c = host_loss_check(&h, &cap);
        assert!(
            !c.pass && c.reason.contains("RST at 203.900"),
            "{}",
            c.reason
        );

        let (h, mut cap, _, _) = timeline();
        cap.msgs.push(msg(203.9, 0, true, Kind::Keepalive));
        let c = host_loss_check(&h, &cap);
        assert!(
            !c.pass && c.reason.contains("while its host was down"),
            "{}",
            c.reason
        );
    }

    #[test]
    fn a_fin_while_the_host_is_down_fails() {
        let (h, mut cap, _, _) = timeline();
        cap.speaker_closes.push(SpeakerClose {
            stream: 0,
            t: 101.0,
            fin: true,
        });
        let c = host_loss_check(&h, &cap);
        assert!(!c.pass);
        assert!(c.reason.contains("killed process"), "{}", c.reason);
        // A RST is a close too.
        cap.speaker_closes[0].fin = false;
        assert!(!host_loss_check(&h, &cap).pass);
    }

    /// Once back, a RST on the old connection is what a rebooted kernel
    /// answers; a FIN or a BGP message means the old socket lived on.
    #[test]
    fn after_the_return_only_a_reset_may_reach_an_old_connection() {
        let (h, mut cap, _, _) = timeline();
        cap.speaker_closes.push(SpeakerClose {
            stream: 0,
            t: 206.0,
            fin: false,
        });
        assert!(host_loss_check(&h, &cap).pass);
        cap.speaker_closes[0].fin = true;
        let c = host_loss_check(&h, &cap);
        assert!(!c.pass);
        assert!(c.reason.contains("new host spoke"), "{}", c.reason);
        let (h, mut cap, _, _) = timeline();
        cap.msgs.push(msg(206.0, 0, true, Kind::Keepalive));
        assert!(!host_loss_check(&h, &cap).pass);
    }

    /// Controls: a message while down; the container not replaced; no
    /// outage recorded; no session before the loss.
    #[test]
    fn a_loss_that_was_not_one_fails() {
        let (h, mut cap, _, _) = timeline();
        cap.msgs.push(msg(150.0, 0, true, Kind::Keepalive));
        assert!(!host_loss_check(&h, &cap).pass);
        let (mut h, cap, _, _) = timeline();
        h.new_container = h.old_container.clone();
        assert!(host_loss_check(&h, &cap).reason.contains("not replaced"));
        let (mut h, cap, _, _) = timeline();
        h.back_at = 0.0;
        assert!(!host_loss_check(&h, &cap).pass);
        let (h, mut cap, _, _) = timeline();
        cap.msgs.retain(|m| m.t > 100.0);
        assert!(
            host_loss_check(&h, &cap)
                .reason
                .contains("no session from the speaker")
        );
    }

    /// The timeline's intervals, derived by hand from `timeline`.
    #[test]
    fn the_timeline_is_read_from_the_record() {
        let (h, cap, starts, replays) = timeline();
        let c = judge(&h, &cap, &starts, &replays);
        assert!(c.pass, "{}", c.reason);
        let (s, cause) = interval(&c, "lost", "detected");
        assert!((s - 85.0).abs() < 1e-9);
        // 185 - 95 = 90 s after the speaker's last message: the Hold Timer.
        assert!(cause.contains("Hold Timer"), "{cause}");
        assert!((interval(&c, "lost", "back").0 - 105.0).abs() < 1e-9);
        assert!((interval(&c, "back", "started").0 - 1.0).abs() < 1e-9);
        let (s, cause) = interval(&c, "started", "dial");
        assert!((s - 3.0).abs() < 1e-9);
        assert!(cause.contains("CompleteReplay called 2.0 s"), "{cause}");
        assert!((interval(&c, "dial", "established").0 - 0.2).abs() < 1e-9);
        assert!((interval(&c, "established", "installed").0 - 1.8).abs() < 1e-9);
        assert!((interval(&c, "lost", "installed").0 - 111.0).abs() < 1e-9);
        assert_eq!(c.detail["new_stream"], 1);
        assert_eq!(c.detail["old_stream"], 0);
        assert_eq!(c.detail["end_of_rib"].as_array().unwrap().len(), 2);
    }

    /// The router's own report, polled, comes first when the capture shows
    /// no NOTIFICATION (it stayed queued behind unacknowledged data); a
    /// report from before the loss is not a detection of it.
    #[test]
    fn the_router_reporting_the_session_down_is_the_detection() {
        let (mut h, mut cap, starts, replays) = timeline();
        cap.msgs.retain(|m| !matches!(m.kind, Kind::Notification));
        cap.closes.clear();
        h.router_down_at = Some(185.3);
        let c = judge(&h, &cap, &starts, &replays);
        assert!(c.pass, "{}", c.reason);
        let (s, cause) = interval(&c, "lost", "detected");
        assert!((s - 85.3).abs() < 1e-9);
        assert!(cause.contains("Hold Timer"), "{cause}");
        // A close dated before the loss is no detection of it either.
        cap.closes.insert(0, 50.0);
        h.router_down_at = Some(99.0);
        let (s, _) = interval(&judge(&h, &cap, &starts, &replays), "lost", "detected");
        assert!(
            (s - 109.0).abs() < 1e-9,
            "a report before the loss was taken"
        );
    }

    /// Without a NOTIFICATION or close on the old session, the new OPEN is
    /// the detection (RFC 4724 §4.2).
    #[test]
    fn without_a_notification_the_new_open_is_the_detection() {
        let (h, mut cap, starts, replays) = timeline();
        cap.msgs.retain(|m| !matches!(m.kind, Kind::Notification));
        cap.closes.clear();
        let c = judge(&h, &cap, &starts, &replays);
        assert!(c.pass, "{}", c.reason);
        let (s, cause) = interval(&c, "lost", "detected");
        assert!((s - 109.0).abs() < 1e-9);
        assert!(cause.contains("RFC 4724"), "{cause}");
    }

    /// Controls: each milestone missing fails the verdict, naming it.
    #[test]
    fn a_missing_milestone_fails() {
        let (h, cap, starts, replays) = timeline();
        // No start after the return (the new container's log not read).
        let c = judge(&h, &cap, &starts[..1], &replays);
        assert!(!c.pass);
        assert!(c.reason.contains("\"started\""), "{}", c.reason);
        // The table never matched.
        let mut h2 = h.clone();
        h2.table_at = None;
        assert!(
            judge(&h2, &cap, &starts, &replays)
                .reason
                .contains("\"installed\"")
        );
        // No new session on the wire.
        let mut cap2 = Capture {
            msgs: cap.msgs.iter().filter(|m| m.stream == 0).cloned().collect(),
            ..Capture::default()
        };
        cap2.closes.clear();
        let c = judge(&h, &cap2, &starts, &replays);
        assert!(!c.pass);
        assert!(c.reason.contains("\"dial\""), "{}", c.reason);
        // Established needs a KEEPALIVE each way.
        let mut cap3 = Capture {
            msgs: cap.msgs.clone(),
            ..Capture::default()
        };
        cap3.msgs
            .retain(|m| !(m.stream == 1 && !m.from_speaker && matches!(m.kind, Kind::Keepalive)));
        assert!(
            judge(&h, &cap3, &starts, &replays)
                .reason
                .contains("\"established\"")
        );
    }

    /// Control: a table read that matched before the session was up is out
    /// of order (the read cannot have seen the new session's routes).
    #[test]
    fn an_out_of_order_timeline_fails() {
        let (mut h, cap, starts, replays) = timeline();
        h.table_at = Some((150.0, 151.0));
        let c = judge(&h, &cap, &starts, &replays);
        assert!(!c.pass);
        assert!(c.reason.contains("comes before"), "{}", c.reason);
    }

    /// The retention label follows the expectation it is given.
    #[test]
    fn the_retention_is_labelled_by_the_graceful_restart_rule() {
        let (h, cap, starts, replays) = timeline();
        for (r, word) in [
            (Some(true), "retained"),
            (Some(false), "without the N bit"),
            (None, "no Graceful Restart"),
        ] {
            let c = recovery_check(
                &TimelineInputs {
                    loss: &h,
                    starts: &starts,
                    replays: &replays,
                    retains: r,
                },
                &cap,
            );
            assert!(
                c.detail["retention"].as_str().unwrap().contains(word),
                "{}",
                c.detail["retention"]
            );
        }
    }

    // ---- Survivors of cargo-mutants (#617). ----

    /// The new session is whichever stream it came on: here stream 7, with
    /// a stray connection (stream 3) before the loss that never carried a
    /// session.
    #[test]
    fn the_new_session_is_found_by_its_messages_not_its_number() {
        let (h, mut cap, starts, replays) = timeline();
        for m in &mut cap.msgs {
            if m.stream == 1 {
                m.stream = 7;
            }
        }
        cap.msgs.push(msg(50.0, 3, false, Kind::Open(None)));
        let c = judge(&h, &cap, &starts, &replays);
        assert!(c.pass, "{}", c.reason);
        assert_eq!(c.detail["new_stream"], 7);
        assert!((interval(&c, "dial", "established").0 - 0.2).abs() < 1e-9);
    }

    /// README: `judge.host_loss` fails when "the container was not
    /// replaced" (a container not recorded is not shown replaced), and an
    /// outage needs a silent window: the path back after the loss.
    #[test]
    fn a_host_loss_needs_both_containers_and_a_silent_window() {
        for (old, new) in [("", "bbb"), ("aaa", ""), ("", "")] {
            let (mut h, cap, _, _) = timeline();
            h.old_container = old.into();
            h.new_container = new.into();
            let c = host_loss_check(&h, &cap);
            assert!(
                !c.pass && c.reason.contains("containers were not recorded"),
                "{old:?} {new:?}: {}",
                c.reason
            );
        }
        let (mut h, cap, _, _) = timeline();
        h.path_back_at = Some(h.lost_at);
        let c = host_loss_check(&h, &cap);
        assert!(
            !c.pass && c.reason.contains("no outage recorded"),
            "{}",
            c.reason
        );
    }

    /// README: the router's report and its NOTIFICATION "are labelled as
    /// the router's Hold Timer when they come a Hold Time after the
    /// speaker's last message": the report within the poll's slack (1 s
    /// before, 3 s after: it is polled every 0.5 s), the NOTIFICATION
    /// within 2 s. The speaker's last message is its own, on the old
    /// session, before the loss (95 here); a KEEPALIVE the router sent
    /// later, still before the loss (99), is not it. End-of-RIB times are the speaker's markers on the
    /// new session.
    #[test]
    fn the_detection_is_labelled_the_hold_timer_only_a_hold_time_after_the_speaker() {
        let by_router = |at: f64| {
            let (mut h, mut cap, starts, replays) = timeline();
            cap.msgs.push(msg(99.0, 0, false, Kind::Keepalive));
            cap.msgs.retain(|m| !matches!(m.kind, Kind::Notification));
            cap.closes.clear();
            h.router_down_at = Some(at);
            interval(&judge(&h, &cap, &starts, &replays), "lost", "detected").1
        };
        for at in [184.0, 185.0, 188.0] {
            assert!(
                by_router(at).contains("Hold Timer"),
                "{at}: {}",
                by_router(at)
            );
        }
        for at in [183.9, 188.1] {
            assert!(
                !by_router(at).contains("Hold Timer"),
                "{at}: {}",
                by_router(at)
            );
        }
        let by_notification = |at: f64| {
            let (h, mut cap, starts, replays) = timeline();
            cap.msgs.push(msg(99.0, 0, false, Kind::Keepalive));
            for m in &mut cap.msgs {
                if matches!(m.kind, Kind::Notification) {
                    m.t = at;
                }
            }
            cap.closes.clear();
            interval(&judge(&h, &cap, &starts, &replays), "lost", "detected").1
        };
        for at in [183.0, 187.0] {
            let cause = by_notification(at);
            assert!(cause.contains("Hold Timer"), "{at}: {cause}");
        }
        for at in [182.9, 187.1] {
            let cause = by_notification(at);
            assert!(
                !cause.contains("Hold Timer") && cause.contains("NOTIFICATION"),
                "{at}: {cause}"
            );
        }

        let (h, cap, starts, replays) = timeline();
        let c = judge(&h, &cap, &starts, &replays);
        let eor: Vec<f64> = c.detail["end_of_rib"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["t"].as_f64().unwrap())
            .collect();
        assert_eq!(eor, [209.5, 209.5]);
    }
}
