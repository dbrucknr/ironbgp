//! Bursts: many changes at once, with no pause between them, over a full
//! table, while the receiver reads normally, slowly, or not at all.
//!
//! One burst of a given size is, on each connection, back to back: announce,
//! withdraw, announce with other attributes, withdraw, announce again, and
//! withdraw half. So it has additions, removals, and both of the same
//! prefixes, and ends with part of them present, with attributes used only at
//! the end. The client's record says what must be left.

use std::{
    ops::Range,
    path::Path,
    time::{Duration, Instant},
};

use clap::ValueEnum;

use crate::{
    Options,
    client::{self, Sending},
    climb::{REST, finish},
    daemon::Daemon,
    host::Guard,
    ledger::{Request, Set},
    receiver::Reading,
    report::Case,
    rig::{Rig, Sabotage},
};

pub const COLUMNS: &[&str] = &[
    "burst",
    "API s",
    "settled s",
    "announced",
    "withdrawn",
    "block p99 ms",
    "RSS before MiB",
    "RSS after MiB",
    "peak MiB",
    "receiver busy %",
];

/// What the receiver does during a burst.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Reader {
    /// Reads as fast as it can.
    Steady,
    /// Reads `--slow-rate` octets a second until every request is answered,
    /// and for `--slow-secs` at least.
    Slow,
    /// Stops reading, and sends nothing, for half the Hold Time. The session
    /// must hold.
    PauseShort,
    /// Stops reading for one and a half times the Hold Time, but sends its
    /// KEEPALIVEs. RFC 4271 §4.4 has those keep the session: it must hold.
    PausePastHold,
    /// Stops reading and sending for as long. RFC 4271 §6.5: ironbgpd must end
    /// the session, and the next one must bring the last state.
    SilentPastHold,
    /// Stops reading for longer than the Send Hold Time, sending KEEPALIVEs.
    /// RFC 9687 §4.3: ironbgpd must end the session. Takes ten minutes, and
    /// runs only for the largest burst, on one connection: a small one fits in
    /// the sockets' buffers, and is then sent.
    PausePastSendHold,
    /// Has just lost its session and is being sent the whole table.
    DuringLoad,
}

/// RFC 9687 §6: the greater of 8 minutes and twice the Hold Time. ironbgpd
/// acts within 9/8 of it (ADR-067).
fn send_hold(hold: Duration) -> Duration {
    (2 * hold).max(Duration::from_secs(480))
}

impl Reader {
    /// How it reads, for how long after the burst starts.
    /// `hold` is the Hold Time in force.
    fn pause(self, o: &Options, hold: Duration) -> Option<(Reading, Duration)> {
        let stopped = |keepalives| Reading::Stopped { keepalives };
        match self {
            Reader::Steady | Reader::DuringLoad => None,
            Reader::Slow => Some((Reading::Slow(o.slow_rate), Duration::from_secs(o.slow_secs))),
            Reader::PauseShort => Some((stopped(false), hold / 2)),
            Reader::PausePastHold => Some((stopped(true), hold * 3 / 2)),
            Reader::SilentPastHold => Some((stopped(false), hold * 3 / 2)),
            Reader::PausePastSendHold => Some((
                stopped(true),
                send_hold(hold) * 9 / 8 + Duration::from_secs(30),
            )),
        }
    }

    /// How ironbgpd must end the session during it, if it must: what its log
    /// line must say, and how long after the last message that it got
    /// (`SilentPastHold`) or that it could send (`PausePastSendHold`).
    fn end(self, hold: Duration) -> Option<End> {
        match self {
            // RFC 4271 §6.5: a NOTIFICATION with code 4.
            Reader::SilentPastHold => Some(End {
                says: &["reason=\"notification_sent\"", "error_code=4 "],
                after: hold,
                within: Duration::from_secs(5),
            }),
            // RFC 9687 §4.3.
            Reader::PausePastSendHold => Some(End {
                says: &["reason=\"send_hold_timer_expired\""],
                after: send_hold(hold),
                within: send_hold(hold) / 8 + Duration::from_secs(10),
            }),
            _ => None,
        }
    }

    fn name(self) -> String {
        self.to_possible_value()
            .map_or_else(String::new, |v| v.get_name().to_string())
    }
}

/// A session end that must come.
struct End {
    says: &'static [&'static str],
    after: Duration,
    within: Duration,
}

