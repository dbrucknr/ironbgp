//! The controller: drives ironbgpd through its gRPC API, as a controller
//! does, and writes the ledger, the judge's only source of what was asked.
//!
//! Every request is written to the ledger, with the host time, before the RPC
//! that carries it is sent. A fault injector here (`Mutant`) makes the driver
//! send something other than what it recorded, so the judge's verdicts can be
//! shown to fail; it is never on unless asked for.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use ironbgp_client::types::{
    DaemonInstanceId, EndOfRibStatus, ExpectedScope, ExportDelivery, ExportReadback,
    LargeCommunity, NextHopRequirement, OriginateRouteParams,
};
use ironbgp_client::{DaemonClient, IronbgpClient};
use serde::Serialize;

use super::model::{Attrs, Entry, Family, Net, Origin, ROUTER_V4, SPEAKER_V4, What, community};
use crate::exec::now;

/// A deliberate defect for a negative control. The driver records what the
/// scenario asked for, then sends something else; the judge, which reads
/// only the record and the router, must fail on the named verdict.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mutant {
    /// Every announcement of every Nth prefix (per family) is recorded and
    /// never sent: `judge.rib.set.<family>`.
    Drop(u64),
    /// Every announcement of every Nth prefix (per family) is sent with an
    /// extra community, 64496:13: `judge.rib.attrs.<family>`.
    Community(u64),
    /// Every request for every Nth prefix (per family) is sent the latency
    /// limit plus 5 s after its recorded time: `judge.latency.wire.<family>`.
    Delay(u64),
    /// Not the driver's: the ironbgpd image built with `lab-mutants`, run
    /// with `IRONBGP_LAB_MUTANT=duplicate-updates:N`, sends every Nth UPDATE
    /// twice: `judge.churn.<family>`. The driver sends what it records.
    DuplicateUpdates(u64),
    /// Not the driver's either: the `lab-mutants` ironbgpd, run with
    /// `IRONBGP_LAB_MUTANT=drop-withdrawals:K`, sends a KEEPALIVE in place
    /// of each of its first K withdrawal-only UPDATEs. Run under `flap`,
    /// whose first withdrawals come more than the withdrawal limit before
    /// the reset that hides them from every end state:
    /// `judge.latency.wire.<family>`.
    DropWithdrawals(u64),
    /// Not the driver's: once the scenario is done, the lab shuts the
    /// session down at the router (`neighbor shutdown`, so it stays down)
    /// without the scenario declaring a reset. Under `policy-reject` the
    /// expected table is empty, so every end state still matches; only the
    /// close of the last session shows it: `judge.sessions` (one per run,
    /// not per family). `lost-session:1`.
    LostSession(u64),
    /// Not the driver's: the partition scenarios record their cut but leave
    /// the link up, so routes keep crossing it: `judge.partition`.
    /// `partition-noop:1`.
    PartitionNoop(u64),
    /// Not the driver's: `partition-short` cuts the link for longer than
    /// the hold time, so the session it expects to survive is lost:
    /// `judge.sessions`. `partition-overrun:1`.
    PartitionOverrun(u64),
    /// `--graceful-restart`: the speaker configured with `restarting =
    /// true`, which forces the Restart State bit on a first start, which
    /// RFC 4724 §4.2 forbids: `judge.gr.open`. `gr-force-r:1`.
    GrForceR(u64),
    /// `--graceful-restart`: the speaker without `forwarding_state_after_crash`,
    /// so its first OPEN after a crash has F = 0 although `CompleteReplay`
    /// came first: `judge.gr.open`. Under `speaker-outage`.
    /// `gr-no-crash-f:1`.
    GrNoCrashF(u64),
    /// `--graceful-restart`: the speaker stops with `shutdown_mode =
    /// "withdraw"` (and so without `forwarding_state_after_crash`, which
    /// needs `retain`): a SIGTERM ends the session so that the router drops
    /// the routes it must have kept. Under `restart`:
    /// `judge.gr.retained`. `gr-withdraw-stop:1`.
    GrWithdrawStop(u64),
    /// `--graceful-restart`: the controller never calls `CompleteReplay`
    /// after a restart, so no End-of-RIB is sent (ADR-062) and the routes
    /// withdrawn in the outage stay stale at the router. Under
    /// `speaker-outage`: `judge.gr.eor`. `no-complete-replay:1`.
    NoCompleteReplay(u64),
    /// `--graceful-restart`, under `withdraw-stop`: the speaker stops with
    /// `shutdown_mode = "retain"` where the scenario has `withdraw`, so the
    /// router keeps, stale, the routes it must remove at the stop:
    /// `judge.gr.retained`. `gr-retain-stop:1`.
    GrRetainStop(u64),
    /// `--graceful-restart`, under `retain-no-f`: the speaker with
    /// `forwarding_state_after_crash = "replay"` where the scenario has it
    /// off, so its first OPEN after a restart sets the Forwarding State bit
    /// that, by the scenario's configuration, it may not (RFC 4724 §4.1):
    /// `judge.gr.open`. `gr-unexpected-f:1`.
    GrUnexpectedF(u64),
    /// Not the driver's: `host-loss` creates the speaker's new container
    /// with a new, empty state directory, as if the restart marker were
    /// kept on storage that does not outlive the host. The new process
    /// cannot tell it restarted, so its first OPEN has R = 0 where RFC 4724
    /// §4.1 requires R = 1: `judge.gr.open`. `host-loss-fresh-state:1`.
    HostLossFreshState(u64),
    /// Not the driver's: `host-loss` destroys the speaker's container
    /// without silencing its side of the link first, so the dying process's
    /// FIN or RST reaches the router: a process kill, not a host loss:
    /// `judge.host_loss`. `host-loss-noisy:1`.
    HostLossNoisy(u64),
    /// Not the driver's: the `lab-mutants` ironbgpd, run with
    /// `IRONBGP_LAB_MUTANT=stop-restarts:K`, once its session has been
    /// Established, arms K more automatic restarts and no later one
    /// (ADR-023's `IdleHoldTimer`): the retry of #164 gone. Under
    /// `corrected-peer`, `stop-restarts:3`: three refused attempts while
    /// the router is wrong (enough for `judge.corrected_peer.refused`), then
    /// none, so nothing dials the corrected router:
    /// `judge.corrected_peer.recovered`.
    StopRestarts(u64),
    /// Every withdrawal of every Nth prefix (per family) is recorded and
    /// never sent, so the router ends with routes nobody wants:
    /// `judge.rib.set.<family>`. `keep:N`.
    Keep(u64),
    /// Not the driver's: the final read of vJunos-router's tables comes back
    /// short (`junos::shorten`): `short-read:1` cut in half, `short-read:2`
    /// well-formed JSON with a route taken out. The read must not count as
    /// the router's table: `harness.router_read`.
    ShortRead(u64),
    /// Not the driver's: the router in a limit scenario has no limit
    /// (`router-limit:1`), or ends the session at it whatever the scenario
    /// asks for (`router-limit:2`): `judge.limit.router`.
    RouterLimit(u64),
    /// Not the driver's: `limit-own` with ironbgpd's own limits left out of
    /// its configuration: `judge.limit.own`. `no-own-limit:1`.
    NoOwnLimit(u64),
    /// The controller never goes back below the router's limit, though it
    /// means to: `judge.limit.recovery`. `limit-no-withdraw:1`.
    LimitNoWithdraw(u64),
}

/// The answer to a call that may pass ironbgpd's limit on originated routes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Try {
    Accepted,
    /// The status code, and the IPv4 limit in the refusal's
    /// `OriginationLimitExceeded` detail, if it had one.
    Refused {
        code: String,
        limit: Option<u64>,
    },
}

