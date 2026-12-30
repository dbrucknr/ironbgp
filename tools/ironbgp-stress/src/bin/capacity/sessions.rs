//! When each receiver's session came up and ended, and why, from BIRD's own
//! log (#608).
//!
//! The monitor polls `show protocols` every `POLL`, so it can miss a session
//! that came and went between two readings, and it never learns why one ended.
//! BIRD logs each change as it happens (`debug { states, events }`): the
//! session established, the NOTIFICATION or TCP close that ended it, and the
//! end. This module reads that log. It is used for two things:
//!
//! - **Verdict:** a session that ends inside a [`Window`], a span in which the
//!   harness did nothing to end it, fails the run, with the cause BIRD logged.
//! - **Latency:** a change that was under way while its receiver had no
//!   session waited for the session, not for the daemon's queues. It is
//!   reported as `outage`, apart from the latency classes.

use super::{
    ChangeRecord, Command, DumpClass, Duration, Instant, Res, Stdio, receiver_container, receivers,
    secs,
};

/// BIRD's configuration for this log: times in seconds since the epoch, so
/// they need no time zone.
pub(super) const BIRD_LOG_TIME: &str = "timeformat log \"%s.%6f\";\n";
/// Lines for `protocol bgp dut`: one log line per session event, none per
/// route or UPDATE.
pub(super) const BIRD_DEBUG: &str = "  debug { states, events };\n";

/// One end or start of a session, at BIRD's wall-clock time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SessionEvent {
    at: Duration,
    change: Change,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Change {
    Up,
    Ended(String),
}

/// Seconds since the epoch, written with six decimals.
fn parse_stamp(s: &str) -> Option<Duration> {
    let (whole, micros) = s.split_once('.')?;
    if micros.len() != 6 {
        return None;
    }
    Some(Duration::from_secs(whole.parse().ok()?) + Duration::from_micros(micros.parse().ok()?))
}

/// The session events in a BIRD log written with `BIRD_LOG_TIME`.
///
/// The cause of an end is the last line before it that gives one:
/// `Received: …` (the peer's NOTIFICATION), `Error: …` (BIRD's own),
/// `Connection closed` or `Connection lost (…)` (TCP), or `Shutdown requested`
/// (a command on BIRD's CLI).
fn parse_log(log: &str) -> Vec<SessionEvent> {
    let mut out = Vec::new();
    let mut cause: Option<&str> = None;
    for line in log.lines() {
        // bird: <time> [<thread>] <<class>> dut: <text>
        let Some((head, text)) = line.split_once(" dut: ") else {
            continue;
        };
        let Some(at) = head
            .strip_prefix("bird: ")
            .and_then(|h| h.split_whitespace().next())
            .and_then(parse_stamp)
        else {
            continue;
        };
        let causes = ["Received: ", "Error: ", "Connection ", "Shutdown requested"];
        if text == "BGP session established" {
            cause = None;
            let change = Change::Up;
            out.push(SessionEvent { at, change });
        } else if text == "BGP session closed" {
            let why = cause.take().unwrap_or("no cause logged").to_string();
            let change = Change::Ended(why);
            out.push(SessionEvent { at, change });
        } else if causes.iter().any(|c| text.starts_with(c)) {
            cause = Some(text);
        }
    }
    out
}

/// A span in which the sessions of `receivers` must hold once they are up.
struct Window {
    name: String,
    receivers: Vec<usize>,
    from: Instant,
    /// `None` until the phase closes it: a phase that fails leaves its window
    /// open, so a session that ended is still named beside the failure.
    to: Option<Instant>,
    /// The harness ends the session itself once: the first end is its own.
    resets: bool,
}

/// One session of a receiver ending, and the next one starting.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Outage {
    down: Duration,
    up: Option<Duration>,
    cause: String,
}

fn outages(events: &[SessionEvent]) -> Vec<Outage> {
    let mut out: Vec<Outage> = Vec::new();
    for e in events {
        match &e.change {
            Change::Ended(cause) => out.push(Outage {
                down: e.at,
                up: None,
                cause: cause.clone(),
            }),
            Change::Up => {
                if let Some(o) = out.last_mut() {
                    o.up.get_or_insert(e.at);
                }
            }
        }
    }
    out
}

/// What one run knows of its receivers' sessions.
pub(super) struct SessionLog {
    /// One reading of both clocks, to place BIRD's times among the harness's.
    clock: (Instant, Duration),
    /// Per receiver.
    events: Vec<Vec<SessionEvent>>,
    windows: Vec<Window>,
}

impl Default for SessionLog {
    fn default() -> Self {
        let wall = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("the clock is past 1970");
        Self::new((Instant::now(), wall), receivers())
    }
}

