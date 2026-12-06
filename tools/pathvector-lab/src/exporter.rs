//! `pathvector-lab probe-exporter`: [`crate::live`] over files and HTTP.
//!
//! It tails `sent.log` (the sender's log) and `recv.log` (the sink's) in a
//! directory the lab's source and sink containers write through a bind mount,
//! and serves:
//!
//! - `GET /metrics`: the Prometheus exposition ([`Live::render`]).
//! - `GET /cycles?since=<epoch s>`: the judged marks made since then, as JSON
//!   (`latency` null: unresolved).
//! - `POST /mark` `{"dst", "op": "block"|"unblock", "t"}`: a mark. 409 if it
//!   is late, 400 if malformed or not a target, 503 (retry) unless the run
//!   `sent.log` holds, checked at acceptance, is the run read: before the
//!   sender's first line, or after a redeploy the exporter has not read yet.
//!   A mark is accepted only once it is written and synced to
//!   `marks.log`; if that fails it is answered 500, counted
//!   (`pv_lab_probe_mark_persist_failures_total`) and not applied. So
//!   `probe-judge` judges the same marks offline, and a restarted exporter
//!   replays them.
//!
//! A run is identified by its content, not by when the exporter looked: its
//! id ([`run_id`]) is a hash of the first line of `sent.log`, the sender's
//! start line (which carries its start time). Every mark in `marks.log`
//! carries the id of the run it was made in, and only marks of the run
//! `sent.log` holds are replayed or judged; `marks.log` keeps the others. A
//! log whose first line changes, or that shrinks, is a new run: the judgement
//! starts over from both logs. [`generation`] is the one test of this, for the
//! log reader and for `/mark` alike. Lab only: no authentication.

use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::live::{Live, MarkError, Op};

pub struct Options {
    pub dir: PathBuf,
    pub listen: Vec<SocketAddr>,
    pub pairs: Vec<(String, String)>,
    pub settle: f64,
    /// Time between reads of the logs.
    pub poll: Duration,
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// The id of the run whose sender log starts with `first_line`: its 64-bit
/// FNV-1a hash, in hex (stable across builds, unlike `std`'s hasher).
#[must_use]
pub fn run_id(first_line: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in first_line.trim().bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// Bytes read from a log per step.
const CHUNK: u64 = 4 << 20;

/// What a log file is now, against what has been read of it.
#[derive(Debug, PartialEq, Eq)]
pub enum Generation {
    /// Not the file that was read: shorter than what was read of it, or gone.
    Replaced,
    /// No complete first line yet.
    Unknown,
    /// The id ([`run_id`]) of its first line.
    Run(String),
}

/// The generation of the file at `path`, of which `consumed` bytes were
/// read. The one test of which run a log holds: the log reader and `/mark`
/// both use it.
#[must_use]
pub fn generation(path: &Path, consumed: u64) -> Generation {
    let Ok(f) = File::open(path) else {
        return if consumed > 0 {
            Generation::Replaced
        } else {
            Generation::Unknown
        };
    };
    if f.metadata().map_or(0, |m| m.len()) < consumed {
        return Generation::Replaced;
    }
    let mut first = Vec::new();
    match BufReader::new(f.take(CHUNK)).read_until(b'\n', &mut first) {
        Ok(_) if first.ends_with(b"\n") => {
            Generation::Run(run_id(&String::from_utf8_lossy(&first)))
        }
        _ => Generation::Unknown,
    }
}

/// New complete lines of a growing file.
struct Tail {
    path: PathBuf,
    pos: u64,
    partial: Vec<u8>,
    /// The id of the first line read, once read.
    run: Option<String>,
}

impl Tail {
    fn new(path: PathBuf) -> Self {
        Tail {
            path,
            pos: 0,
            partial: Vec::new(),
            run: None,
        }
    }

    /// Whether the file is no longer the one read (see [`generation`]).
    fn replaced(&self) -> bool {
        match (generation(&self.path, self.pos), &self.run) {
            (Generation::Run(now), Some(read)) => now != *read,
            // Gone or shorter; or a first line read that is no longer there.
            (Generation::Replaced, _) | (Generation::Unknown, Some(_)) => true,
            (_, None) => false,
        }
    }

    /// The next complete lines. They may be of a file that replaced the one
    /// read: [`Tail::replaced`] after the read says so.
    fn read(&mut self) -> Vec<String> {
        let Ok(mut f) = File::open(&self.path) else {
            return Vec::new();
        };
        // At most CHUNK per read, so a long backlog (a restart) is taken in
        // steps and the lock is never held for long.
        let mut buf = Vec::new();
        if f.seek(SeekFrom::Start(self.pos)).is_err()
            || f.take(CHUNK).read_to_end(&mut buf).is_err()
        {
            return Vec::new();
        }
        self.pos += buf.len() as u64;
        self.partial.extend_from_slice(&buf);
        let Some(end) = self.partial.iter().rposition(|&b| b == b'\n') else {
            return Vec::new();
        };
        let rest = self.partial.split_off(end + 1);
        let whole = std::mem::replace(&mut self.partial, rest);
        let text = String::from_utf8_lossy(&whole);
        if self.run.is_none() {
            // Nothing was taken before: `whole` starts the file.
            self.run = text.lines().next().map(run_id);
        }
        text.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect()
    }
}

/// Everything the log reader and the HTTP handlers share, under one lock.
struct State {
    live: Live,
    marks: PathBuf,
    sent: Tail,
    recv: Tail,
    /// The current run's id, once its marks are replayed: `sent`'s run.
    run: Option<String>,
    errors: u64,
    persist_failures: u64,
}

impl State {
    /// The run marks are accepted for now: the run read, if `sent.log` is
    /// still that run (checked against the file, not the last read).
    fn current_run(&self) -> Option<String> {
        self.run.clone().filter(|_| !self.sent.replaced())
    }

    /// Starts the judgement over: nothing read, no run.
    fn reset(&mut self, o: &Options) {
        self.live = Live::new(&o.pairs, o.settle);
        self.sent = Tail::new(o.dir.join("sent.log"));
        self.recv = Tail::new(o.dir.join("recv.log"));
        self.run = None;
    }
}

fn parse_op(s: &str) -> Option<Op> {
    match s {
        "block" => Some(Op::Block),
        "unblock" => Some(Op::Unblock),
        _ => None,
    }
}

/// Reads the marks of run `run` from `marks.log`: (dst, op, t) per line, in
/// order. Lines of other runs (or with no run) are skipped.
///
/// # Errors
///
/// On a line that is not a mark.
pub fn read_marks(text: &str, run: &str) -> Result<Vec<(String, Op, f64)>, String> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let v: serde_json::Value =
            serde_json::from_str(line).map_err(|e| format!("marks line {}: {e}", n + 1))?;
        let (Some(dst), Some(op), Some(t)) = (
            v["dst"].as_str(),
            v["op"].as_str().and_then(parse_op),
            v["t"].as_f64(),
        ) else {
            return Err(format!("marks line {}: not a mark", n + 1));
        };
        if v["run"].as_str() == Some(run) {
            out.push((dst.to_string(), op, t));
        }
    }
    Ok(out)
}