impl Mutant {
    /// Parses `drop:N`, `community:N`, `delay:N`, `duplicate-updates:N`,
    /// `drop-withdrawals:K`.
    ///
    /// # Errors
    ///
    /// When the text is none of those or N is 0.
    pub fn parse(s: &str) -> Result<Self, String> {
        let (k, n) = s
            .split_once(':')
            .ok_or_else(|| format!("mutant {s:?}: want KIND:N"))?;
        let n: u64 = n.parse().map_err(|_| format!("mutant {s:?}: N"))?;
        if n == 0 {
            return Err(format!("mutant {s:?}: N must be at least 1"));
        }
        Ok(match k {
            "drop" => Mutant::Drop(n),
            "community" => Mutant::Community(n),
            "delay" => Mutant::Delay(n),
            "duplicate-updates" => Mutant::DuplicateUpdates(n),
            "drop-withdrawals" => Mutant::DropWithdrawals(n),
            "lost-session" => Mutant::LostSession(n),
            "partition-noop" => Mutant::PartitionNoop(n),
            "partition-overrun" => Mutant::PartitionOverrun(n),
            "gr-force-r" => Mutant::GrForceR(n),
            "gr-no-crash-f" => Mutant::GrNoCrashF(n),
            "gr-withdraw-stop" => Mutant::GrWithdrawStop(n),
            "no-complete-replay" => Mutant::NoCompleteReplay(n),
            "gr-retain-stop" => Mutant::GrRetainStop(n),
            "gr-unexpected-f" => Mutant::GrUnexpectedF(n),
            "host-loss-fresh-state" => Mutant::HostLossFreshState(n),
            "host-loss-noisy" => Mutant::HostLossNoisy(n),
            "stop-restarts" => Mutant::StopRestarts(n),
            "keep" => Mutant::Keep(n),
            "short-read" if n <= 2 => Mutant::ShortRead(n),
            "router-limit" if n <= 2 => Mutant::RouterLimit(n),
            "no-own-limit" => Mutant::NoOwnLimit(n),
            "limit-no-withdraw" => Mutant::LimitNoWithdraw(n),
            _ => return Err(format!("mutant {s:?}: unknown kind")),
        })
    }

    /// The verdict this mutant must fail, without the family.
    #[must_use]
    pub fn must_fail(self) -> &'static str {
        match self {
            Mutant::Drop(_) | Mutant::Keep(_) => "judge.rib.set",
            Mutant::ShortRead(_) => super::run::id::ROUTER_READ,
            Mutant::Community(_) => "judge.rib.attrs",
            Mutant::Delay(_) | Mutant::DropWithdrawals(_) => "judge.latency.wire",
            Mutant::DuplicateUpdates(_) => "judge.churn",
            Mutant::LostSession(_) | Mutant::PartitionOverrun(_) => "judge.sessions",
            Mutant::PartitionNoop(_) => "judge.partition",
            Mutant::GrForceR(_)
            | Mutant::GrNoCrashF(_)
            | Mutant::GrUnexpectedF(_)
            | Mutant::HostLossFreshState(_) => "judge.gr.open",
            Mutant::HostLossNoisy(_) => "judge.host_loss",
            Mutant::StopRestarts(_) => super::corrected::RECOVERED,
            Mutant::GrWithdrawStop(_) | Mutant::GrRetainStop(_) => "judge.gr.retained",
            Mutant::NoCompleteReplay(_) => "judge.gr.eor",
            Mutant::RouterLimit(_) => super::limit::ROUTER,
            Mutant::NoOwnLimit(_) => super::limit::OWN,
            Mutant::LimitNoWithdraw(_) => super::limit::RECOVERY,
        }
    }

    /// Whether `must_fail` is judged per family (`.ipv4`, `.ipv6`).
    #[must_use]
    pub fn per_family(self) -> bool {
        !matches!(
            self,
            Mutant::LostSession(_)
                | Mutant::PartitionNoop(_)
                | Mutant::PartitionOverrun(_)
                | Mutant::GrForceR(_)
                | Mutant::GrNoCrashF(_)
                | Mutant::GrUnexpectedF(_)
                | Mutant::HostLossFreshState(_)
                | Mutant::HostLossNoisy(_)
                | Mutant::StopRestarts(_)
                | Mutant::ShortRead(_)
                | Mutant::RouterLimit(_)
                | Mutant::NoOwnLimit(_)
                | Mutant::LimitNoWithdraw(_)
        )
    }

    /// Settings this mutant changes in the speaker's `--graceful-restart`
    /// configuration: `(key, value)`, replacing the key's line or added.
    #[must_use]
    pub fn speaker_settings(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Mutant::GrForceR(_) => &[("restarting", "true")],
            Mutant::GrNoCrashF(_) => &[("forwarding_state_after_crash", "false")],
            Mutant::GrUnexpectedF(_) => &[("forwarding_state_after_crash", "\"replay\"")],
            Mutant::GrRetainStop(_) => &[("shutdown_mode", "\"retain\"")],
            Mutant::GrWithdrawStop(_) => &[
                ("shutdown_mode", "\"withdraw\""),
                ("forwarding_state_after_crash", "false"),
            ],
            _ => &[],
        }
    }

    /// The daemon's `IRONBGP_LAB_MUTANT` value, for a mutant that lives in
    /// ironbgpd (and needs the `lab-mutants` image); `None` for the driver's.
    #[must_use]
    pub fn daemon_spec(self) -> Option<String> {
        match self {
            Mutant::DuplicateUpdates(n) => Some(format!("duplicate-updates:{n}")),
            Mutant::DropWithdrawals(k) => Some(format!("drop-withdrawals:{k}")),
            Mutant::StopRestarts(k) => Some(format!("stop-restarts:{k}")),
            _ => None,
        }
    }
}

/// One requested change.
#[derive(Clone, Debug)]
pub enum Req {
    Announce(Net, Attrs),
    Withdraw(Net),
}

impl Req {
    #[must_use]
    pub fn prefix(&self) -> Net {
        match self {
            Req::Announce(p, _) | Req::Withdraw(p) => *p,
        }
    }
}

/// One RPC, for the evidence.
#[derive(Debug, Serialize)]
pub struct Rpc {
    pub phase: String,
    pub op: &'static str,
    pub routes: usize,
    pub t: f64,
    pub seconds: f64,
    pub error: Option<String>,
}

pub struct Driver {
    url: String,
    client: IronbgpClient,
    ledger: std::io::BufWriter<std::fs::File>,
    pub entries: Vec<Entry>,
    pub rpcs: Vec<Rpc>,
    mutant: Option<Mutant>,
    counters: HashMap<Family, u64>,
    /// Each prefix's place, per family, in order of first request.
    ordinals: HashMap<Net, u64>,
    /// Delayed requests: (send at, seq, request).
    late: Vec<(f64, u64, Req)>,
    /// The seq of the last request sent for each prefix.
    sent: HashMap<Net, u64>,
    /// Routes per RPC.
    pub batch: usize,
    pub latency_limit: f64,
    /// What the controller currently wants announced: replayed after a
    /// daemon restart.
    pub wanted: BTreeMap<Net, Attrs>,
    /// Every request the driver changed or dropped, for the evidence.
    pub mutated: Vec<String>,
    /// Each `CompleteReplay` that answered: when it was called (host time),
    /// and the outcome. The Graceful Restart verdicts read it (ADR-062:
    /// End-of-RIB waits for it).
    pub replays: Vec<(f64, String)>,
}

const RPC_TIMEOUT: Duration = Duration::from_secs(120);

/// The most prefixes one `GetExportStatus` takes.
const STATUS_PAGE: usize = 1024;