impl SessionLog {
    fn new(clock: (Instant, Duration), count: usize) -> Self {
        Self {
            clock,
            events: vec![Vec::new(); count],
            windows: Vec::new(),
        }
    }

    fn wall(&self, t: Instant) -> Duration {
        let (i0, w0) = self.clock;
        match t.checked_duration_since(i0) {
            Some(after) => w0 + after,
            None => w0.saturating_sub(i0 - t),
        }
    }

    /// From now on, the sessions of `receivers` must hold once they are up.
    pub(super) fn open(&mut self, name: impl Into<String>, receivers: &[usize], from: Instant) {
        self.windows.push(Window {
            name: name.into(),
            receivers: receivers.to_vec(),
            from,
            to: None,
            resets: false,
        });
    }

    /// From `from` on the harness ends receiver `i`'s session once, and the next
    /// one must hold. Which that is comes from the log: the first session a
    /// reading shows may already be a later one.
    pub(super) fn open_reset(&mut self, name: impl Into<String>, i: usize, from: Instant) {
        self.open(name, &[i], from);
        self.windows.last_mut().expect("just opened").resets = true;
    }

    /// Closes every open window: what follows may end a session.
    pub(super) fn close(&mut self) {
        let now = Instant::now();
        for w in &mut self.windows {
            w.to.get_or_insert(now);
        }
    }

    /// Adds the events of receiver `i`'s log that are later than those known.
    /// The log goes with its container, so read it before removing one.
    fn add(&mut self, i: usize, log: &str) {
        let last = self.events[i].last().map(|e| e.at);
        self.events[i].extend(
            parse_log(log)
                .into_iter()
                .filter(|e| last.is_none_or(|l| e.at > l)),
        );
    }

    /// Reads the logs of `which` from their containers.
    pub(super) async fn read(&mut self, which: &[usize]) -> Res<()> {
        for &i in which {
            let name = receiver_container(i);
            let read = Command::new("docker")
                .args(["logs", &name])
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .output();
            let out = tokio::time::timeout(Duration::from_secs(30), read)
                .await
                .map_err(|_| format!("receiver {i}: its log was not read within 30 s"))?
                .map_err(|e| format!("receiver {i}: its log: {e}"))?;
            if !out.status.success() {
                return Err(format!("receiver {i}: its log: {}", out.status));
            }
            // BIRD logs to stderr.
            self.add(i, &String::from_utf8_lossy(&out.stderr));
        }
        Ok(())
    }

    /// Judges every window: a line for each session that ended inside one, and
    /// for each window of which the log shows no session at all (the log then
    /// proves nothing about it). Empty if every session held.
    fn judge(&self) -> Vec<String> {
        let mut out = Vec::new();
        for w in &self.windows {
            let from = self.wall(w.from);
            let to = w.to.map_or(Duration::MAX, |t| self.wall(t));
            for &i in &w.receivers {
                let events = &self.events[i];
                if !events.iter().any(|e| e.change == Change::Up && e.at <= to) {
                    out.push(format!(
                        "receiver {i}: its log shows no session established by the end of {}",
                        w.name
                    ));
                }
                let mut own = w.resets;
                for o in outages(events) {
                    if o.down < from || o.down > to || std::mem::take(&mut own) {
                        continue;
                    }
                    let back = o.up.map_or_else(
                        || "not established again".to_string(),
                        |u| {
                            format!(
                                "established again after {:.2} s",
                                secs(u.saturating_sub(o.down))
                            )
                        },
                    );
                    out.push(format!(
                        "receiver {i}: session ended {:.2} s into {} ({}), {back}",
                        secs(o.down.saturating_sub(from)),
                        w.name,
                        o.cause
                    ));
                }
                if own {
                    out.push(format!(
                        "receiver {i}: its log does not show the harness's own reset in {}",
                        w.name
                    ));
                }
            }
        }
        out
    }

    /// Whether receiver `i` had lost its session at some moment from `from`
    /// to `to`.
    fn lost_during(&self, i: usize, from: Instant, to: Instant) -> bool {
        let (from, to) = (self.wall(from), self.wall(to));
        outages(&self.events[i])
            .iter()
            .any(|o| o.down <= to && o.up.is_none_or(|u| u >= from))
    }

    /// Classes as `outage` the changes of `records` that were under way while
    /// a receiver they waited for had no session. `first` is the receiver of
    /// each record's first visibility time.
    pub(super) fn classify(&self, records: &mut [ChangeRecord], first: usize) {
        for r in records {
            let lost = r
                .vis
                .iter()
                .enumerate()
                .any(|(j, seen)| self.lost_during(first + j, r.start, r.start + *seen));
            if lost {
                r.class = DumpClass::Outage;
            }
        }
    }
}