/// Appends `line` to `path` and syncs it; on failure, cuts the file back to
/// its length before.
fn persist(path: &Path, line: &str) -> std::io::Result<()> {
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    let before = f.metadata()?.len();
    let r = writeln!(f, "{line}").and_then(|()| f.sync_data());
    if r.is_err() {
        let _ = f.set_len(before);
    }
    r
}

/// Runs the exporter until the process is killed.
///
/// # Errors
///
/// If a listener cannot be bound, or `marks.log` holds a line that is not a
/// mark.
///
/// # Panics
///
/// If the state's lock is poisoned (a thread panicked holding it).
pub fn run(o: &Options) -> Result<(), String> {
    let state = Arc::new(Mutex::new(State {
        live: Live::new(&o.pairs, o.settle),
        marks: o.dir.join("marks.log"),
        sent: Tail::new(o.dir.join("sent.log")),
        recv: Tail::new(o.dir.join("recv.log")),
        run: None,
        errors: 0,
        persist_failures: 0,
    }));
    for addr in &o.listen {
        let l = TcpListener::bind(addr).map_err(|e| format!("bind {addr}: {e}"))?;
        let st = Arc::clone(&state);
        std::thread::spawn(move || {
            for conn in l.incoming().flatten() {
                let st = Arc::clone(&st);
                std::thread::spawn(move || {
                    let _ = serve(&conn, &st);
                });
            }
        });
    }
    eprintln!(
        "probe-exporter: tailing {} on {:?}",
        o.dir.display(),
        o.listen
    );
    loop {
        // All under the lock, so `/mark` sees either the old run or the new
        // one read, never a read in between.
        let mut st = state.lock().expect("state lock");
        let a = st.sent.read();
        // Nothing of recv.log is judged before the run (and its marks) is
        // known, so a replayed mark meets the state it was accepted against.
        let b = if st.sent.run.is_some() {
            st.recv.read()
        } else {
            Vec::new()
        };
        // Checked after the read: lines read from a file that replaced the
        // one read are dropped with the rest.
        if st.sent.replaced() || st.recv.replaced() {
            eprintln!("probe-exporter: a log was replaced: a new run, starting over");
            st.reset(o);
        } else {
            if st.run.is_none()
                && let Some(run) = st.sent.run.clone()
            {
                let text = std::fs::read_to_string(&st.marks).unwrap_or_default();
                for (dst, op, t) in read_marks(&text, &run)? {
                    let _ = st.live.mark(&dst, op, t);
                }
                eprintln!("probe-exporter: run {run}");
                st.run = Some(run);
            }
            for l in a {
                if st.live.sent_line(&l).is_err() {
                    st.errors += 1;
                }
            }
            for l in b {
                if st.live.recv_line(&l).is_err() {
                    st.errors += 1;
                }
            }
        }
        st.live.advance();
        drop(st);
        std::thread::sleep(o.poll);
    }
}