impl End {
    /// Judges the ends in ironbgpd's log since the pause began. The timer
    /// started no sooner than `from` and no later than `to`.
    fn judge(&self, ends: &[(Duration, String)], from: Duration, to: Duration) -> (bool, String) {
        let [(at, line)] = ends else {
            return (false, format!("{} session ends in its log", ends.len()));
        };
        let cause = self.says.iter().all(|s| line.contains(s));
        let (first, last) = (from + self.after, to + self.after + self.within);
        let secs = |t: Duration| t.as_secs_f64() - from.as_secs_f64();
        let detail = format!(
            "ended {:.1} s after the timer could start ({:.1} to {:.1} allowed): {}",
            secs(*at),
            secs(first),
            secs(last),
            line.split_once(" reason=").map_or(line.as_str(), |l| l.1)
        );
        (cause && (first..=last).contains(at), detail)
    }
}

/// Checks how ironbgpd ended the session since `since`, by its log. The timer
/// that had to end it started between the two times of `started`.
fn judge_end(
    rig: &mut Rig<'_>,
    end: &End,
    since: Instant,
    started: (Instant, Instant),
) -> Result<(), String> {
    let mut ends = rig.daemon.session_ends()?;
    ends.retain(|e| e.0 >= wall(since));
    let (pass, detail) = end.judge(&ends, wall(started.0), wall(started.1));
    rig.check("session-end", "burst", pass, detail);
    Ok(())
}

/// `t` as time since 1970.
fn wall(t: Instant) -> Duration {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is past 1970");
    now.saturating_sub(t.elapsed())
}

/// How several connections share a burst's prefixes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sharing {
    /// One connection sends it all.
    One,
    /// Each connection has a part of its own.
    Apart(u32),
    /// Every connection changes every prefix.
    Same(u32),
}

impl Sharing {
    fn connections(self) -> u32 {
        match self {
            Sharing::One => 1,
            Sharing::Apart(n) | Sharing::Same(n) => n,
        }
    }

    fn part(self, c: u32, size: u32) -> Range<u32> {
        match self {
            Sharing::One | Sharing::Same(_) => 0..size,
            Sharing::Apart(n) => {
                let at = |c: u32| {
                    let at = u64::from(size) * u64::from(c) / u64::from(n);
                    u32::try_from(at).expect("at most the size")
                };
                at(c)..at(c + 1)
            }
        }
    }

    fn name(self) -> String {
        match self {
            Sharing::One => "1 connection".into(),
            Sharing::Apart(n) => format!("{n} connections, own routes"),
            Sharing::Same(n) => format!("{n} connections, same routes"),
        }
    }
}

/// What a negative control does in the middle of a burst.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Interference {
    #[default]
    None,
    /// The receiver resets its session and the checks are not told.
    Reset,
    /// The receiver never reads again.
    Deaf,
    /// The daemon is killed.
    Kill,
    /// One route gets attributes the client does not have on record.
    WrongAttributes,
    /// The memory is judged while all of the burst's routes are held, and
    /// against its level before the base table was loaded: a control's few
    /// routes are no more than the allowance otherwise.
    BeforeAnyRoute,
}

/// One connection's share of a burst, request after request.
async fn train(
    mut c: ironbgp_client::IronbgpClient,
    how: Sending,
    part: Range<u32>,
    first_variant: u8,
) -> Vec<Request> {
    let half = part.start + (part.end - part.start) / 2;
    let v = |k| Some(first_variant + k);
    let mut out = Vec::new();
    for (range, want) in [
        (part.clone(), v(0)),
        (part.clone(), None),
        (part.clone(), v(1)),
        (part.clone(), None),
        (part.clone(), v(2)),
        (part.start..half, None),
    ] {
        out.extend(client::send(&mut c, how, Set::Burst, range, want).await);
    }
    out
}

/// Every burst size and way of sharing it, for one kind of reader, over a table
/// of `options.base` routes on a daemon of its own.
pub async fn reader(
    options: &Options,
    guard: &Guard,
    dir: &Path,
    reader: Reader,
    sabotage: Sabotage,
    interference: Interference,
) -> Vec<Case> {
    let mut cases = Vec::new();
    let mut setup = Case {
        name: format!("{}: base table", reader.name()),
        ..Case::default()
    };
    let rig = Rig::start(options, guard, dir, None, None, sabotage).await;
    let mut rig = match rig {
        Ok(rig) => rig,
        Err(e) => {
            setup.error = Some(e);
            return vec![setup];
        }
    };
    if reader == Reader::PausePastSendHold {
        // Logged as an error, and the point of this reader.
        rig.explained = Some("Send Hold Timer Expired");
    }
    let empty = rig.daemon.rss_mib().unwrap_or(f64::NAN);
    let run = base(&mut rig).await;
    finish(&mut rig, &mut setup, run).await;
    let go_on = setup.error.is_none();
    cases.push(setup);
    if !go_on {
        return cases;
    }
    let before = if interference == Interference::BeforeAnyRoute {
        empty
    } else {
        rig.daemon.rss_mib().unwrap_or(f64::NAN)
    };
    let mut sharings = vec![Sharing::One];
    if options.connections > 1 {
        sharings.push(Sharing::Apart(options.connections));
        sharings.push(Sharing::Same(options.connections));
    }
    let mut sizes = options.bursts.clone();
    if reader == Reader::PausePastSendHold {
        sharings.truncate(1);
        sizes = sizes.into_iter().max().into_iter().collect();
    }
    for &size in &sizes {
        for &sharing in &sharings {
            let mut case = Case {
                name: format!("{}: {size}, {}", reader.name(), sharing.name()),
                ..Case::default()
            };
            case.figures.insert("burst", f64::from(size));
            case.figures.insert("RSS before MiB", before);
            let burst = Burst {
                reader,
                size,
                sharing,
                interference,
                hold_back: sabotage.hold_back,
                before,
            };
            let run = burst.run(&mut rig, &mut case).await;
            finish(&mut rig, &mut case, run).await;
            println!(
                "  {}: {}",
                case.name,
                if case.passed() { "pass" } else { "FAIL" }
            );
            let go_on = case.passed();
            cases.push(case);
            if !go_on {
                // What the next one found would not be its own.
                return cases;
            }
        }
    }
    cases
}