/// Reads the logs a last time and judges the run's windows, if it had any. A
/// log that cannot be read fails the run: it is no evidence that nothing ended.
pub(super) async fn judge_run(res: Res<()>, sessions: &mut SessionLog) -> Res<()> {
    if sessions.windows.is_empty() {
        return res;
    }
    let which: Vec<usize> = (0..sessions.events.len()).collect();
    let mut ended: Vec<String> = sessions.read(&which).await.err().into_iter().collect();
    ended.extend(sessions.judge());
    with_sessions(res, &ended)
}

/// `res`, failed also by every line of `SessionLog::judge`.
fn with_sessions(res: Res<()>, ended: &[String]) -> Res<()> {
    match (res, ended) {
        (res, []) => res,
        (Ok(()), ended) => Err(ended.join("; ")),
        (Err(e), ended) => Err(format!("{}; {e}", ended.join("; "))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    /// Recorded from BIRD 3.4.1 with this module's log settings, against a
    /// second BIRD: the peer restarts its protocol, then this side is disabled
    /// and enabled on its CLI, then the peer's process is killed. Lines that
    /// repeat a channel's state are left out.
    const RECORDED: &str = "\
bird: 1797623282.486781 [0001] <TRACE> dut: Connect delayed by 1 seconds
bird: 1797623283.477852 [0001] <TRACE> dut: Connecting to 127.0.0.32 from local address 127.0.0.31
bird: 1797623283.478081 [0001] <TRACE> dut: Connected
bird: 1797623283.478272 [0001] <TRACE> dut: BGP session established
bird: 1797623283.478272 [0001] <TRACE> dut: State changed to up
bird: 1797623283.478447 [0001] <TRACE> dut.ipv4: Export state changed from PARTIAL to READY
bird: 1797623294.847810 [0001] <RMT> dut: Received: Administrative reset
bird: 1797623294.847810 [0001] <TRACE> dut: BGP session closed
bird: 1797623294.847810 [0001] <TRACE> dut: State changed to stop
bird: 1797623294.848147 [0001] <TRACE> dut: Connect delayed by 1 seconds
bird: 1797623295.613304 [0001] <TRACE> dut: Incoming connection from 127.0.0.32 (port 39397) accepted
bird: 1797623295.613430 [0001] <TRACE> dut: BGP session established
bird: 1797623302.906145 [0000] <INFO> Disabling protocol dut
bird: 1797623302.906145 [0000] <TRACE> dut: Shutting down
bird: 1797623302.906145 [0000] <TRACE> dut: Shutdown requested
bird: 1797623302.906304 [0000] <TRACE> dut: State changed to stop
bird: 1797623302.906304 [0000] <TRACE> dut: BGP session closed
bird: 1797623303.698978 [0001] <TRACE> dut: Incoming connection from 127.0.0.32 (port 37099) rejected
bird: 1797623304.587126 [0001] <TRACE> dut: Incoming connection from 127.0.0.32 (port 51865) accepted
bird: 1797623304.587195 [0001] <TRACE> dut: BGP session established
bird: 1797623311.999649 [0001] <TRACE> dut: Connection closed
bird: 1797623311.999649 [0001] <TRACE> dut: BGP session closed
bird: 1797623312.872594 [0001] <TRACE> dut: Connection lost (Connection refused)
";
    /// The whole second in which the recording starts.
    const START: u64 = 1_797_623_282;

    /// A log whose harness clock read `t0` at `START`.
    fn recorded(t0: Instant) -> SessionLog {
        let mut s = SessionLog::new((t0, Duration::from_secs(START)), 1);
        s.add(0, RECORDED);
        s
    }

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    #[test]
    fn a_recorded_log_gives_each_session_and_why_it_ended() {
        let t = |s, us| Duration::from_secs(START + s) + Duration::from_micros(us);
        let up = |at| SessionEvent {
            at,
            change: Change::Up,
        };
        let ended = |at, why: &str| SessionEvent {
            at,
            change: Change::Ended(why.into()),
        };
        assert_eq!(
            parse_log(RECORDED),
            vec![
                up(t(1, 478_272)),
                ended(t(12, 847_810), "Received: Administrative reset"),
                up(t(13, 613_430)),
                ended(t(20, 906_304), "Shutdown requested"),
                up(t(22, 587_195)),
                ended(t(29, 999_649), "Connection closed"),
            ]
        );
    }

    #[test]
    fn a_session_that_ends_inside_a_window_is_named_with_its_cause() {
        let t0 = Instant::now();
        let mut s = recorded(t0);
        // The peer's reset is 12.85 s after START, in this window and not in
        // the next, which ends before the CLI's disable at 20.91 s.
        s.windows.push(Window {
            name: "dump 1".into(),
            receivers: vec![0],
            from: at(t0, 10_000),
            to: Some(at(t0, 14_000)),
            resets: false,
        });
        s.windows.push(Window {
            name: "dump 2".into(),
            receivers: vec![0],
            from: at(t0, 14_000),
            to: Some(at(t0, 20_000)),
            resets: false,
        });
        assert_eq!(
            s.judge(),
            vec![
                "receiver 0: session ended 2.85 s into dump 1 (Received: Administrative \
                 reset), established again after 0.77 s"
            ]
        );
    }

    #[test]
    fn an_open_window_reaches_to_the_end_of_the_log() {
        let t0 = Instant::now();
        let mut s = recorded(t0);
        s.open("burst", &[0], at(t0, 25_000));
        assert_eq!(
            s.judge(),
            vec![
                "receiver 0: session ended 5.00 s into burst (Connection closed), not \
                 established again"
            ]
        );
    }

    /// The peer's reset at 12.85 s is the harness's. The session after it lasts
    /// until 20.91 s: an end that a reading of the third session, up at
    /// 22.59 s, would never show.
    #[test]
    fn after_the_harness_s_own_reset_the_very_next_session_must_hold() {
        let t0 = Instant::now();
        let mut s = recorded(t0);
        s.open_reset("reset", 0, at(t0, 12_000));
        s.windows[0].to = Some(at(t0, 25_000));
        assert_eq!(
            s.judge(),
            vec![
                "receiver 0: session ended 8.91 s into reset (Shutdown requested), \
                 established again after 1.68 s"
            ]
        );
        s.windows[0].to = Some(at(t0, 20_000));
        assert_eq!(s.judge(), Vec::<String>::new());
        // A reset that the log does not show proves nothing.
        s.windows[0].from = at(t0, 14_000);
        assert_eq!(
            s.judge(),
            vec!["receiver 0: its log does not show the harness's own reset in reset"]
        );
    }

    #[test]
    fn a_log_without_a_session_is_not_evidence_that_one_held() {
        let t0 = Instant::now();
        let mut s = SessionLog::new((t0, Duration::from_secs(START)), 1);
        s.add(0, "bird: something else entirely\n");
        s.open("advertise", &[0], t0);
        assert_eq!(
            s.judge(),
            vec!["receiver 0: its log shows no session established by the end of advertise"]
        );
    }

    #[test]
    fn reading_a_log_twice_adds_nothing_the_second_time() {
        let mut s = recorded(Instant::now());
        let once = s.events[0].clone();
        s.add(0, RECORDED);
        assert_eq!(s.events[0], once);
    }

    /// A block made at `ms` after START and seen `vis` ms later.
    fn change(t0: Instant, ms: u64, vis: u64) -> ChangeRecord {
        ChangeRecord {
            dump: 1,
            prefix: IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),
            block: true,
            start: at(t0, ms),
            after_enable: Duration::ZERO,
            api: Duration::ZERO,
            vis: vec![Duration::from_millis(vis)],
            res: vec![Duration::ZERO],
            class: DumpClass::Mid,
        }
    }

    #[test]
    fn only_changes_under_way_during_an_outage_are_classed_as_one() {
        let t0 = Instant::now();
        // The session was down from 12.848 s to 13.613 s.
        let mut r = vec![
            change(t0, 12_000, 100),   // seen before it ended
            change(t0, 12_800, 3_000), // made before, seen after
            change(t0, 13_000, 2_000), // made while down
            change(t0, 13_700, 100),   // made on the new session
        ];
        recorded(t0).classify(&mut r, 0);
        assert_eq!(
            r.iter().map(|r| r.class).collect::<Vec<_>>(),
            vec![
                DumpClass::Mid,
                DumpClass::Outage,
                DumpClass::Outage,
                DumpClass::Mid
            ]
        );
    }

    #[test]
    fn a_session_that_ended_fails_a_run_that_passed_and_explains_one_that_failed() {
        let ended = vec!["receiver 0: session ended".to_string()];
        assert_eq!(with_sessions(Ok(()), &[]), Ok(()));
        assert_eq!(
            with_sessions(Ok(()), &ended),
            Err("receiver 0: session ended".into())
        );
        assert_eq!(
            with_sessions(Err("deadline".into()), &ended),
            Err("receiver 0: session ended; deadline".into())
        );
    }
}
