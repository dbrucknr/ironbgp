//! A session with a `send_rate_limit` (ADR-123), through the daemon's state.
//!
//! The clock stands still but for what the tests advance it by: the waits the
//! pump asks for. So when an UPDATE goes is exact. Each route has attributes, and
//! so an UPDATE, of its own (see `urgent_tests`). What is expected is the ADR's
//! decisions: bulk at the limit, 20 ms of it at once, a quarter of it always.

use std::time::{Duration, Instant};

use super::Class;
use super::mutants::Mutant;
use super::outbound_queue::{hold_now, hold_trace};
use super::pump::Until;
use super::urgent_tests::{Net, PEER, Update, bulk, fails_under, names, routes, urgent};

/// Prefixes a second. 20 ms of it are 20 prefixes.
const RATE: u32 = 1_000;
const SAVED: usize = 20;

struct Timed {
    net: Net,
    _frozen: hold_trace::Frozen,
    start: Instant,
}

impl Timed {
    /// A queue with room for everything: only the limit holds anything back.
    fn new(table: &[(&str, u32)]) -> Self {
        Self::with_queue(10_000, table)
    }

    fn with_queue(slots: usize, table: &[(&str, u32)]) -> Self {
        let frozen = hold_trace::freeze();
        let start = hold_now();
        let net = Net::configured(
            slots,
            table,
            usize::MAX,
            &format!("send_rate_limit = {RATE}"),
        );
        Self {
            net,
            _frozen: frozen,
            start,
        }
    }

    /// What can be read with no time passing.
    fn read_now(&mut self) -> Vec<Update> {
        let mut read = Vec::new();
        for _ in 0..10_000 {
            if let Some(update) = self.net.take() {
                read.push(update);
                continue;
            }
            let (due, later): (Vec<_>, Vec<_>) = self
                .net
                .state
                .room
                .take()
                .into_iter()
                .partition(|r| matches!(r.until, Until::Room(_)));
            for request in later {
                self.net.state.room.push(request);
            }
            if due.is_empty() {
                return read;
            }
            for request in due {
                self.net.state.on_room(request.wake());
            }
        }
        panic!("busy: the pump keeps asking for a turn it cannot use");
    }

    /// Passes the time the pump asked to wait, and wakes it. Whether it had.
    fn wait(&mut self) -> bool {
        let requests = self.net.state.room.take();
        for request in &requests {
            if let Until::Limit(time) = request.until {
                assert!(!time.is_zero(), "a wait of no time is a busy loop");
                hold_trace::advance(time);
            }
        }
        for request in &requests {
            self.net.state.on_room(request.wake());
        }
        !requests.is_empty()
    }

    fn since(&self) -> Duration {
        hold_now() - self.start
    }

    /// Reads until nothing is owed: each UPDATE and when it came.
    fn read_all(&mut self) -> Vec<(Duration, Update)> {
        let mut read = Vec::new();
        for _ in 0..100_000 {
            let at = self.since();
            read.extend(self.read_now().into_iter().map(|u| (at, u)));
            if !self.wait() {
                assert!(!self.net.state.has_outbound_work(), "owed, with no wake-up");
                return read;
            }
        }
        panic!("never finished");
    }
}

fn table(n: u32) -> Vec<String> {
    names(n, bulk)
}

fn check_rate() {
    let table = table(2_000);
    let mut peer = Timed::new(&routes(&table, 1));
    let read: Vec<_> = peer
        .read_all()
        .into_iter()
        .filter(|(_, u)| !u.is_end_of_rib())
        .collect();
    assert_eq!(read.len(), 2_000, "each route once");
    // Over any interval: the limit's worth, 20 ms' worth, and one UPDATE.
    for from in (0..read.len()).step_by(7) {
        for to in (from..read.len()).step_by(13) {
            let time = read[to].0.saturating_sub(read[from].0);
            // In millionths of a prefix, without rounding.
            let most = time.as_nanos() * u128::from(RATE) / 1_000;
            let sent = to - from + 1;
            assert!(
                (sent - SAVED.min(sent)) as u128 * 1_000_000 <= most + 1_000_001,
                "{sent} UPDATEs in {time:?}"
            );
        }
    }
    let took = read.last().unwrap().0.as_secs_f64();
    assert!(
        (1.9..=2.0).contains(&took),
        "2,000 at 1,000 a second: {took} s"
    );
    assert_eq!(peer.net.end_of_ribs, 2);
    assert_eq!(peer.net.table.len(), 2_000);
}