/// What one `GetExportStatus` answer says about the table's way out.
#[derive(Debug, PartialEq, Eq)]
enum Sending {
    Done,
    /// This page is all handed over; ask for the next at once.
    NextPage,
    /// Something is still owed: ask again later.
    Waiting(String),
}

/// Whether ironbgpd has handed one session the whole table, from
/// `GetExportStatus` answers: every prefix of it owed nothing, End-of-RIB
/// sent in both families, and the session's queue empty.
///
/// The prefixes are read, all of them, because the scope alone does not
/// show what is owed. End-of-RIB belongs to the session's first table: the
/// judge's first session is Established before `bulk` asks for anything, so
/// it is `Sent` from the start. And `session_queue_depth` counts only what
/// was handed over, not what waits for MRAI, coalescing or room.
struct TableSent {
    prefixes: Vec<String>,
    /// The first prefix not yet seen handed over.
    next: usize,
    session: Option<(DaemonInstanceId, u64)>,
    /// The `no-complete-replay` mutant: End-of-RIB never goes, so waiting
    /// only for `CompleteReplay` is as far as the session gets.
    no_complete_replay: bool,
}

impl TableSent {
    fn new(prefixes: Vec<String>, no_complete_replay: bool) -> Self {
        Self {
            prefixes,
            next: 0,
            session: None,
            no_complete_replay,
        }
    }

    /// The prefixes to ask for: never none, which the call refuses.
    fn page(&self) -> Vec<String> {
        let from = self.next.min(self.prefixes.len().saturating_sub(1));
        let page: Vec<String> = self.prefixes[from..]
            .iter()
            .take(STATUS_PAGE)
            .cloned()
            .collect();
        if page.is_empty() {
            return vec!["192.0.2.0/24".to_owned()];
        }
        page
    }

    /// Takes the answer for the last [`Self::page`].
    fn observe(&mut self, r: &ExportReadback) -> Sending {
        let s = &r.scope;
        if !s.established {
            return Sending::Waiting("no Established session".into());
        }
        let session = (s.daemon_instance_id.clone(), s.session_generation);
        if self.session.as_ref().is_some_and(|x| *x != session) {
            // What the last session was handed says nothing about this one.
            self.next = 0;
            self.session = Some(session);
            return Sending::Waiting("a new session".into());
        }
        self.session = Some(session);
        let mut owed = r.statuses.iter().filter(|x| {
            !matches!(
                x.delivery,
                ExportDelivery::Sent | ExportDelivery::NotAdvertised
            )
        });
        if let Some(first) = owed.next() {
            return Sending::Waiting(format!(
                "{} of {} prefixes asked about still owed, e.g. {} {:?}",
                1 + owed.count(),
                r.statuses.len(),
                first.prefix,
                first.delivery
            ));
        }
        self.next = (self.next + r.statuses.len()).min(self.prefixes.len());
        if self.next < self.prefixes.len() {
            return Sending::NextPage;
        }
        let done = |e: EndOfRibStatus| {
            e == EndOfRibStatus::Sent
                || (e == EndOfRibStatus::AwaitingReplay && self.no_complete_replay)
        };
        if s.session_queue_depth == 0 && done(s.ipv4.end_of_rib) && done(s.ipv6.end_of_rib) {
            return Sending::Done;
        }
        Sending::Waiting(format!(
            "End-of-RIB {:?}/{:?}, {} UPDATEs queued",
            s.ipv4.end_of_rib, s.ipv6.end_of_rib, s.session_queue_depth
        ))
    }
}

async fn rpc<T, E: std::fmt::Display>(
    f: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, String> {
    match tokio::time::timeout(RPC_TIMEOUT, f).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!("no answer within {}s", RPC_TIMEOUT.as_secs())),
    }
}

fn params(p: &Net, a: &Attrs) -> OriginateRouteParams {
    OriginateRouteParams {
        prefix: p.to_string(),
        // IPv4: the speaker's own address; IPv6: "" (the speaker's
        // local_ipv6). Both are what an eBGP peer is sent anyway (RFC 4271
        // §5.1.3), so the expected next hop does not depend on export rules.
        next_hop: match p.family() {
            Family::Ipv4 => SPEAKER_V4.to_string(),
            Family::Ipv6 => String::new(),
        },
        origin: match a.origin {
            Origin::Igp => ironbgp_client::types::Origin::Igp,
            Origin::Egp => ironbgp_client::types::Origin::Egp,
            Origin::Incomplete => ironbgp_client::types::Origin::Incomplete,
        },
        communities: a.communities.clone(),
        large_communities: a
            .large
            .iter()
            .map(|l| LargeCommunity {
                global_admin: l[0],
                local_data1: l[1],
                local_data2: l[2],
            })
            .collect(),
        extended_communities: Vec::new(),
        local_pref: a.local_pref,
        med: a.med,
        next_hop_requirement: NextHopRequirement::default(),
    }
}

/// When the driver drops a call it is watching: once the route the daemon
/// lists first has changed from `Moved`'s (a cut mid-batch), or once it
/// holds exactly `At` routes (a cut after the whole batch is applied and
/// before the answer is read).
///
/// `Moved` reads a page of one route, not the whole table: listing 25,000
/// routes took longer than the daemon took to apply a whole batch of that
/// size, so the cut never landed mid-batch (2026-12-15). It needs a batch
/// that changes the first listed route early on: an announcement into an
/// empty table, or a withdrawal of the whole table in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CutAt {
    Moved(Option<String>),
    At(usize),
}

/// The prefix the daemon lists first, if any.
async fn first_listed(c: &mut IronbgpClient) -> Result<Option<String>, String> {
    let one = std::num::NonZeroU32::new(1).expect("1 is not 0");
    Ok(rpc(c.originated_routes_page(one, None))
        .await?
        .routes
        .first()
        .map(|r| r.prefix.to_string()))
}

/// What a disconnect mid-batch did: whether the call finished anyway, and
/// the daemon's originated count before the batch and after the disconnect.
#[derive(Debug, Clone, Copy)]
pub struct Cut {
    pub finished: bool,
    pub before: usize,
    pub held: usize,
    pub batch: usize,
}

impl Cut {
    /// The daemon held part of the batch, not none of it and not all of it:
    /// the cut landed mid-batch. `announce` for a batch of new routes, else
    /// a batch of withdrawals of held ones.
    #[must_use]
    pub fn partial(&self, announce: bool) -> bool {
        let done = if announce {
            self.held.checked_sub(self.before)
        } else {
            self.before.checked_sub(self.held)
        };
        !self.finished && done.is_some_and(|d| d > 0 && d < self.batch)
    }

    /// The daemon held the whole batch when the call was dropped, and the
    /// controller had not read the answer: a call that finished first was
    /// never cut, and tests nothing.
    #[must_use]
    pub fn whole(&self, announce: bool) -> bool {
        let done = if announce {
            self.held.checked_sub(self.before)
        } else {
            self.before.checked_sub(self.held)
        };
        !self.finished && done == Some(self.batch)
    }
}

/// How late `SlowAnswers` passes the daemon's bytes on: longer than the
/// watcher takes to see the whole batch held (one listing of the table).
const ANSWER_DELAY: Duration = Duration::from_secs(1);