fn reply(mut c: &TcpStream, code: u16, ctype: &str, body: &str) -> std::io::Result<()> {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    };
    write!(
        c,
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// Accepts a mark: admitted, then persisted, then applied; a mark that is
/// not persisted is not applied. It is accepted only for the run `sent.log`
/// holds when it is checked, before the write and again after it: if the
/// file is not (or no longer) the run read, the answer is 503 and the poster
/// retries once the new run is read. Returns the HTTP status and body.
fn accept_mark(st: &mut State, dst: &str, op: Op, op_name: &str, t: f64) -> (u16, String) {
    const NOT_READ: &str = "the run sent.log holds is not read yet; retry\n";
    let Some(run) = st.current_run() else {
        return (503, NOT_READ.into());
    };
    match st.live.admit_mark(dst, t) {
        Err(MarkError::NotATarget) => (400, format!("{dst} is not a target\n")),
        Err(MarkError::Late) => (
            409,
            "late mark: posted more than --settle after its t\n".into(),
        ),
        Ok(()) => {
            let line = serde_json::json!({"run": run, "dst": dst, "op": op_name, "t": t});
            if let Err(e) = persist(&st.marks, &line.to_string()) {
                st.persist_failures += 1;
                return (500, format!("mark not kept ({e}); not applied\n"));
            }
            // Replaced while written: kept under a run that is gone, so
            // never judged; the poster retries for the new one.
            if st.current_run().as_deref() != Some(run.as_str()) {
                return (503, NOT_READ.into());
            }
            // Admitted under the same lock: accepted.
            let applied = st.live.mark(dst, op, t);
            debug_assert!(applied.is_ok());
            (200, "{\"ok\":true}\n".into())
        }
    }
}

fn serve(conn: &TcpStream, state: &Mutex<State>) -> std::io::Result<()> {
    conn.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut r = BufReader::new(conn);
    let mut first = String::new();
    r.read_line(&mut first)?;
    let mut len = 0_usize;
    loop {
        let mut h = String::new();
        if r.read_line(&mut h)? == 0 || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            len = v.trim().parse().unwrap_or(0);
        }
    }
    let mut parts = first.split_whitespace();
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    match (method, path) {
        ("GET", "/metrics") => {
            let st = state.lock().expect("state lock");
            let mut body = st.live.render(now());
            let _ = write!(
                body,
                "# HELP pv_lab_probe_log_errors_total Log lines that did not parse.\n# TYPE pv_lab_probe_log_errors_total counter\npv_lab_probe_log_errors_total {}\n# HELP pv_lab_probe_mark_persist_failures_total Marks refused because marks.log could not be written.\n# TYPE pv_lab_probe_mark_persist_failures_total counter\npv_lab_probe_mark_persist_failures_total {}\n",
                st.errors, st.persist_failures
            );
            drop(st);
            reply(conn, 200, "text/plain; version=0.0.4", &body)
        }
        ("GET", "/cycles") => {
            let since = query
                .split('&')
                .find_map(|kv| kv.strip_prefix("since="))
                .and_then(|v| v.parse().ok())
                .unwrap_or(0.0);
            let st = state.lock().expect("state lock");
            let body = serde_json::to_string(&st.live.cycles(since)).unwrap_or_default();
            drop(st);
            reply(conn, 200, "application/json", &body)
        }
        ("POST", "/mark") => {
            let mut body = vec![0; len.min(4096)];
            r.read_exact(&mut body)?;
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            let (Some(dst), Some(op_name), Some(t)) =
                (v["dst"].as_str(), v["op"].as_str(), v["t"].as_f64())
            else {
                return reply(conn, 400, "text/plain", "bad mark\n");
            };
            let Some(op) = parse_op(op_name) else {
                return reply(conn, 400, "text/plain", "bad mark\n");
            };
            let mut st = state.lock().expect("state lock");
            let (code, msg) = accept_mark(&mut st, dst, op, op_name, t);
            drop(st);
            let ctype = if code == 200 {
                "application/json"
            } else {
                "text/plain"
            };
            reply(conn, code, ctype, &msg)
        }
        _ => reply(conn, 404, "text/plain", "not found\n"),
    }
}