#[test]
fn a_table_is_sent_at_the_limit() {
    check_rate();
}

fn check_idle() {
    let mut peer = Timed::new(&[]);
    peer.read_all();
    hold_trace::advance(Duration::from_secs(60));
    let changes = table(200);
    peer.net.originate(Class::Ordinary, &routes(&changes, 1));
    assert_eq!(peer.read_now().len(), SAVED);
}

/// A minute without anything to send does not let a batch go at once.
#[test]
fn an_idle_session_does_not_start_with_a_burst() {
    check_idle();
}

/// Bulk is held back and nothing is in the queue.
fn held_back() -> Timed {
    let table = table(500);
    let mut peer = Timed::new(&routes(&table, 1_000));
    peer.read_now();
    assert!(peer.read_now().is_empty());
    peer
}

/// Urgent routes and withdrawals go with no time passing, though bulk waits.
#[test]
fn urgent_changes_do_not_wait() {
    let mut peer = held_back();
    let blocks = names(50, urgent);
    peer.net.originate(Class::Urgent, &routes(&blocks, 1));
    let read = peer.read_now();
    assert_eq!(read.len(), 50);
    assert!(read.iter().all(|u| u.prefix().starts_with("198.18.")));
    peer.net.withdraw(Class::Urgent, &blocks[0]);
    assert_eq!(peer.read_now()[0].withdrawn, [blocks[0].clone()]);
}

fn check_single() {
    let mut peer = held_back();
    let prefix = urgent(1);
    let route = Net::route_v4(&prefix, 7);
    peer.net.state.originate_route(route);
    let read = peer.read_now();
    assert_eq!(read.len(), 1, "{read:?}");
    assert_eq!(read[0].announced, [(prefix.clone(), 7)]);
    peer.net
        .state
        .withdraw_originated_route(prefix.parse().unwrap());
    let read = peer.read_now();
    assert_eq!(read.len(), 1, "{read:?}");
    assert_eq!(read[0].withdrawn, [prefix]);
}

#[test]
fn a_single_change_does_not_wait() {
    check_single();
}

/// Prefixes sent urgent are bulk's loss, by up to three quarters.
fn check_share(urgent_each_ms: u32, expected: std::ops::RangeInclusive<usize>) {
    let table = table(3_000);
    let mut peer = Timed::new(&routes(&table, 10_000));
    peer.read_now();
    let from = peer.since();
    let (mut next, mut bulk_sent) = (0, 0);
    let mut ms = 0;
    while ms < 1_000 {
        let blocks = names(urgent_each_ms, |i| urgent(next + i));
        next += urgent_each_ms;
        peer.net.originate(Class::Urgent, &routes(&blocks, 1));
        for update in peer.read_now() {
            bulk_sent += usize::from(update.prefix().starts_with("100.64."));
        }
        hold_trace::advance(Duration::from_millis(1));
        ms += 1;
        // The wake-ups there are, with no more time passing.
        let requests = peer.net.state.room.take();
        for request in requests {
            peer.net.state.on_room(request.wake());
        }
    }
    assert_eq!(peer.since(), from + Duration::from_secs(1));
    assert!(expected.contains(&bulk_sent), "{bulk_sent} of bulk");
}

fn check_flood() {
    // 5,000 a second pass a limit of 1,000: bulk has 250.
    check_share(5, 245..=275);
}

