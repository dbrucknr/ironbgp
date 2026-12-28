//! Watching the run: samples of the daemon and its process, reads of the
//! router's session, and the log as it grows. What they record is judged
//! after the run; what they notice while it goes on only saves evidence, or
//! stops a run whose results would mean nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;
use tokio::task::JoinSet;

use super::judge::{process_problems, session_problems};
use super::logs::{Count, Reviewed};
use super::plan::Plan;
use super::records::{self as rec, Sample, Writer};
use super::router::{COMMAND, Router};
use crate::exec::{now, run};

pub const METRICS: u16 = 9179;
pub const PROCMON: u16 = 9101;

/// GETs `/metrics` and returns the body.
///
/// # Errors
///
/// When there is no whole 200 answer within two seconds.
pub async fn scrape(ip: &str, port: u16) -> Result<String, String> {
    let get = async {
        let mut s = tokio::net::TcpStream::connect((ip, port)).await?;
        s.write_all(b"GET /metrics HTTP/1.0\r\nHost: soak\r\n\r\n")
            .await?;
        let mut b = Vec::new();
        s.read_to_end(&mut b).await?;
        Ok::<_, std::io::Error>(b)
    };
    let b = tokio::time::timeout(Duration::from_secs(2), get)
        .await
        .map_err(|_| format!("port {port}: no answer in 2 s"))?
        .map_err(|e| format!("port {port}: {e}"))?;
    body(&String::from_utf8_lossy(&b)).map_err(|e| format!("port {port}: {e}"))
}

fn body(answer: &str) -> Result<String, String> {
    let (head, body) = answer.split_once("\r\n\r\n").ok_or("no header")?;
    let status = head.lines().next().unwrap_or("");
    if status.split(' ').nth(1) != Some("200") {
        return Err(status.to_owned());
    }
    let length = head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.eq_ignore_ascii_case("content-length")
            .then(|| v.trim().parse::<usize>().ok())?
    });
    if length.is_some_and(|n| n != body.len()) {
        return Err(format!("{} octets of {length:?}", body.len()));
    }
    Ok(body.to_owned())
}

/// The metrics named in `keep`, summed over their labels.
///
/// # Errors
///
/// On a line that is not a metric.
pub fn metrics(text: &str, keep: &[&str]) -> Result<BTreeMap<String, f64>, String> {
    let mut out = BTreeMap::new();
    for l in text
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        let (series, value) = l.rsplit_once(' ').ok_or_else(|| format!("metric {l:?}"))?;
        let name = series.split('{').next().unwrap_or(series);
        if keep.contains(&name) {
            let v: f64 = value.parse().map_err(|_| format!("metric {l:?}"))?;
            *out.entry(name.to_owned()).or_insert(0.0) += v;
        }
    }
    Ok(out)
}

/// The value of one series, given as it is exposed.
#[must_use]
pub fn series(text: &str, series: &str) -> Option<f64> {
    text.lines()
        .find_map(|l| l.strip_prefix(series)?.strip_prefix(' ')?.parse().ok())
}

/// Files and bytes under `dir`.
pub(super) fn usage(dir: &Path) -> std::io::Result<(u64, Vec<String>)> {
    let (mut bytes, mut files) = (0, Vec::new());
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let m = match e.metadata() {
            Ok(m) => m,
            // Deleted since it was listed, as temporary files are.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let name = e.file_name().to_string_lossy().into_owned();
        if m.is_dir() {
            let (b, f) = usage(&e.path())?;
            bytes += b;
            files.extend(f.into_iter().map(|f| format!("{name}/{f}")));
        } else {
            bytes += m.len();
            files.push(name);
        }
    }
    Ok((bytes, files))
}

async fn sample(ip: &str, state: &Path, start: Instant) -> Sample {
    let mut s = Sample {
        t: now(),
        mono: start.elapsed().as_secs_f64(),
        ..Sample::default()
    };
    let (daemon, process) = tokio::join!(scrape(ip, METRICS), scrape(ip, PROCMON));
    let wanted: Vec<&str> = rec::DAEMON_NEEDED
        .iter()
        .chain(&rec::DAEMON_OPTIONAL)
        .copied()
        .collect();
    match daemon.and_then(|t| metrics(&t, &wanted)) {
        Ok(m) => s.daemon = m,
        Err(e) => s.errors.push(format!("ironbgpd {e}")),
    }
    match process.and_then(|t| metrics(&t, &rec::PROCESS_NEEDED)) {
        Ok(m) => s.process = m,
        Err(e) => s.errors.push(format!("procmon {e}")),
    }
    match usage(state) {
        Ok((b, f)) => (s.state_bytes, s.state_files) = (Some(b), f),
        Err(e) => s.errors.push(format!("state directory: {e}")),
    }
    s
}