async fn base(rig: &mut Rig<'_>) -> Result<(), String> {
    let o = rig.options;
    let t = Instant::now();
    rig.mark();
    rig.send(Set::Base, 0..o.base, Some(0)).await;
    rig.until_about(Some(o.base), t).await?;
    rig.stop_urgent().await;
    rig.settle("base table", t).await?;
    rig.start_urgent(None)?;
    rig.mark();
    let t = Instant::now();
    tokio::time::sleep(REST).await;
    rig.stop_urgent().await;
    rig.judge_latency("rest", (t, t + REST), Some(o.rest_limit_ms));
    Ok(())
}

struct Burst {
    reader: Reader,
    size: u32,
    sharing: Sharing,
    interference: Interference,
    hold_back: Option<Duration>,
    before: f64,
}

impl Burst {
    async fn run(&self, rig: &mut Rig<'_>, case: &mut Case) -> Result<(), String> {
        let o = rig.options;
        while rig.connections.len() < self.sharing.connections() as usize {
            rig.connections.push(crate::daemon::connect()?);
        }
        rig.start_urgent(self.hold_back)?;
        rig.mark();
        let sessions = rig.sessions_established();
        let counters = rig.receiver.state().counters;
        if self.reader == Reader::DuringLoad {
            rig.ends_allowed += 1;
            rig.receiver.reset();
            rig.established(sessions).await?;
        }
        let (hold, last_sent) = {
            let s = rig.receiver.state();
            (s.hold, s.last_sent)
        };
        let t0 = Instant::now();
        let pause = self.reader.pause(o, hold);
        if let Some((how, _)) = pause {
            rig.read(how);
        }
        // A stop ends by itself, however long the requests take: its length is
        // the point. A slow reader stays slow until they are answered.
        let stops = pause.filter(|(how, _)| matches!(how, Reading::Stopped { .. }));
        let resume = stops.map(|(_, span)| {
            let receiver = std::sync::Arc::clone(&rig.receiver);
            tokio::spawn(async move {
                tokio::time::sleep_until((t0 + span).into()).await;
                receiver.read(Reading::Full);
            })
        });
        let judged = pause.is_none().then_some(o.load_limit_ms);
        if self.interference == Interference::Deaf {
            rig.read(Reading::Stopped { keepalives: true });
        }

        self.send(rig).await?;
        let answered = Instant::now();
        case.figures.insert("API s", (answered - t0).as_secs_f64());
        if let Some(resume) = resume {
            resume.await.map_err(|e| format!("the pause: {e}"))?;
        } else if let Some((_, span)) = pause {
            tokio::time::sleep_until((t0 + span).into()).await;
            rig.read(Reading::Full);
        }
        if let Some(end) = self.reader.end(hold) {
            rig.ends_allowed += 1;
            rig.established(sessions).await?;
            // The Hold Timer started with the last KEEPALIVE before the pause.
            // The Send Hold Timer started with the last message the sockets
            // took: after the pause began, and before the requests were over.
            let started = match self.reader {
                Reader::SilentPastHold => (last_sent.unwrap_or(t0), t0),
                _ => (t0, answered),
            };
            judge_end(rig, &end, t0, started)?;
        }
        let from = Instant::now();
        // Half of the burst's routes stay, unless connections raced for them.
        let left = match self.sharing {
            Sharing::Same(_) => None,
            _ if self.interference == Interference::Deaf => None,
            _ => Some(o.base + self.size - self.size / 2),
        };
        let (full, end) = rig.until_about(left, t0).await?;
        case.figures
            .insert("receiver busy %", rig.receiver_load() * 100.0);
        rig.stop_urgent().await;
        let settled = rig.settle("burst", from).await?;

        // While the receiver isn't reading, how long a block takes is up to
        // the receiver: reported, not judged.
        let l = rig.judge_latency("burst", (t0, end), judged);
        let f = &mut case.figures;
        f.insert("block p99 ms", l.p99);
        if let Some(t) = settled.map(|t| full.unwrap_or(t)) {
            let took = t.saturating_duration_since(t0);
            f.insert("settled s", took.as_secs_f64());
        }
        let now = rig.receiver.state().counters;
        #[allow(clippy::cast_precision_loss)]
        {
            f.insert("announced", (now.announced - counters.announced) as f64);
            f.insert("withdrawn", (now.withdrawn - counters.withdrawn) as f64);
        }

        // Clean up: the base table is left, and the memory comes back.
        let keep = (self.interference == Interference::BeforeAnyRoute).then_some(1);
        rig.mark();
        let t = Instant::now();
        rig.send(Set::Burst, 0..self.size, keep).await;
        rig.settle("after", t).await?;
        let after = rig.judge_memory("after", self.before).await?;
        case.figures.insert("RSS after MiB", after);
        rig.judge_refusals("after").await
    }