#[test]
fn bulk_keeps_a_quarter_under_a_flood_of_urgent_changes() {
    check_flood();
}

/// The initial update ends, though urgent changes never pause.
fn check_end_of_rib_under_flood() {
    let table = table(100);
    let mut peer = Timed::new(&routes(&table, 10_000));
    for ms in 0..1_000 {
        let blocks = names(5, |i| urgent(ms * 5 + i));
        peer.net.originate(Class::Urgent, &routes(&blocks, 1));
        peer.read_now();
        hold_trace::advance(Duration::from_millis(1));
        for request in peer.net.state.room.take() {
            peer.net.state.on_room(request.wake());
        }
    }
    peer.read_now();
    assert_eq!(peer.net.end_of_ribs, 2);
}

#[test]
fn end_of_rib_arrives_under_a_flood_of_urgent_changes() {
    check_end_of_rib_under_flood();
}

/// End-of-RIB comes with the last prefix the peer is still owed, not a wait
/// later: also if the table goes on after it with prefixes that need no sending,
/// here because they went early as urgent.
fn check_end_of_rib() {
    // More than the first step of the walk visits, so that the end is still ahead.
    let table = table(2_000);
    let mut peer = Timed::new(&routes(&table, 1_000));
    peer.read_now();
    peer.net
        .originate(Class::Urgent, &routes(&table[1_990..], 50_000));
    assert_eq!(peer.read_now().len(), 10);
    let read = peer.read_all();
    let last = read.iter().rfind(|(_, u)| !u.is_end_of_rib()).unwrap();
    assert_eq!(last.1.prefix(), table[1_989]);
    let end = read.last().unwrap();
    assert!(end.1.is_end_of_rib());
    assert_eq!(end.0, last.0);
}

#[test]
fn end_of_rib_does_not_wait() {
    check_end_of_rib();
}

/// A prefix changed three times while it waits is sent once, as it then is, and
/// one withdrawn unsent is not sent at all.
#[test]
fn what_changes_while_held_back_is_sent_once() {
    let mut peer = Timed::new(&[]);
    peer.read_all();
    let changes = table(100);
    for med in [1_000, 2_000, 3_000] {
        peer.net.originate(Class::Ordinary, &routes(&changes, med));
    }
    peer.net.withdraw(Class::Ordinary, &changes[99]);
    let read = peer.read_all();
    let last = |name: &str| {
        read.iter()
            .filter(|(_, u)| u.prefix() == name)
            .collect::<Vec<_>>()
    };
    assert_eq!(last(&changes[98]).len(), 1);
    assert_eq!(last(&changes[98])[0].1.announced[0].1, 3_098);
    assert!(last(&changes[99]).is_empty());
    assert_eq!(peer.net.table.len(), 99);
}

/// A wait of a session that ended does nothing to the next, which has an
/// allowance, and waits, of its own.
#[test]
fn the_next_session_starts_anew() {
    let mut peer = held_back();
    let stale = peer.net.state.room.take();
    assert_eq!(stale.len(), 1);
    peer.net.reconnect(10_000);
    let sent = peer.read_now();
    assert_eq!(sent.iter().filter(|u| !u.is_end_of_rib()).count(), SAVED);
    for request in stale {
        peer.net.state.on_room(request.wake());
    }
    assert!(peer.read_now().is_empty(), "the old wake-up sent something");
    peer.read_all();
    assert_eq!(peer.net.table.len(), 500);
}

/// Without the setting nothing waits for a limit, and all goes at once.
#[test]
fn without_a_limit_nothing_waits() {
    let table = table(2_000);
    let _frozen = hold_trace::freeze();
    let mut net = Net::configured(10_000, &routes(&table, 1), usize::MAX, "");
    let mut read = 0;
    loop {
        while net.take().is_some() {
            read += 1;
        }
        let requests = net.state.room.take();
        if requests.is_empty() {
            break;
        }
        for request in requests {
            assert!(matches!(request.until, Until::Room(_)));
            net.state.on_room(request.wake());
        }
    }
    assert_eq!(read, 2_002, "2,000 routes and two End-of-RIBs");
    assert!(net.state.outbound[&PEER].limit.is_none());
}