/// Reads the log's whole lines from where the last read ended.
struct Tail {
    at: u64,
    part: Vec<u8>,
}

impl Tail {
    fn read(&mut self, path: &Path) -> std::io::Result<Vec<String>> {
        let mut f = std::fs::File::open(path)?;
        f.seek(SeekFrom::Start(self.at))?;
        self.at += f.read_to_end(&mut self.part)? as u64;
        let Some(end) = self.part.iter().rposition(|b| *b == b'\n') else {
            return Ok(Vec::new());
        };
        let rest = self.part.split_off(end + 1);
        let whole = std::mem::replace(&mut self.part, rest);
        Ok(String::from_utf8_lossy(&whole)
            .lines()
            .map(str::to_owned)
            .collect())
    }
}

pub struct Monitor {
    pub plan: Arc<Plan>,
    pub dir: std::path::PathBuf,
    /// The speaker's management address.
    pub ip: String,
    pub router: Arc<Router>,
    /// Every container the records need.
    pub containers: Vec<String>,
    pub reviewed: Vec<Reviewed>,
    /// Set to the reason to stop the run early.
    pub stop: Arc<watch::Sender<Option<String>>>,
    /// Set when the run is over and what follows is expected.
    pub done: Arc<AtomicBool>,
    /// Fault: the sampler pauses while this is set.
    pub pause: Arc<AtomicBool>,
    /// Diagnostics of a slow router that are still being read.
    pub reading: Mutex<JoinSet<()>>,
}

/// Longer than the diagnostics of a router that answers none of them take.
const DIAGNOSTICS: Duration = Duration::from_secs(6 * COMMAND.as_secs());

/// Waits for `tasks` to end, and ends those that have not after `within`.
/// Gives back how many those were.
async fn drain(mut tasks: JoinSet<()>, within: Duration) -> usize {
    let all = async { while tasks.join_next().await.is_some() {} };
    let _ = tokio::time::timeout(within, all).await;
    let left = tasks.len();
    tasks.shutdown().await;
    left
}

/// Writes one file of evidence.
fn save(dir: &Path, name: &str, text: &str) {
    if let Err(e) = std::fs::create_dir_all(dir).and_then(|()| std::fs::write(dir.join(name), text))
    {
        eprintln!("soak: evidence {name}: {e}");
    }
}

/// Asks the run to stop; the first reason stands.
fn ask_to_stop(stop: &watch::Sender<Option<String>>, why: String) {
    stop.send_if_modified(|s| {
        let first = s.is_none();
        if first {
            *s = Some(why);
        }
        first
    });
}

/// Runs one of the monitor's tasks. If it fails or panics, the run stops at
/// once: without it there is no record, and nothing watches the disk.
///
/// # Errors
///
/// When the task failed or panicked.
pub async fn watched(
    what: &'static str,
    stop: Arc<watch::Sender<Option<String>>>,
    task: impl Future<Output = Result<(), String>> + Send + 'static,
) -> Result<(), String> {
    let r = tokio::spawn(task)
        .await
        .unwrap_or_else(|e| Err(e.to_string()))
        .map_err(|e| format!("{what}: {e}"));
    if let Err(e) = &r {
        ask_to_stop(&stop, e.clone());
    }
    r
}

impl Monitor {
    fn stop_run(&self, why: String) {
        ask_to_stop(&self.stop, why);
    }