/// A TCP proxy to the API that hands the daemon's bytes to the client
/// `ANSWER_DELAY` late, and the client's to the daemon at once. A call
/// through it is applied as usual, but its answer is still in the proxy
/// when the watcher, on a direct connection, sees the batch held; dropping
/// the proxy then closes both connections and loses the answer, which is
/// the cut after the batch and before the answer that a controller can
/// meet. Without it the answer wins that race every time.
struct SlowAnswers {
    addr: std::net::SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for SlowAnswers {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl SlowAnswers {
    async fn start(upstream: String, delay: Duration) -> Result<Self, String> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| e.to_string())?;
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        let task = tokio::spawn(async move {
            // Dropped, and with it every connection, when the task is aborted.
            let mut conns = tokio::task::JoinSet::new();
            while let Ok((client, _)) = listener.accept().await {
                let upstream = upstream.clone();
                conns.spawn(async move {
                    let Ok(daemon) = tokio::net::TcpStream::connect(upstream).await else {
                        return;
                    };
                    let (mut cr, mut cw) = client.into_split();
                    let (mut dr, mut dw) = daemon.into_split();
                    let (tx, mut rx) =
                        tokio::sync::mpsc::unbounded_channel::<(tokio::time::Instant, Vec<u8>)>();
                    let up = async move {
                        let _ = tokio::io::copy(&mut cr, &mut dw).await;
                    };
                    let read = async move {
                        let mut b = vec![0; 65_536];
                        while let Ok(n) = dr.read(&mut b).await {
                            if n == 0
                                || tx
                                    .send((tokio::time::Instant::now() + delay, b[..n].to_vec()))
                                    .is_err()
                            {
                                return;
                            }
                        }
                    };
                    let down = async move {
                        while let Some((due, bytes)) = rx.recv().await {
                            tokio::time::sleep_until(due).await;
                            if cw.write_all(&bytes).await.is_err() {
                                return;
                            }
                        }
                    };
                    tokio::join!(up, read, down);
                });
            }
        });
        Ok(Self { addr, task })
    }
}

impl Driver {
    /// # Errors
    ///
    /// When the ledger cannot be created or the URL is not valid.
    pub fn new(
        url: &str,
        ledger: &Path,
        mutant: Option<Mutant>,
        latency_limit: f64,
    ) -> Result<Self, String> {
        let file =
            std::fs::File::create(ledger).map_err(|e| format!("{}: {e}", ledger.display()))?;
        Ok(Self {
            url: url.to_owned(),
            client: IronbgpClient::connect(url).map_err(|e| e.to_string())?,
            ledger: std::io::BufWriter::new(file),
            entries: Vec::new(),
            rpcs: Vec::new(),
            mutant: mutant.filter(|m| m.daemon_spec().is_none()),
            counters: HashMap::new(),
            ordinals: HashMap::new(),
            late: Vec::new(),
            sent: HashMap::new(),
            batch: 2000,
            latency_limit,
            wanted: BTreeMap::new(),
            mutated: Vec::new(),
            replays: Vec::new(),
        })
    }

    fn record(&mut self, t: f64, phase: &str, what: What) -> Result<u64, String> {
        let seq = self.entries.len() as u64;
        let e = Entry {
            seq,
            t,
            phase: phase.to_owned(),
            what,
        };
        let line = serde_json::to_string(&e).map_err(|e| e.to_string())?;
        writeln!(self.ledger, "{line}").map_err(|e| format!("ledger: {e}"))?;
        self.entries.push(e);
        Ok(seq)
    }

    /// Records the answer to an RPC that carried the entries `seqs`
    /// (`What::Answered`), at the current time.
    fn answered(&mut self, phase: &str, seqs: &[u64], ok: bool) -> Result<(), String> {
        if seqs.is_empty() {
            return Ok(());
        }
        let mut ranges: Vec<[u64; 2]> = Vec::new();
        for &s in seqs {
            match ranges.last_mut() {
                Some(r) if r[1] + 1 == s => r[1] = s,
                _ => ranges.push([s, s]),
            }
        }
        self.record(now(), phase, What::Answered { seqs: ranges, ok })?;
        self.flush()
    }

    /// Flushes the ledger to disk.
    ///
    /// # Errors
    ///
    /// When the write fails.
    pub fn flush(&mut self) -> Result<(), String> {
        self.ledger.flush().map_err(|e| format!("ledger: {e}"))
    }

    /// Records a note: something the scenario did that the evidence should
    /// explain.
    ///
    /// # Errors
    ///
    /// When the ledger cannot be written.
    pub fn note(&mut self, phase: &str, text: &str) -> Result<(), String> {
        self.record(
            now(),
            phase,
            What::Note {
                text: text.to_owned(),
            },
        )?;
        self.flush()
    }

    /// Records something the lab did that the judge reads (a link cut or
    /// restore), at the current time.
    ///
    /// # Errors
    ///
    /// When the ledger cannot be written.
    pub fn mark(&mut self, phase: &str, what: What) -> Result<(), String> {
        self.record(now(), phase, what)?;
        self.flush()
    }

    /// Tells the daemon process now answering that its replay is complete
    /// (`CompleteReplay`, ADR-019, ADR-062), as a controller does after it
    /// has sent its whole desired set to a new `daemon_instance_id`.
    /// Records the outcome in the ledger and in `replays`.
    ///
    /// # Errors
    ///
    /// When the instance cannot be read or the call fails.
    pub async fn complete_replay(&mut self, phase: &str) -> Result<String, String> {
        let page = rpc(self
            .client
            .originated_routes_page(std::num::NonZeroU32::MIN, None))
        .await?;
        let iid = page
            .daemon_instance_id
            .ok_or("the daemon gives no daemon_instance_id")?;
        // The time the call is made: a release it causes can come before
        // its answer does (the daemon starts its sessions at once), never
        // before the call.
        let t = now();
        let outcome = rpc(self.client.complete_replay(&iid)).await?;
        let text = format!("{outcome:?}");
        self.replays.push((t, text.clone()));
        // The call time goes into the ledger too, for `ironbgp-lab rejudge`
        // (the note's own time is the answer's).
        self.note(
            phase,
            &format!("CompleteReplay({iid}) called at {t:.6}: {text}"),
        )?;
        Ok(text)
    }