/// Both families share one limit: 1,000 of each at 1,000 a second take 2 s.
#[test]
fn both_families_share_the_limit() {
    let table: Vec<_> = names(1_000, bulk)
        .into_iter()
        .chain(names(1_000, |i| format!("2001:db8:0:{i:x}::/64")))
        .collect();
    let mut peer = Timed::new(&routes(&table, 1));
    let read = peer.read_all();
    let took = read.last().unwrap().0.as_secs_f64();
    assert!((1.9..=2.0).contains(&took), "{took} s");
    assert_eq!(peer.net.table.len(), 2_000);
    assert_eq!(peer.net.end_of_ribs, 2);
}

/// An urgent withdrawal waits for the routes that took over from it (ADR-101).
/// They came in an ordinary batch and are at its end, and do not wait for the
/// limit any more than it does.
#[test]
fn what_an_urgent_change_waits_for_does_not_wait_for_the_limit() {
    let block = "203.0.113.0/24";
    let halves = ["203.0.113.0/25", "203.0.113.128/25"];
    let mut peer = Timed::new(&[(block, 9)]);
    peer.read_all();
    let batch = table(200);
    peer.net.originate(Class::Ordinary, &routes(&batch, 1_000));
    peer.net
        .originate(Class::Ordinary, &[(halves[0], 10), (halves[1], 11)]);
    peer.read_now();
    assert!(!peer.net.table.contains_key(halves[0]), "still held back");
    peer.net.withdraw(Class::Urgent, block);
    let sent: Vec<_> = peer.read_now();
    let sent: Vec<_> = sent.iter().map(Update::prefix).collect();
    assert_eq!(sent.len(), 3, "{sent:?}");
    assert_eq!(sent[2], block, "after what covers it");
}

/// The time each of these peers takes to read a table of 500 routes.
fn times(limits: &[Option<u32>]) -> Vec<Duration> {
    use ironbgp_types::PeerType;
    use std::collections::HashMap;
    use std::fmt::Write as _;
    use std::net::{IpAddr, Ipv4Addr};
    let _frozen = hold_trace::freeze();
    let start = hold_now();
    let id = |k: usize| Ipv4Addr::new(10, 0, 0, 2 + u8::try_from(k).unwrap());
    let (mut toml, mut senders, mut readers) = (String::new(), HashMap::new(), Vec::new());
    toml += "[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0.1\"\n";
    for (k, limit) in limits.iter().enumerate() {
        let _ = write!(
            toml,
            "[[peers]]\naddress = \"{}\"\nremote_as = 65001\nexport_default = \"accept\"\n",
            id(k)
        );
        if let Some(limit) = limit {
            let _ = writeln!(toml, "send_rate_limit = {limit}");
        }
        let (tx, rx) = tokio::sync::mpsc::channel(10_000);
        senders.insert(IpAddr::V4(id(k)), tx);
        readers.push(rx);
    }
    let cfg: crate::config::Config = toml::from_str(&toml).unwrap();
    let mut state = super::DaemonState::new(
        65001,
        Ipv4Addr::new(10, 0, 0, 1),
        None,
        None,
        None,
        &cfg.peers,
        senders,
        vec![],
    );
    let table = table(500);
    state.originate_routes(table.iter().map(|p| Net::route_v4(p, 1)).collect());
    // Each route has an UPDATE of its own.
    let own = table.iter().zip(1..);
    state.originate_routes(own.map(|(p, med)| Net::route_v4(p, med)).collect());
    for k in 0..limits.len() {
        let peer = IpAddr::V4(id(k));
        state.on_established(peer, id(k), PeerType::Internal, 65001, 90, &[], None);
    }
    let mut last = vec![Duration::ZERO; limits.len()];
    for _ in 0..100_000 {
        let at = hold_now() - start;
        for (last, reader) in last.iter_mut().zip(&mut readers) {
            while let Ok(message) = reader.try_recv() {
                if !Update::read(&message).is_end_of_rib() {
                    *last = at;
                }
            }
        }
        let requests = state.room.take();
        if requests.is_empty() {
            assert!(!state.has_outbound_work());
            return last;
        }
        // The first that is due; the others go on waiting for what is left.
        let wait = |r: &super::pump::RoomRequest| match r.until {
            Until::Limit(time) => time,
            Until::Room(_) => Duration::ZERO,
        };
        let first = requests.iter().map(wait).min().unwrap();
        hold_trace::advance(first);
        for mut request in requests {
            match &mut request.until {
                Until::Limit(time) if *time > first => {
                    *time -= first;
                    state.room.push(request);
                }
                _ => state.on_room(request.wake()),
            }
        }
    }
    panic!("never finished");
}