    /// Samples until `done`.
    ///
    /// # Errors
    ///
    /// When a record cannot be written.
    pub async fn samples(self: Arc<Self>) -> Result<(), String> {
        let l = &self.plan.limits;
        let mut out = Writer::create(&self.dir.join(rec::SAMPLES))?;
        let start = Instant::now();
        let mut tick = tokio::time::interval(Duration::from_secs_f64(self.plan.params.sample));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut tail = Tail {
            at: 0,
            part: Vec::new(),
        };
        let (mut log, mut saved) = (Count::default(), BTreeSet::new());
        let (mut good, mut n) = (now(), 0u64);
        while !self.done.load(Ordering::Relaxed) {
            tick.tick().await;
            if self.pause.load(Ordering::Relaxed) {
                good = now();
                continue;
            }
            let s = sample(&self.ip, &self.dir.join("state"), start).await;
            if self.done.load(Ordering::Relaxed) {
                break;
            }
            out.put(&s)?;
            if s.complete() {
                good = s.t;
            } else if s.t - good > l.sample_gap {
                self.stop_run(format!("no complete sample: {}", s.errors.join("; ")));
            }
            // What to keep evidence of, once for each kind.
            let mut seen: Vec<(String, String)> = Vec::new();
            for p in session_problems(&s) {
                seen.push(("session".into(), p));
            }
            for p in process_problems(&s) {
                if s.process.get(rec::FOUND).is_some_and(|n| *n < 1.0) {
                    self.stop_run("ironbgpd is gone".into());
                }
                seen.push(("process".into(), p));
            }
            for line in tail
                .read(&self.dir.join(rec::LOG))
                .map_err(|e| format!("{}: {e}", rec::LOG))?
            {
                log.line(&line);
            }
            for u in log.unexplained(&self.reviewed) {
                let kind = u.split_once(" of ").map_or(u.clone(), |x| x.1.to_owned());
                let kind = kind.split(" (").next().unwrap_or("log").to_owned();
                seen.push((kind, u));
            }
            for (kind, what) in seen {
                if saved.insert(kind) {
                    self.evidence(saved.len(), &what).await;
                }
            }
            n += 1;
            if n.is_multiple_of(10) {
                self.still_there().await;
            }
        }
        Ok(())
    }

    /// The containers run, and the disk limit holds.
    async fn still_there(&self) {
        let mut args = vec!["inspect", "-f", "{{.Name}} {{.State.Running}}"];
        args.extend(self.containers.iter().map(String::as_str));
        if let Ok(o) = run("docker", &args, Duration::from_secs(20)).await
            && let Some(gone) = o.stdout.lines().find(|l| !l.ends_with(" true"))
        {
            self.stop_run(format!("container {gone}"));
        }
        match usage(&self.dir) {
            Ok((b, _)) if b > self.plan.disk_limit => self.stop_run(format!(
                "the run directory holds {b} bytes, over the limit of {}",
                self.plan.disk_limit
            )),
            Ok(_) => {}
            Err(e) => self.stop_run(format!("the run directory's size: {e}")),
        }
    }

    /// Reads the router's session until `done`.
    ///
    /// # Errors
    ///
    /// When a record cannot be written.
    pub async fn reads(self: Arc<Self>) -> Result<(), String> {
        let mut out = Writer::create(&self.dir.join(rec::ROUTER))?;
        let mut tick = tokio::time::interval(Duration::from_secs_f64(self.plan.params.router_read));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        while !self.done.load(Ordering::Relaxed) {
            tick.tick().await;
            out.put(&self.router.session().await)?;
        }
        Ok(())
    }

    /// Waits until the evidence asked for is on disk: the router and the key
    /// to it must still be there.
    pub async fn evidence_read(&self) {
        let tasks = match self.reading.lock() {
            Ok(mut reading) => std::mem::take(&mut *reading),
            Err(_) => return,
        };
        let left = drain(tasks, DIAGNOSTICS).await;
        if left > 0 {
            eprintln!("soak: gave up on {left} reading(s) of the router's diagnostics");
        }
    }

