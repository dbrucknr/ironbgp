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
//!   is late, 400 if malformed or not a target. Accepted marks are appended to
//!   `marks.log`, so `probe-judge` can judge the same run offline, and are
//!   replayed from it when the exporter restarts.
//!
//! A log that shrinks is a new run: the judgement starts over from both logs
//! (and `marks.log` is emptied). Lab only: no authentication.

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
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Bytes read from a log per step.
const CHUNK: u64 = 4 << 20;

/// New complete lines of a growing file.
struct Tail {
    path: PathBuf,
    pos: u64,
    partial: Vec<u8>,
}

enum Tailed {
    Lines(Vec<String>),
    Shrunk,
}

impl Tail {
    fn new(path: PathBuf) -> Self {
        Tail {
            path,
            pos: 0,
            partial: Vec::new(),
        }
    }

    fn read(&mut self) -> Tailed {
        let Ok(mut f) = File::open(&self.path) else {
            return Tailed::Lines(Vec::new());
        };
        let len = f.metadata().map_or(0, |m| m.len());
        if len < self.pos {
            return Tailed::Shrunk;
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
        let lines = String::from_utf8_lossy(&whole)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect();
        Tailed::Lines(lines)
    }
}

struct State {
    live: Live,
    marks: PathBuf,
    errors: u64,
}

fn parse_op(s: &str) -> Option<Op> {
    match s {
        "block" => Some(Op::Block),
        "unblock" => Some(Op::Unblock),
        _ => None,
    }
}

/// Reads `marks.log`: (dst, op, t) per line, in order.
///
/// # Errors
///
/// On a line that is not a mark.
pub fn read_marks(text: &str) -> Result<Vec<(String, Op, f64)>, String> {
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
        out.push((dst.to_string(), op, t));
    }
    Ok(out)
}

/// Runs the exporter until the process is killed.
///
/// # Errors
///
/// If a listener cannot be bound.
///
/// # Panics
///
/// If the state's lock is poisoned (a thread panicked holding it).
pub fn run(o: &Options) -> Result<(), String> {
    let marks = o.dir.join("marks.log");
    let mut live = Live::new(&o.pairs, o.settle);
    if let Ok(text) = std::fs::read_to_string(&marks) {
        for (dst, op, t) in read_marks(&text)? {
            let _ = live.mark(&dst, op, t);
        }
    }
    let state = Arc::new(Mutex::new(State {
        live,
        marks: marks.clone(),
        errors: 0,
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
        let (a, b) = (sent.read(), recv.read());
        let mut st = state.lock().expect("state lock");
        if let (Tailed::Lines(a), Tailed::Lines(b)) = (a, b) {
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
            eprintln!("probe-exporter: a log shrank: a new run, starting over");
            st.live = Live::new(&o.pairs, o.settle);
            let _ = File::create(&st.marks);
            sent = Tail::new(o.dir.join("sent.log"));
            recv = Tail::new(o.dir.join("recv.log"));
        }
        st.live.advance();
        drop(st);
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn reply(mut c: &TcpStream, code: u16, ctype: &str, body: &str) -> std::io::Result<()> {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        _ => "Error",
    };
    write!(
        c,
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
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
                "# HELP pv_lab_probe_log_errors_total Log lines that did not parse.\n# TYPE pv_lab_probe_log_errors_total counter\npv_lab_probe_log_errors_total {}\n",
                st.errors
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
            let (Some(dst), Some(op), Some(t)) = (
                v["dst"].as_str(),
                v["op"].as_str().and_then(parse_op),
                v["t"].as_f64(),
            ) else {
                return reply(conn, 400, "text/plain", "bad mark\n");
            };
            let mut st = state.lock().expect("state lock");
            match st.live.mark(dst, op, t) {
                Ok(()) => {
                    let line = serde_json::json!({"dst": dst, "op": v["op"], "t": t});
                    append(&st.marks, &line.to_string());
                    drop(st);
                    reply(conn, 200, "application/json", "{\"ok\":true}\n")
                }
                Err(MarkError::NotATarget) => {
                    drop(st);
                    reply(conn, 400, "text/plain", &format!("{dst} is not a target\n"))
                }
                Err(MarkError::Late) => {
                    drop(st);
                    reply(
                        conn,
                        409,
                        "text/plain",
                        "late mark: posted more than --settle after its t\n",
                    )
                }
            }
        }
        _ => reply(conn, 404, "text/plain", "not found\n"),
    }
}

fn append(path: &Path, line: &str) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{line}");
    }
}