    /// Sends the burst on its connections, and waits for every answer.
    async fn send(&self, rig: &mut Rig<'_>) -> Result<(), String> {
        let mut trains = tokio::task::JoinSet::new();
        let how = rig.sending();
        for c in 0..self.sharing.connections() {
            let part = self.sharing.part(c, self.size);
            let variant = 1 + 3 * u8::try_from(c).expect("at most 16 connections");
            let client = rig.connections[c as usize].clone();
            trains.spawn(train(client, how, part, variant));
        }
        self.interfere(rig).await;
        while let Some(sent) = trains.join_next().await {
            rig.record(sent.map_err(|e| format!("client task: {e}"))?);
        }
        if self.interference == Interference::WrongAttributes {
            // The last route of the burst, behind the record's back.
            let c = &mut rig.connections[0];
            let last = Set::Burst.prefix(rig.options.family, self.size - 1);
            client::change(c, last, Some(63), rig.options.settle()).await;
        }
        Ok(())
    }

    /// Acts once the receiver has seen the first of the burst.
    async fn interfere(&self, rig: &mut Rig<'_>) {
        if matches!(self.interference, Interference::Reset | Interference::Kill) {
            let changed = Instant::now();
            let deadline = changed + Duration::from_secs(10);
            rig.receiver
                .until(deadline, |s| s.changed.is_some_and(|t| t > changed))
                .await;
            match self.interference {
                Interference::Reset => rig.receiver.reset(),
                _ => Daemon::kill(&mut rig.daemon),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connections_split_a_burst_without_gap_or_overlap() {
        for (n, size) in [(1, 7), (4, 10), (4, 1_000_000), (3, 2)] {
            let mut next = 0;
            for c in 0..n {
                let part = Sharing::Apart(n).part(c, size);
                assert_eq!(part.start, next);
                next = part.end;
            }
            assert_eq!(next, size);
        }
        assert_eq!(Sharing::Same(4).part(3, 10), 0..10);
    }

    /// RFC 9687 §6: "the greater of: 8 minutes or 2 times the negotiated
    /// `HoldTime`".
    #[test]
    fn the_send_hold_time_is_the_rfc_s_default() {
        let s = Duration::from_secs;
        assert_eq!(send_hold(s(15)), s(480));
        assert_eq!(send_hold(s(240)), s(480));
        assert_eq!(send_hold(s(300)), s(600));
    }

    /// With a Hold Time of 15 s, and the last KEEPALIVE between 100 and 104 s:
    /// not before 115 s, and by 124 s.
    #[test]
    fn a_session_must_end_for_the_right_cause_at_the_right_time() {
        let ms = Duration::from_millis;
        let end = Reader::SilentPastHold.end(ms(15_000)).expect("it ends");
        let hold = "session down peer=192.0.2.1 reason=\"notification_sent\" error_code=4 ";
        let judge = |ends: &[(u64, &str)]| {
            let ends: Vec<_> = ends.iter().map(|(t, l)| (ms(*t), l.to_string())).collect();
            end.judge(&ends, ms(100_000), ms(104_000)).0
        };
        assert!(judge(&[(115_000, hold)]) && judge(&[(124_000, hold)]));
        assert!(!judge(&[(114_999, hold)]), "too early");
        assert!(!judge(&[(124_001, hold)]), "too late");
        let received = "session down peer=192.0.2.1 reason=\"notification\" error_code=4 ";
        assert!(!judge(&[(118_000, received)]), "another cause");
        assert!(!judge(&[]) && !judge(&[(118_000, hold), (119_000, hold)]));
    }
}