    /// A fresh connection to the API: the old one is dropped.
    ///
    /// # Errors
    ///
    /// When the URL is invalid.
    pub fn reconnect(&mut self) -> Result<(), String> {
        self.client = IronbgpClient::connect(self.url.as_str()).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Waits until the API answers with nothing originated (a daemon that
    /// has just started).
    ///
    /// # Errors
    ///
    /// When it does not within `timeout` seconds, or answers with routes.
    pub async fn wait_api_empty(&mut self, timeout: f64) -> Result<(), String> {
        let deadline = now() + timeout;
        loop {
            match rpc(self.client.list_originated_routes()).await {
                Ok(r) if r.is_empty() => return Ok(()),
                Ok(r) => return Err(format!("{} routes already originated", r.len())),
                Err(e) if now() > deadline => return Err(format!("API: {e}")),
                Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
            }
        }
    }

    /// Waits until ironbgpd says it has handed the router's session the
    /// whole wanted table (`TableSent`). A pacing step, not a verdict: a
    /// scenario that stops ironbgpd before then cuts the table short, and
    /// the next session's verdicts judge a table that was never whole.
    /// Returns the seconds it took.
    ///
    /// # Errors
    ///
    /// When it does not within `timeout` seconds.
    pub async fn wait_table_sent(&mut self, timeout: f64) -> Result<f64, String> {
        let start = now();
        let peer: std::net::IpAddr = ROUTER_V4.parse().map_err(|e| format!("{e}"))?;
        let mut table = TableSent::new(
            self.wanted.keys().map(ToString::to_string).collect(),
            matches!(self.mutant, Some(Mutant::NoCompleteReplay(_))),
        );
        loop {
            let page = table.page();
            let last =
                match rpc(self
                    .client
                    .get_export_status(peer, page, ExpectedScope::default()))
                .await
                {
                    Ok(r) => match table.observe(&r) {
                        Sending::Done => return Ok(now() - start),
                        Sending::NextPage => None,
                        Sending::Waiting(why) => Some(why),
                    },
                    Err(e) => Some(e),
                };
            if now() - start > timeout {
                return Err(format!(
                    "ironbgpd had not sent the router its table within {timeout} s: {}",
                    last.unwrap_or_else(|| "still reading the prefixes' export status".into())
                ));
            }
            if last.is_some() {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }

    /// What the mutant does to `req`: `None` to drop it, `Some(Ok(req))` to
    /// send it (perhaps changed), `Some(Err(()))` to delay it.
    fn mutate(&mut self, req: &Req) -> Option<Result<Req, ()>> {
        let Some(m) = self.mutant else {
            return Some(Ok(req.clone()));
        };
        // Every Nth prefix of a family, counted in order of first request,
        // is a victim, with every request for it. A victim chosen per
        // request could be repaired by a later request for the same prefix,
        // so whether the control showed anything would depend on the
        // scenario; a victim prefix keeps the defect to the end.
        let fam = req.prefix().family();
        let next = self.counters.get(&fam).copied().unwrap_or(0);
        let ordinal = *self.ordinals.entry(req.prefix()).or_insert_with(|| {
            self.counters.insert(fam, next + 1);
            next + 1
        });
        let hit = |n: u64| ordinal.is_multiple_of(n);
        match (m, req) {
            (Mutant::Drop(n), Req::Announce(p, _)) if hit(n) => {
                self.mutated.push(format!("dropped announce {p}"));
                None
            }
            (Mutant::Keep(n), Req::Withdraw(p)) if hit(n) => {
                self.mutated.push(format!("dropped withdraw {p}"));
                None
            }
            (Mutant::Community(n), Req::Announce(p, a)) if hit(n) => {
                let mut a = a.clone();
                a.communities.push(community(64496, 13));
                self.mutated
                    .push(format!("community 64496:13 added to {p}"));
                Some(Ok(Req::Announce(*p, a)))
            }
            (Mutant::Delay(n), r) if hit(n) => {
                self.mutated.push(format!("delayed {}", r.prefix()));
                Some(Err(()))
            }
            _ => Some(Ok(req.clone())),
        }
    }

    /// Records and sends `reqs`, `batch` routes per RPC: announcements
    /// (`OriginateRoutes`) then withdrawals (`WithdrawOriginatedRoutes`). A
    /// prefix may appear once. Each RPC's entries are recorded just before
    /// it is sent.
    ///
    /// # Errors
    ///
    /// When an RPC fails or the ledger cannot be written.
    pub async fn apply(&mut self, phase: &str, reqs: Vec<Req>) -> Result<(), String> {
        let mut seen = std::collections::HashSet::new();
        for r in &reqs {
            if !seen.insert(r.prefix()) {
                return Err(format!("{phase}: {} twice in one step", r.prefix()));
            }
        }
        let (ann, wd): (Vec<Req>, Vec<Req>) = reqs
            .into_iter()
            .partition(|r| matches!(r, Req::Announce(..)));
        for chunk in ann
            .chunks(self.batch.max(1))
            .chain(wd.chunks(self.batch.max(1)))
        {
            self.send(phase, chunk.to_vec(), None).await?;
        }
        Ok(())
    }

    /// As `apply`, but one RPC per route: `OriginateRoute` and
    /// `WithdrawOriginatedRoute`, the single calls whose changes go ahead
    /// of a pending batch (ADR-082). Announcements first, each answered
    /// before the next is sent, then withdrawals.
    ///
    /// # Errors
    ///
    /// When an RPC fails or the ledger cannot be written.
    pub async fn apply_singly(&mut self, phase: &str, reqs: Vec<Req>) -> Result<(), String> {
        let (ann, wd): (Vec<Req>, Vec<Req>) = reqs
            .into_iter()
            .partition(|r| matches!(r, Req::Announce(..)));
        for r in ann.into_iter().chain(wd) {
            let t = now();
            let (what, op) = match &r {
                Req::Announce(p, a) => (
                    What::Announce {
                        prefix: *p,
                        attrs: a.clone(),
                    },
                    "originate_route",
                ),
                Req::Withdraw(p) => (What::Withdraw { prefix: *p }, "withdraw_originated_route"),
            };
            let seq = self.record(t, phase, what)?;
            self.flush()?;
            let result = match &r {
                Req::Announce(p, a) => {
                    self.wanted.insert(*p, a.clone());
                    rpc(self.client.originate_route(params(p, a)))
                        .await
                        .map(|_| ())
                }
                Req::Withdraw(p) => {
                    self.wanted.remove(p);
                    rpc(self.client.withdraw_originated_route(&p.to_string())).await
                }
            };
            self.sent.insert(r.prefix(), seq);
            self.rpcs.push(Rpc {
                phase: phase.to_owned(),
                op,
                routes: 1,
                t,
                seconds: now() - t,
                error: result.as_ref().err().cloned(),
            });
            self.answered(phase, &[seq], result.is_ok())?;
            result.map_err(|e| format!("{phase}: {}: {e}", r.prefix()))?;
        }
        Ok(())
    }

    /// Asks for `reqs` (announcements) in one RPC that may pass ironbgpd's
    /// own limit on originated routes. Refused, nothing of it enters the
    /// ledger but a note: the controller was told it is not in place, so the
    /// router must not have it either. Accepted, it is recorded with the time
    /// before the call, as every request.
    ///
    /// # Errors
    ///
    /// When the call fails otherwise, or the ledger cannot be written.
    pub async fn try_announce(&mut self, phase: &str, reqs: Vec<Req>) -> Result<Try, String> {
        use ironbgp_client::error::ClientError;
        let t = now();
        let ps: Vec<_> = reqs
            .iter()
            .filter_map(|r| match r {
                Req::Announce(p, a) => Some(params(p, a)),
                Req::Withdraw(_) => None,
            })
            .collect();
        let answer = tokio::time::timeout(RPC_TIMEOUT, self.client.originate_routes(ps))
            .await
            .map_err(|_| format!("{phase}: no answer"))?;
        match answer {
            Ok(_) => {
                let mut seqs = Vec::new();
                for r in reqs {
                    let Req::Announce(p, a) = r else { continue };
                    seqs.push(self.record(
                        t,
                        phase,
                        What::Announce {
                            prefix: p,
                            attrs: a.clone(),
                        },
                    )?);
                    self.wanted.insert(p, a);
                }
                self.answered(phase, &seqs, true)?;
                Ok(Try::Accepted)
            }
            Err(ClientError::Rpc(s)) if format!("{:?}", s.code()) != "Unavailable" => {
                let code = format!("{:?}", s.code());
                self.note(phase, &format!("refused, {code}: {}", s.message()))?;
                let limit = ClientError::Rpc(s)
                    .origination_limit_exceeded()
                    .and_then(|d| d.ipv4)
                    .map(|l| l.max_routes);
                Ok(Try::Refused { code, limit })
            }
            Err(e) => Err(format!("{phase}: {e}")),
        }
    }

    /// Whether ironbgpd originates exactly the prefixes the controller wants.
    ///
    /// # Errors
    ///
    /// When the table cannot be read.
    pub async fn originated_exact(&mut self) -> Result<bool, String> {
        let held: std::collections::BTreeSet<String> = rpc(self.client.list_originated_routes())
            .await?
            .into_iter()
            .map(|r| r.prefix.to_string())
            .collect();
        Ok(held == self.wanted.keys().map(ToString::to_string).collect())
    }

    /// Records a change of the controller's desired set that it cannot send:
    /// the daemon is down. Nothing is sent; the next `replay` carries the
    /// result, as a controller's replay after a restart does. From the time
    /// recorded the router must come to that state (with Graceful Restart,
    /// a withdrawal is taken at the next End-of-RIB, RFC 4724 §4.2). A
    /// `What::Untold` entry after them says so to the judge.
    ///
    /// # Errors
    ///
    /// When the ledger cannot be written.
    pub fn decide(&mut self, phase: &str, reqs: Vec<Req>) -> Result<(), String> {
        let t = now();
        let mut seqs: Vec<[u64; 2]> = Vec::new();
        for r in reqs {
            let seq = match &r {
                Req::Announce(p, a) => {
                    self.wanted.insert(*p, a.clone());
                    self.record(
                        t,
                        phase,
                        What::Announce {
                            prefix: *p,
                            attrs: a.clone(),
                        },
                    )?
                }
                Req::Withdraw(p) => {
                    self.wanted.remove(p);
                    self.record(t, phase, What::Withdraw { prefix: *p })?
                }
            };
            match seqs.last_mut() {
                Some(r) if r[1] + 1 == seq => r[1] = seq,
                _ => seqs.push([seq, seq]),
            }
        }
        if !seqs.is_empty() {
            self.record(t, phase, What::Untold { seqs })?;
        }
        self.flush()
    }

    /// Records `reqs` (one kind) at one time and sends them in one RPC, or
    /// with `cut`, starts the RPC and drops it once the daemon's originated
    /// table has moved from `cut` routes, as a controller that disconnects
    /// mid-batch.
    async fn send(
        &mut self,
        phase: &str,
        reqs: Vec<Req>,
        cut: Option<CutAt>,
    ) -> Result<(bool, Vec<u64>), String> {
        let t = now();
        let mut out = Vec::new();
        let mut recorded = Vec::new();
        let mut sent = Vec::new();
        for r in reqs {
            let seq = self.record(
                t,
                phase,
                match &r {
                    Req::Announce(p, a) => What::Announce {
                        prefix: *p,
                        attrs: a.clone(),
                    },
                    Req::Withdraw(p) => What::Withdraw { prefix: *p },
                },
            )?;
            match &r {
                Req::Announce(p, a) => {
                    self.wanted.insert(*p, a.clone());
                }
                Req::Withdraw(p) => {
                    self.wanted.remove(p);
                }
            }
            match self.mutate(&r) {
                None => {}
                Some(Err(())) => self.late.push((t + self.latency_limit + 5.0, seq, r)),
                Some(Ok(m)) => {
                    self.sent.insert(m.prefix(), seq);
                    sent.push(seq);
                    out.push(m);
                }
            }
            recorded.push(seq);
        }
        self.flush()?;
        let result = self.rpc(phase, out, cut).await;
        self.answered(phase, &sent, matches!(result, Ok(true)))?;
        result.map(|finished| (finished, recorded))
    }

    /// One RPC for `reqs` (all of one kind). `Ok(false)` if it was cancelled.
    async fn rpc(
        &mut self,
        phase: &str,
        reqs: Vec<Req>,
        cut: Option<CutAt>,
    ) -> Result<bool, String> {
        if reqs.is_empty() {
            return Ok(true);
        }
        let n = reqs.len();
        let t = now();
        let announce = matches!(reqs[0], Req::Announce(..));
        // A cut after the whole batch: the call goes through `SlowAnswers`.
        let slow = match cut {
            Some(CutAt::At(_)) => {
                let host = self
                    .url
                    .strip_prefix("http://")
                    .ok_or_else(|| format!("{}: not http://", self.url))?;
                Some(SlowAnswers::start(host.to_owned(), ANSWER_DELAY).await?)
            }
            _ => None,
        };
        let mut slow_client = match &slow {
            Some(p) => Some(
                IronbgpClient::connect(format!("http://{}", p.addr)).map_err(|e| e.to_string())?,
            ),
            None => None,
        };
        let client = slow_client.as_mut().unwrap_or(&mut self.client);
        let call = async {
            if announce {
                let ps: Vec<_> = reqs
                    .iter()
                    .map(|r| match r {
                        Req::Announce(p, a) => params(p, a),
                        Req::Withdraw(_) => unreachable!("one kind per RPC"),
                    })
                    .collect();
                rpc(client.originate_routes(ps)).await.map(|_| ())
            } else {
                let ps = reqs.iter().map(|r| r.prefix().to_string()).collect();
                rpc(client.withdraw_originated_routes(ps)).await.map(|_| ())
            }
        };
        let result = match cut {
            // Watch the table on a connection of its own and drop the call
            // as soon as the daemon has applied part of the batch: the
            // disconnect then lands mid-batch by observation, not by a
            // guessed delay.
            Some(ref at) => {
                let mut watcher =
                    IronbgpClient::connect(self.url.as_str()).map_err(|e| e.to_string())?;
                let moved = async {
                    loop {
                        let now_at = match &at {
                            CutAt::Moved(first) => {
                                first_listed(&mut watcher).await.is_ok_and(|f| f != *first)
                            }
                            CutAt::At(n) => rpc(watcher.list_originated_routes())
                                .await
                                .is_ok_and(|r| r.len() == *n),
                        };
                        if now_at {
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                };
                // The cut first when both are ready: a cut after the whole
                // batch must not lose to the answer it is meant to drop.
                tokio::select! {
                    biased;
                    () = moved => Ok(false),
                    r = call => r.map(|()| true),
                }
            }
            None => call.await.map(|()| true),
        };
        // Closes the call's connections; an answer still held is lost.
        drop(slow_client);
        drop(slow);
        self.rpcs.push(Rpc {
            phase: phase.to_owned(),
            op: if announce {
                "originate_routes"
            } else {
                "withdraw_originated_routes"
            },
            routes: n,
            t,
            seconds: now() - t,
            error: match (&result, &cut) {
                (Err(e), _) => Some(e.clone()),
                (Ok(false), Some(_)) => {
                    Some("cancelled by the driver once the table moved".to_owned())
                }
                _ => None,
            },
        });
        result.map_err(|e| format!("{phase}: {n} routes: {e}"))
    }

    /// The controller disconnects in the middle of a batch: the RPC is
    /// dropped once the daemon's originated table has moved, the connection
    /// closed, a new one opened, and the whole batch sent again, as the API
    /// asks of a client whose batch was cancelled ("may have applied some of
    /// its first entries and no others: read ListOriginatedRoutes or send
    /// the batch again").
    ///
    /// # Errors
    ///
    /// When an RPC fails.
    pub async fn apply_disconnecting(
        &mut self,
        phase: &str,
        reqs: Vec<Req>,
    ) -> Result<Cut, String> {
        self.apply_cut(phase, reqs, false).await
    }

    /// As `apply_disconnecting`, but the call is dropped once the daemon
    /// holds the whole batch (`after`) rather than part of it: the
    /// controller never reads the answer, so it sends the batch again.
    /// Every request must change the daemon's count (new prefixes, or
    /// withdrawals of held ones).
    ///
    /// # Errors
    ///
    /// When an RPC fails.
    pub async fn apply_cut(
        &mut self,
        phase: &str,
        reqs: Vec<Req>,
        after: bool,
    ) -> Result<Cut, String> {
        let again = reqs.clone();
        let before = rpc(self.client.list_originated_routes())
            .await
            .map(|r| r.len())?;
        let at = if !after {
            CutAt::Moved(first_listed(&mut self.client).await?)
        } else if matches!(reqs.first(), Some(Req::Announce(..))) {
            CutAt::At(before + reqs.len())
        } else {
            CutAt::At(before.saturating_sub(reqs.len()))
        };
        let (finished, seqs) = self.send(phase, reqs, Some(at)).await?;
        self.reconnect()?;
        // What the daemon holds after the disconnect, before the resend: how
        // far the cancelled batch got.
        let held = rpc(self.client.list_originated_routes())
            .await
            .map(|r| r.len())?;
        let cut = Cut {
            finished,
            before,
            held,
            batch: again.len(),
        };
        self.note(
            phase,
            &format!(
                "disconnect: finished {finished}; the daemon originated {before} route(s) before the batch of {} and {held} after the disconnect; sending the batch again",
                again.len()
            ),
        )?;
        // The same requests again: not new intents, so not recorded again.
        let size = self.batch.max(1);
        for (chunk, seqs) in again.chunks(size).zip(seqs.chunks(size)) {
            let resend = format!("{phase}-resend");
            let result = self.rpc(&resend, chunk.to_vec(), None).await;
            self.answered(&resend, seqs, result.is_ok())?;
            result?;
        }
        Ok(cut)
    }

    /// The prefixes the daemon originates now, from its API: what a
    /// controller that has just started reads to reconcile.
    ///
    /// # Errors
    ///
    /// When the RPC fails or a prefix does not parse.
    pub async fn list_originated(&mut self) -> Result<std::collections::BTreeSet<Net>, String> {
        rpc(self.client.list_originated_routes())
            .await?
            .iter()
            .map(|r| Net::parse(r.prefix.as_ref()))
            .collect()
    }

    /// Records and applies an export policy change toward the router.
    ///
    /// # Errors
    ///
    /// When the RPC fails.
    pub async fn set_export(&mut self, phase: &str, accept: bool) -> Result<(), String> {
        let t = now();
        let seq = self.record(t, phase, What::ExportPolicy { accept })?;
        self.flush()?;
        let r = rpc(self.client.set_export_default(ROUTER_V4, accept)).await;
        self.answered(phase, &[seq], r.is_ok())?;
        self.rpcs.push(Rpc {
            phase: phase.to_owned(),
            op: "set_export_default",
            routes: 0,
            t,
            seconds: now() - t,
            error: r.as_ref().err().cloned(),
        });
        r
    }

    /// After a daemon restart: every route the controller wants, recorded
    /// and sent again.
    ///
    /// # Errors
    ///
    /// When an RPC fails.
    pub async fn replay(&mut self, phase: &str) -> Result<(), String> {
        let reqs: Vec<Req> = self
            .wanted
            .iter()
            .map(|(p, a)| Req::Announce(*p, a.clone()))
            .collect();
        self.apply(phase, reqs).await
    }

    /// Sends the delayed requests (the `delay` mutant) when they are due,
    /// unless a later request for the same prefix has been sent since.
    ///
    /// # Errors
    ///
    /// When an RPC fails.
    pub async fn flush_late(&mut self) -> Result<(), String> {
        let mut late = std::mem::take(&mut self.late);
        late.sort_by(|a, b| a.0.total_cmp(&b.0));
        for (due, seq, r) in late {
            if self.sent.get(&r.prefix()).is_some_and(|s| *s > seq) {
                continue;
            }
            let wait = due - now();
            if wait > 0.0 {
                tokio::time::sleep(Duration::from_secs_f64(wait)).await;
            }
            self.sent.insert(r.prefix(), seq);
            let result = self.rpc("delayed", vec![r], None).await;
            self.answered("delayed", &[seq], result.is_ok())?;
            result?;
        }
        Ok(())
    }

    /// The time of the last request recorded.
    #[must_use]
    pub fn last_request(&self) -> f64 {
        self.entries.iter().map(|e| e.t).fold(0.0, f64::max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ironbgpd's answer for `page` on session `generation`, End-of-RIB sent
    /// and the session's queue empty: the state of a session that was
    /// Established before the table was asked for. `owed` are the prefixes
    /// still held back.
    fn readback(
        page: &[String],
        generation: u64,
        owed: &std::collections::BTreeSet<String>,
    ) -> ExportReadback {
        use ironbgp_client::types::{
            ExportAction, ExportEligibility, ExportFamilyScope, ExportQueue, ExportScope,
            ExportStatus,
        };
        let family = ExportFamilyScope {
            negotiated: true,
            selection_deferred: false,
            end_of_rib: EndOfRibStatus::Sent,
        };
        ExportReadback {
            scope: ExportScope {
                peer: ROUTER_V4.parse().unwrap(),
                daemon_instance_id: DaemonInstanceId("a".into()),
                config_generation: 1,
                established: true,
                session_generation: generation,
                ipv4: family,
                ipv6: family,
                session_queue_depth: 0,
            },
            statuses: page
                .iter()
                .map(|p| ExportStatus {
                    prefix: p.parse().unwrap(),
                    selected: None,
                    selected_next_hop: None,
                    originated: None,
                    eligibility: ExportEligibility::Eligible,
                    export_next_hop: None,
                    delivery: if owed.contains(p) {
                        ExportDelivery::Queued {
                            queue: ExportQueue::Mrai,
                            action: ExportAction::Announce,
                            walk: None,
                        }
                    } else {
                        ExportDelivery::Sent
                    },
                    outbound_next_hop: None,
                })
                .collect(),
        }
    }

    fn table(n: u128) -> Vec<String> {
        let net = Net::parse("198.18.0.0/15").unwrap();
        (0..n).map(|i| net.nth(32, i).to_string()).collect()
    }

    /// The first stop follows `bulk` on a session whose End-of-RIB went
    /// before it: with nothing in the session's queue for a moment, one
    /// prefix held by MRAI, on the last page, still keeps the table unsent.
    #[test]
    fn a_prefix_still_owed_keeps_the_table_unsent_after_end_of_rib() {
        let prefixes = table(2500);
        let mut t = TableSent::new(prefixes.clone(), false);
        let owed = std::iter::once(prefixes[2499].clone()).collect();
        for _ in 0..2 {
            let page = t.page();
            assert_eq!(page.len(), STATUS_PAGE);
            assert_eq!(t.observe(&readback(&page, 1, &owed)), Sending::NextPage);
        }
        let page = t.page();
        assert_eq!(page, prefixes[2048..]);
        let r = t.observe(&readback(&page, 1, &owed));
        assert!(
            matches!(&r, Sending::Waiting(w) if w.contains("1 of 452")),
            "{r:?}"
        );
        let page = t.page();
        assert_eq!(page, prefixes[2048..], "asked about again");
        let none = std::collections::BTreeSet::new();
        assert_eq!(t.observe(&readback(&page, 1, &none)), Sending::Done);
    }

    /// Pages seen handed to one session count for nothing on the next.
    #[test]
    fn a_new_session_starts_the_table_again() {
        let none = std::collections::BTreeSet::new();
        let mut t = TableSent::new(table(1500), false);
        let page = t.page();
        assert_eq!(t.observe(&readback(&page, 1, &none)), Sending::NextPage);
        let page = t.page();
        let r = t.observe(&readback(&page, 2, &none));
        assert!(matches!(r, Sending::Waiting(_)), "{r:?}");
        assert_eq!(t.page(), table(1024));
    }

    /// The scope still counts: End-of-RIB owed, or UPDATEs in the queue.
    #[test]
    fn end_of_rib_and_the_session_queue_keep_the_table_unsent() {
        let none = std::collections::BTreeSet::new();
        let see = |mutant: bool, f: &dyn Fn(&mut ExportReadback)| {
            let mut t = TableSent::new(table(3), mutant);
            let mut r = readback(&t.page(), 1, &none);
            f(&mut r);
            t.observe(&r) == Sending::Done
        };
        assert!(see(false, &|_| ()));
        assert!(!see(false, &|r| r.scope.session_queue_depth = 1));
        assert!(!see(false, &|r| r.scope.established = false));
        let awaiting = |r: &mut ExportReadback| {
            r.scope.ipv6.end_of_rib = EndOfRibStatus::AwaitingReplay;
        };
        assert!(!see(false, &awaiting));
        assert!(see(true, &awaiting));
        // Nothing wanted: the call still needs a prefix.
        assert_eq!(TableSent::new(vec![], false).page().len(), 1);
    }

    /// A victim is a prefix, so a later request for it cannot repair the
    /// defect: the control's verdict does not depend on the scenario.
    #[tokio::test]
    async fn a_victim_prefix_stays_a_victim() {
        let dir = std::env::temp_dir().join(format!("judge-driver-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut d = Driver::new(
            "http://127.0.0.1:1",
            &dir.join("ledger"),
            Some(Mutant::Drop(3)),
            60.0,
        )
        .unwrap();
        let v4 = |i: u128| Net::parse("198.18.0.0/24").unwrap().nth(32, i);
        let v6 = |i: u128| Net::parse("2001:db8::/48").unwrap().nth(64, i);
        let mut dropped = Vec::new();
        // Interleaved families, and the third prefix of each announced twice.
        for (i, again) in [(0, false), (1, false), (2, false), (2, true), (3, false)] {
            for p in [v4(i), v6(i)] {
                if d.mutate(&Req::Announce(p, Attrs::plain())).is_none() {
                    dropped.push((p.to_string(), again));
                }
            }
        }
        assert_eq!(
            dropped,
            vec![
                ("198.18.0.2/32".to_owned(), false),
                ("2001:db8:0:2::/64".to_owned(), false),
                ("198.18.0.2/32".to_owned(), true),
                ("2001:db8:0:2::/64".to_owned(), true),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cut_is_partial_only_mid_batch() {
        let cut = |finished, before, held| Cut {
            finished,
            before,
            held,
            batch: 100,
        };
        assert!(cut(false, 0, 40).partial(true));
        assert!(!cut(false, 0, 0).partial(true), "none applied");
        assert!(!cut(false, 0, 100).partial(true), "all applied");
        assert!(!cut(true, 0, 40).partial(true), "the call finished");
        assert!(cut(false, 500, 460).partial(false));
        assert!(!cut(false, 500, 500).partial(false));
        assert!(!cut(false, 500, 400).partial(false));
    }

    #[test]
    fn a_cut_after_the_batch_waits_for_all_of_it() {
        let c = Cut {
            finished: false,
            before: 10,
            held: 110,
            batch: 100,
        };
        assert!(c.whole(true));
        assert!(!c.partial(true));
        assert!(!Cut { held: 109, ..c }.whole(true));
        // A call that finished before the cut was not cut after the batch.
        assert!(
            !Cut {
                finished: true,
                ..c
            }
            .whole(true)
        );
        assert!(
            Cut {
                before: 110,
                held: 10,
                ..c
            }
            .whole(false)
        );
    }

    /// The daemon's side of the proxy: bytes reach the client no sooner
    /// than the delay, the client's reach the daemon at once, and dropping
    /// the proxy closes the client's connection with the held bytes lost.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slow_answers_holds_the_daemons_bytes_and_drops_them_with_itself() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let daemon = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream = daemon.local_addr().unwrap().to_string();
        let (got_tx, mut got_rx) = tokio::sync::mpsc::unbounded_channel();
        let (wrote_tx, wrote_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut c, _) = daemon.accept().await.unwrap();
            let mut b = [0u8; 5];
            c.read_exact(&mut b).await.unwrap();
            got_tx.send(std::time::Instant::now()).unwrap();
            c.write_all(b"first").await.unwrap();
            // After the client has read "first", so the two are not one read.
            tokio::time::sleep(Duration::from_millis(1500)).await;
            c.write_all(b"second").await.unwrap();
            wrote_tx.send(()).unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
        });
        let delay = Duration::from_secs(1);
        let proxy = SlowAnswers::start(upstream, delay).await.unwrap();
        let mut c = tokio::net::TcpStream::connect(proxy.addr).await.unwrap();
        let sent = std::time::Instant::now();
        c.write_all(b"hello").await.unwrap();
        let mut b = [0u8; 5];
        c.read_exact(&mut b).await.unwrap();
        let answered = std::time::Instant::now();
        assert_eq!(&b, b"first");
        let arrived = got_rx.recv().await.unwrap();
        assert!(arrived - sent < delay, "the request was held");
        assert!(answered - arrived >= delay, "the answer came early");
        // Dropped as soon as the daemon has written "second", a whole delay
        // before it is due, the proxy must lose it.
        wrote_rx.await.unwrap();
        drop(proxy);
        let mut rest = Vec::new();
        let r = tokio::time::timeout(Duration::from_secs(3), c.read_to_end(&mut rest)).await;
        assert!(r.is_ok(), "the connection stayed open");
        assert!(rest.is_empty(), "held bytes were delivered: {rest:?}");
        server.abort();
    }

    #[test]
    fn mutants_parse() {
        assert_eq!(Mutant::parse("drop:3"), Ok(Mutant::Drop(3)));
        assert_eq!(
            Mutant::parse("duplicate-updates:2"),
            Ok(Mutant::DuplicateUpdates(2))
        );
        assert_eq!(
            Mutant::parse("drop-withdrawals:2"),
            Ok(Mutant::DropWithdrawals(2))
        );
        assert_eq!(
            Mutant::DropWithdrawals(2).daemon_spec().as_deref(),
            Some("drop-withdrawals:2")
        );
        assert_eq!(Mutant::Drop(3).daemon_spec(), None);
        assert_eq!(Mutant::parse("lost-session:1"), Ok(Mutant::LostSession(1)));
        assert!(!Mutant::LostSession(1).per_family());
        assert_eq!(Mutant::LostSession(1).daemon_spec(), None);
        assert_eq!(
            Mutant::parse("partition-noop:1"),
            Ok(Mutant::PartitionNoop(1))
        );
        assert_eq!(Mutant::PartitionNoop(1).must_fail(), "judge.partition");
        assert_eq!(Mutant::PartitionOverrun(1).must_fail(), "judge.sessions");
        assert!(!Mutant::PartitionOverrun(1).per_family());
        assert_eq!(
            Mutant::parse("gr-retain-stop:1"),
            Ok(Mutant::GrRetainStop(1))
        );
        assert_eq!(Mutant::GrRetainStop(1).must_fail(), "judge.gr.retained");
        assert!(Mutant::GrRetainStop(1).per_family());
        assert_eq!(
            Mutant::parse("gr-unexpected-f:1"),
            Ok(Mutant::GrUnexpectedF(1))
        );
        assert_eq!(Mutant::GrUnexpectedF(1).must_fail(), "judge.gr.open");
        assert!(!Mutant::GrUnexpectedF(1).per_family());
        assert_eq!(Mutant::parse("keep:2"), Ok(Mutant::Keep(2)));
        assert_eq!(Mutant::Keep(2).must_fail(), "judge.rib.set");
        assert_eq!(Mutant::parse("short-read:2"), Ok(Mutant::ShortRead(2)));
        assert!(Mutant::parse("short-read:3").is_err());
        assert_eq!(Mutant::ShortRead(1).must_fail(), "harness.router_read");
        assert!(!Mutant::ShortRead(1).per_family());
        assert_eq!(Mutant::parse("router-limit:2"), Ok(Mutant::RouterLimit(2)));
        assert!(Mutant::parse("router-limit:3").is_err());
        assert_eq!(Mutant::NoOwnLimit(1).must_fail(), "judge.limit.own");
        assert!(!Mutant::LimitNoWithdraw(1).per_family());
        assert!(Mutant::parse("drop:0").is_err());
        assert!(Mutant::parse("drop").is_err());
        assert!(Mutant::parse("teleport:2").is_err());
        assert_eq!(Mutant::Delay(1).must_fail(), "judge.latency.wire");
    }
}