fn check_two_peers() {
    // 500 routes, 20 ms' worth of them at once: 480 ms, 980 ms, and no time.
    let times = times(&[Some(1_000), Some(500), None]);
    let expected = [480, 980, 0].map(Duration::from_millis);
    for (k, (took, expected)) in times.iter().zip(expected).enumerate() {
        assert!(
            took.abs_diff(expected) <= Duration::from_millis(3),
            "{k}: {times:?}"
        );
    }
}

#[test]
fn one_peers_limit_does_not_slow_another() {
    check_two_peers();
}

/// The real event loop, which has to sleep for the limit and wake: 300 routes at
/// 1,000 a second take 280 ms at least.
fn check_event_loop() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        use std::sync::{Arc, Mutex};
        let table = table(300);
        let started = Instant::now();
        let net = Net::configured(
            10_000,
            &routes(&table, 1),
            usize::MAX,
            &format!("send_rate_limit = {RATE}"),
        );
        let (state, mut reader) = net.into_parts();
        let (_events, event_rx) = tokio::sync::mpsc::channel(1);
        tokio::spawn(super::run_event_loop(
            event_rx,
            Arc::new(tokio::sync::RwLock::new(state)),
            Arc::new(Mutex::new(std::collections::HashMap::new())),
            None,
        ));
        let all = async {
            let mut read = 0;
            while read < 300 {
                let message = reader.recv().await.expect("the loop runs");
                read += usize::from(!Update::read(&message).is_end_of_rib());
            }
        };
        // The heartbeat alone, once a second, would bring 20 routes each time.
        tokio::time::timeout(Duration::from_secs(5), all)
            .await
            .expect("woken for the limit");
        assert!(started.elapsed() >= Duration::from_millis(279));
    });
}

#[test]
fn the_event_loop_wakes_for_the_limit() {
    check_event_loop();
}

/// The milliseconds the metric says `check` was held back.
fn held_back_ms(check: impl FnOnce()) -> Option<u64> {
    counted("ironbgpd_bgp_send_rate_limited_milliseconds_total", check)
}

/// What `check` added to the counter `name`, if it is there.
fn counted(name: &str, check: impl FnOnce()) -> Option<u64> {
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    metrics::with_local_recorder(&recorder, check);
    snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .find(|(key, ..)| key.key().name() == name)
        .map(|(.., value)| match value {
            DebugValue::Counter(ms) => ms,
            other => panic!("{other:?}"),
        })
}