    /// Saves what both ends say now.
    pub async fn evidence(&self, n: usize, what: &str) {
        eprintln!("soak: {what}; saving evidence");
        let dir = self.dir.join(format!("evidence/{n:02}"));
        let write = |name: &str, text: &str| save(&dir, name, text);
        write("what.txt", &format!("{:.6} {what}\n", now()));
        for (port, name) in [(METRICS, "metrics.txt"), (PROCMON, "procmon.txt")] {
            write(name, &scrape(&self.ip, port).await.unwrap_or_else(|e| e));
        }
        let (router, to) = (self.router.clone(), dir.clone());
        let diagnostics = async move {
            router.diagnostics(|name, text| save(&to, name, text)).await;
        };
        if self.router.answers_slowly() {
            // Not waited for here: the sampler calls this, and may not pause.
            // `evidence_read` does, before the lab goes.
            if let Ok(mut reading) = self.reading.lock() {
                reading.spawn(diagnostics);
            }
        } else {
            diagnostics.await;
        }
        let mut args = vec!["inspect"];
        args.extend(self.containers.iter().map(String::as_str));
        let inspect = run("docker", &args, Duration::from_secs(20)).await;
        write("containers.json", &inspect.map_or_else(|e| e, |o| o.stdout));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_are_summed_over_labels() {
        let text =
            "# HELP x y\nx_total{a=\"b c\"} 1\nx_total{a=\"d\"} 2.5\nx_total_more 9\ny 3\n\n";
        let m = metrics(text, &["x_total", "z"]).unwrap();
        assert_eq!(m, BTreeMap::from([("x_total".to_owned(), 3.5)]));
        assert_eq!(series(text, "x_total{a=\"d\"}"), Some(2.5));
        assert_eq!(series(text, "x_total{a=\"e\"}"), None);
        assert!(metrics("x_total one\n", &["x_total"]).is_err());
    }

    /// Evidence still being read when a run ends is waited for, and one that
    /// never ends does not hold the run up.
    #[tokio::test(start_paused = true)]
    async fn what_is_still_being_read_is_waited_for_up_to_a_limit() {
        let saved = Arc::new(AtomicBool::new(false));
        let mut tasks = JoinSet::new();
        let to = saved.clone();
        tasks.spawn(async move {
            tokio::time::sleep(Duration::from_secs(140)).await;
            to.store(true, Ordering::Relaxed);
        });
        assert_eq!(drain(tasks, DIAGNOSTICS).await, 0);
        assert!(saved.load(Ordering::Relaxed));

        let mut tasks = JoinSet::new();
        tasks.spawn(std::future::pending());
        assert_eq!(drain(tasks, DIAGNOSTICS).await, 1);
    }

    #[test]
    fn only_a_whole_200_answer_is_read() {
        let ok = "HTTP/1.0 200 OK\r\ncontent-length: 4\r\n\r\nx 1\n";
        assert_eq!(body(ok).unwrap(), "x 1\n");
        assert!(body(&ok[..ok.len() - 2]).is_err());
        assert!(body("HTTP/1.0 503 no\r\n\r\nx 1\n").is_err());
        assert!(body("").is_err());
    }

    #[tokio::test]
    async fn a_monitor_task_that_ends_badly_stops_the_run() {
        let (stop, stopped) = watch::channel(None);
        let stop = Arc::new(stop);
        watched("a", stop.clone(), async { Ok(()) }).await.unwrap();
        assert_eq!(*stopped.borrow(), None);
        let full = async { Err("disk full".to_owned()) };
        assert!(watched("b", stop.clone(), full).await.is_err());
        assert_eq!(stopped.borrow().as_deref(), Some("b: disk full"));
        // The first reason stands.
        let panics = async { panic!("a bug") };
        assert!(watched("c", stop.clone(), panics).await.is_err());
        assert_eq!(stopped.borrow().as_deref(), Some("b: disk full"));

        let (stop, stopped) = watch::channel(None);
        let panics = async { panic!("a bug") };
        assert!(watched("c", Arc::new(stop), panics).await.is_err());
        assert!(stopped.borrow().as_deref().unwrap().starts_with("c: "));
    }

    #[test]
    fn the_tail_gives_whole_lines_once() {
        let path = std::env::temp_dir().join(format!("soak-tail-{}", std::process::id()));
        std::fs::write(&path, "a\nb").unwrap();
        let mut t = Tail {
            at: 0,
            part: Vec::new(),
        };
        assert_eq!(t.read(&path).unwrap(), ["a"]);
        std::fs::write(&path, "a\nbc\nd\n").unwrap();
        assert_eq!(t.read(&path).unwrap(), ["bc", "d"]);
        assert!(t.read(&path).unwrap().is_empty());
        std::fs::remove_file(&path).unwrap();
    }
}
