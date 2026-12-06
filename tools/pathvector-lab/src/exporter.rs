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
//!   is late, 400 if malformed or not a target, 503 before `sent.log` has a
//!   first line. A mark is accepted only once it is written and synced to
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
//! starts over from both logs. Lab only: no authentication.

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

/// New complete lines of a growing file.
struct Tail {
    path: PathBuf,
    pos: u64,
    partial: Vec<u8>,
    /// The file's first line (with its newline), once read.
    head: Option<Vec<u8>>,
}

enum Tailed {
    Lines(Vec<String>),
    /// Not the file that was being read: it shrank, or its first line is not
    /// the one read.
    NewRun,
}

impl Tail {
    fn new(path: PathBuf) -> Self {
        Tail {
            path,
            pos: 0,
            partial: Vec::new(),
            head: None,
        }
    }

    fn read(&mut self) -> Tailed {
        let Ok(mut f) = File::open(&self.path) else {
            return Tailed::Lines(Vec::new());
        };
        let len = f.metadata().map_or(0, |m| m.len());
        if len < self.pos {
            return Tailed::NewRun;
        }
        if let Some(head) = &self.head {
            let mut b = vec![0; head.len()];
            if f.read_exact(&mut b).is_err() || &b != head {
                return Tailed::NewRun;
            }
        }
        // At most CHUNK per read, so a long backlog (a restart) is taken in
        // steps and the lock is never held for long.
        let mut buf = Vec::new();
        if f.seek(SeekFrom::Start(self.pos)).is_err()
            || f.take(CHUNK).read_to_end(&mut buf).is_err()
        {
            return Tailed::Lines(Vec::new());
        }
        self.pos += buf.len() as u64;
        self.partial.extend_from_slice(&buf);
        let Some(end) = self.partial.iter().rposition(|&b| b == b'\n') else {
            return Tailed::Lines(Vec::new());
        };
        let rest = self.partial.split_off(end + 1);
        let whole = std::mem::replace(&mut self.partial, rest);
        if self.head.is_none() {
            // Nothing was taken before: `whole` starts the file.
            let n = whole.iter().position(|&b| b == b'\n').map_or(0, |n| n + 1);
            self.head = Some(whole[..n].to_vec());
        }
        let lines = String::from_utf8_lossy(&whole)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect();
        Tailed::Lines(lines)
    }

    fn run(&self) -> Option<String> {
        self.head
            .as_ref()
            .map(|h| run_id(&String::from_utf8_lossy(h)))
    }
}

struct State {
    live: Live,
    marks: PathBuf,
    /// The current run's id, once `sent.log` has a first line.
    run: Option<String>,
    errors: u64,
    persist_failures: u64,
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
    let mut sent = Tail::new(o.dir.join("sent.log"));
    let mut recv = Tail::new(o.dir.join("recv.log"));
    loop {
        let a = sent.read();
        let mut st = state.lock().expect("state lock");
        // Nothing of recv.log is judged before the run (and its marks) is
        // known, so a replayed mark meets the state it was accepted against.
        let b = if st.run.is_some() || sent.head.is_some() {
            recv.read()
        } else {
            Tailed::Lines(Vec::new())
        };
        if let (Tailed::Lines(a), Tailed::Lines(b)) = (a, b) {
            if st.run.is_none()
                && let Some(run) = sent.run()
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
        } else {
            eprintln!("probe-exporter: a log was replaced: a new run, starting over");
            st.live = Live::new(&o.pairs, o.settle);
            st.run = None;
            sent = Tail::new(o.dir.join("sent.log"));
            recv = Tail::new(o.dir.join("recv.log"));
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
/// not persisted is not applied. Returns the HTTP status and body.
fn accept_mark(st: &mut State, dst: &str, op: Op, op_name: &str, t: f64) -> (u16, String) {
    let Some(run) = st.run.clone() else {
        return (503, "no run yet: sent.log has no first line\n".into());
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