fn check_held_back_time() {
    let mut took = Duration::ZERO;
    let held = held_back_ms(|| {
        let table = table(500);
        let mut peer = Timed::new(&routes(&table, 1));
        let read = peer.read_all();
        took = read.last().unwrap().0;
        // Nothing to send is not held back, nor is what goes at once after it.
        hold_trace::advance(Duration::from_secs(60));
        peer.net
            .originate(Class::Ordinary, &routes(&names(5, urgent), 1));
        assert_eq!(peer.read_now().len(), 5);
    });
    // The queue has room for all, so every moment of the load was the limit's.
    assert!(took > Duration::from_millis(400));
    assert_eq!(held.map(u128::from), Some(took.as_millis()));
}

#[test]
fn the_time_held_back_is_counted() {
    check_held_back_time();
}

/// What stops the pump is named as what it is, also when the last UPDATE that the
/// limit allows takes the last slot: a full queue is the peer's or the network's
/// doing, and more rate would not help.
#[test]
fn a_full_queue_is_not_the_limit() {
    const FULL: &str = "ironbgpd_bgp_outbound_queue_full_total";
    let table = table(500);
    let table = routes(&table, 1);
    // What the limit allows at once, and End-of-RIB for IPv6, which has no routes.
    let sent = SAVED + 1;
    let unread = |slots| {
        let mut peer = Timed::with_queue(slots, &table);
        let requests = peer.net.state.room.take();
        let queued = std::iter::from_fn(|| peer.net.take()).collect::<Vec<_>>();
        assert_eq!(queued.len(), sent);
        assert_eq!(
            queued.iter().filter(|u| !u.announced.is_empty()).count(),
            SAVED
        );
        requests
    };
    let mut until = Vec::new();
    assert_eq!(counted(FULL, || until = unread(sent)), Some(1));
    assert!(until.iter().any(|r| matches!(r.until, Until::Room(_))));
    // One slot more, and it is the limit.
    assert_eq!(counted(FULL, || until = unread(sent + 1)), None);
    assert!(matches!(&until[..], [r] if matches!(r.until, Until::Limit(_))));
}

/// The series is there from the session's start, and only with a limit.
#[test]
fn only_a_limited_peer_has_the_series() {
    assert_eq!(held_back_ms(|| drop(Timed::new(&[]))), Some(0));
    assert_eq!(
        held_back_ms(|| drop(Net::configured(10, &[], usize::MAX, ""))),
        None
    );
}

/// 2,001 prefixes at 1,000 a second take more than two seconds.
#[test]
fn an_initial_update_logs_the_least_time_it_takes() {
    const MESSAGE: &str = "initial update starts under a send_rate_limit";
    let (logged, _guard) = crate::log_capture::capture_all();
    let table = table(2_001);
    let _limited = Timed::new(&routes(&table, 1));
    // One line: the IPv6 table is empty.
    let line = logged.one(MESSAGE);
    let peer = PEER.to_string();
    for (field, value) in [
        ("peer", peer.as_str()),
        ("afi", "ipv4"),
        ("prefixes", "2001"),
        ("send_rate_limit", "1000"),
        ("least_seconds", "3"),
    ] {
        assert_eq!(line.field(field), Some(value), "{field}");
    }
    drop(Net::configured(10, &routes(&table, 1), usize::MAX, ""));
    assert_eq!(logged.with_message(MESSAGE).len(), 1, "without a limit");
}

#[test]
fn controls() {
    for (mutant, check) in [
        (Mutant::SingleWaitsForLimit, check_single as fn()),
        (Mutant::PassedNotCounted, check_flood),
        (Mutant::PassedTakesAll, check_flood),
        (Mutant::PassedTakesAll, check_end_of_rib_under_flood),
        (Mutant::UnusedRateSaved, check_idle),
        (Mutant::LimitWakeLost, check_rate),
        (Mutant::WalkWaitsForLimit, check_end_of_rib),
        (Mutant::IdleCountedAsHeld, check_held_back_time),
        (Mutant::AllowanceShared, check_two_peers),
        (Mutant::LimitWakeLost, check_event_loop),
    ] {
        assert!(fails_under(mutant, check), "{mutant:?}");
    }
}
