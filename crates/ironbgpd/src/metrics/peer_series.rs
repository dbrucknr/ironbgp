//! The daemon's metrics recorder: a peer's series exist while the peer is
//! configured, and no longer (issue #243).
//!
//! The Prometheus exporter has no way to remove a series, only a timeout that
//! would take the quiet series of a live peer too. So every series with a
//! `peer` label goes to an exporter of that peer's own, whichever crate
//! records it, and removing the peer drops that exporter. Nothing has to list
//! the per-peer metrics, so a new one cannot be forgotten.
//!
//! A series is accepted only for a configured peer. What a connection still
//! draining, or a task that holds a handle, records after the removal goes
//! nowhere, so it cannot bring the peer back, and a peer added again starts
//! from nothing.
//!
//! Peers are told apart by address alone, so a task that outlives its peer has
//! to take its handles before the removal: looked up afterwards, they could be
//! those of the peer added again (`ironbgp-session`'s close drain does so).

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::net::IpAddr;
use std::sync::{Arc, OnceLock, PoisonError, RwLock};

use metrics::{Counter, Gauge, Histogram, Key, KeyName, Metadata, Recorder, SharedString, Unit};
use metrics_exporter_prometheus::{BuildError, PrometheusHandle, PrometheusRecorder};

/// The label whose value is the peer's address, without a port.
const PEER_LABEL: &str = "peer";

/// The recorder [`install`] installed, for peers to be added to and removed
/// from.
static INSTALLED: OnceLock<PeerSeries> = OnceLock::new();

/// Installs `series` as the process's recorder.
pub(super) fn install(series: &PeerSeries) -> Result<(), String> {
    metrics::set_global_recorder(series.clone()).map_err(|e| e.to_string())?;
    // Unset until now: only one recorder can be installed.
    let _ = INSTALLED.set(series.clone());
    Ok(())
}

/// Accepts series of `peer` from now on.
pub(super) fn add_peer(peer: IpAddr) {
    if let Some(series) = INSTALLED.get() {
        series.add_peer(peer);
    }
}

/// Drops every series of `peer`.
pub(super) fn remove_peer(peer: IpAddr) {
    if let Some(series) = INSTALLED.get() {
        series.remove_peer(peer);
    }
}

#[derive(Clone)]
pub(super) struct PeerSeries {
    inner: Arc<Inner>,
}

struct Inner {
    /// The series without a peer.
    daemon: PrometheusRecorder,
    peers: RwLock<Peers>,
    /// Makes an exporter: the same buckets for all.
    build: fn() -> Result<PrometheusRecorder, BuildError>,
}

#[derive(Default)]
struct Peers {
    /// The series of each configured peer, by the label's value.
    exporters: HashMap<String, PrometheusRecorder>,
    /// Every description so far, for the exporters still to be made. They are
    /// constants of the program's, so their number is bounded.
    descriptions: Vec<Description>,
}

/// What a `describe_*` call gave, for one exporter after another.
struct Description {
    describe: fn(&PrometheusRecorder, KeyName, Option<Unit>, SharedString),
    key: KeyName,
    unit: Option<Unit>,
    text: SharedString,
}

impl Description {
    fn give(&self, exporter: &PrometheusRecorder) {
        (self.describe)(exporter, self.key.clone(), self.unit, self.text.clone());
    }
}

impl PeerSeries {
    pub(super) fn new(
        build: fn() -> Result<PrometheusRecorder, BuildError>,
    ) -> Result<Self, BuildError> {
        Ok(Self {
            inner: Arc::new(Inner {
                daemon: build()?,
                peers: RwLock::default(),
                build,
            }),
        })
    }

    /// Accepts series of `peer`. A peer that is there keeps what it has.
    pub(super) fn add_peer(&self, peer: IpAddr) {
        let mut peers = self
            .inner
            .peers
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let Peers {
            exporters,
            descriptions,
        } = &mut *peers;
        if let std::collections::hash_map::Entry::Vacant(entry) = exporters.entry(peer.to_string())
        {
            match (self.inner.build)() {
                Ok(exporter) => {
                    for description in descriptions.iter() {
                        description.give(&exporter);
                    }
                    entry.insert(exporter);
                }
                // The same build has worked for `daemon`.
                Err(error) => tracing::error!(%peer, %error, "no metrics for the peer"),
            }
        }
    }

    pub(super) fn remove_peer(&self, peer: IpAddr) {
        self.inner
            .peers
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .exporters
            .remove(&peer.to_string());
    }

    /// Describes a metric in every exporter, those still to be made included.
    fn describe(&self, description: Description) {
        let mut peers = self
            .inner
            .peers
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        description.give(&self.inner.daemon);
        for exporter in peers.exporters.values() {
            description.give(exporter);
        }
        peers.descriptions.push(description);
    }

    /// Runs `register` on the exporter `key` belongs to; `None` for a peer that
    /// is not configured.
    fn of<T>(&self, key: &Key, register: impl FnOnce(&PrometheusRecorder) -> T) -> Option<T> {
        let Some(peer) = key.labels().find(|label| label.key() == PEER_LABEL) else {
            return Some(register(&self.inner.daemon));
        };
        // Anything else would never match a configured peer.
        debug_assert!(
            peer.value()
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.to_string() == peer.value()),
            "{}: the `peer` label is the peer's address alone, not {:?}",
            key.name(),
            peer.value()
        );
        let peers = self
            .inner
            .peers
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        peers.exporters.get(peer.value()).map(register)
    }

    /// Every exporter's handle, the daemon's own first. Rendering and upkeep
    /// work on these with the lock released: `remove_peer` waits for the lock
    /// while it holds the daemon's state, and must not wait for a scrape.
    fn handles(&self) -> Vec<PrometheusHandle> {
        let peers = self
            .inner
            .peers
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        std::iter::once(&self.inner.daemon)
            .chain(peers.exporters.values())
            .map(PrometheusRecorder::handle)
            .collect()
    }

    /// Every series, in the Prometheus text format, which wants all samples of
    /// a metric in one group.
    pub(super) fn render(&self) -> String {
        let mut metrics = BTreeMap::new();
        for exporter in self.handles() {
            merge(&mut metrics, &exporter.render());
        }
        let mut output = String::new();
        for (kind, Group { help, samples }) in metrics {
            let _ = writeln!(output, "{help}{kind}{samples}");
        }
        output
    }

    /// Drains what the histograms have collected.
    pub(super) fn run_upkeep(&self) {
        for exporter in self.handles() {
            exporter.run_upkeep();
        }
    }
}

/// One metric's part of the output.
#[derive(Default)]
struct Group {
    help: String,
    samples: String,
}

/// Adds the metrics of one exporter's `rendered` text to `metrics`, by their
/// `# TYPE` line, which holds the name and may be there only once. The exporter
/// ends each metric with an empty line, and escapes a line break in a label's
/// value or a description.
fn merge(metrics: &mut BTreeMap<String, Group>, rendered: &str) {
    for metric in rendered.split("\n\n").filter(|m| !m.trim().is_empty()) {
        let mut kind = String::new();
        let mut group = Group::default();
        for line in metric.lines() {
            let part = if line.starts_with("# TYPE ") {
                &mut kind
            } else if line.starts_with('#') {
                &mut group.help
            } else {
                &mut group.samples
            };
            part.push_str(line);
            part.push('\n');
        }
        let merged = metrics.entry(kind).or_default();
        merged.samples.push_str(&group.samples);
        if merged.help.is_empty() {
            merged.help = group.help;
        }
    }
}

impl Recorder for PeerSeries {
    fn describe_counter(&self, key: KeyName, unit: Option<Unit>, description: SharedString) {
        self.describe(Description {
            describe: PrometheusRecorder::describe_counter,
            key,
            unit,
            text: description,
        });
    }

    fn describe_gauge(&self, key: KeyName, unit: Option<Unit>, description: SharedString) {
        self.describe(Description {
            describe: PrometheusRecorder::describe_gauge,
            key,
            unit,
            text: description,
        });
    }

    fn describe_histogram(&self, key: KeyName, unit: Option<Unit>, description: SharedString) {
        self.describe(Description {
            describe: PrometheusRecorder::describe_histogram,
            key,
            unit,
            text: description,
        });
    }

    fn register_counter(&self, key: &Key, metadata: &Metadata<'_>) -> Counter {
        self.of(key, |exporter| exporter.register_counter(key, metadata))
            .unwrap_or_else(Counter::noop)
    }

    fn register_gauge(&self, key: &Key, metadata: &Metadata<'_>) -> Gauge {
        self.of(key, |exporter| exporter.register_gauge(key, metadata))
            .unwrap_or_else(Gauge::noop)
    }

    fn register_histogram(&self, key: &Key, metadata: &Metadata<'_>) -> Histogram {
        self.of(key, |exporter| exporter.register_histogram(key, metadata))
            .unwrap_or_else(Histogram::noop)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;

    use super::*;

    const A: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1));
    const B: IpAddr = IpAddr::V6(std::net::Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1));

    fn series() -> PeerSeries {
        PeerSeries::new(super::super::recorder).unwrap()
    }

    fn record(peer: IpAddr) {
        metrics::counter!("t_total", "peer" => peer.to_string(), "reason" => "x").increment(1);
        metrics::gauge!("t_now", "peer" => peer.to_string()).set(5.0);
        metrics::histogram!("t_seconds", "peer" => peer.to_string()).record(0.002);
    }

    /// The samples, without the histogram's buckets.
    fn samples(series: &PeerSeries) -> BTreeSet<String> {
        series
            .render()
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.contains("_bucket"))
            .map(str::to_owned)
            .collect()
    }

    fn set(lines: &[&str]) -> BTreeSet<String> {
        lines.iter().map(ToString::to_string).collect()
    }

    /// A removed peer has no series, counters and histograms included; the
    /// other peer and the daemon keep theirs. Added again it starts from
    /// nothing.
    #[test]
    fn a_removed_peer_has_no_series_and_comes_back_without_old_values() {
        let series = series();
        series.add_peer(A);
        series.add_peer(B);
        metrics::with_local_recorder(&series, || {
            for _ in 0..3 {
                record(A);
            }
            record(B);
            metrics::gauge!("t_now").set(1.0);
        });
        let of_a = [
            "t_total{peer=\"192.0.2.1\",reason=\"x\"} 3",
            "t_now{peer=\"192.0.2.1\"} 5",
            "t_seconds_sum{peer=\"192.0.2.1\"} 0.006",
            "t_seconds_count{peer=\"192.0.2.1\"} 3",
        ];
        let others = [
            "t_total{peer=\"2001:db8::1\",reason=\"x\"} 1",
            "t_now{peer=\"2001:db8::1\"} 5",
            "t_seconds_sum{peer=\"2001:db8::1\"} 0.002",
            "t_seconds_count{peer=\"2001:db8::1\"} 1",
            "t_now 1",
        ];
        assert_eq!(samples(&series), &set(&of_a) | &set(&others));

        series.remove_peer(A);
        assert_eq!(samples(&series), set(&others));
        assert!(!series.render().contains("192.0.2.1"), "nor a bucket");

        series.add_peer(A);
        assert_eq!(samples(&series), set(&others), "none until it is set");
        metrics::with_local_recorder(&series, || record(A));
        assert!(samples(&series).contains("t_total{peer=\"192.0.2.1\",reason=\"x\"} 1"));
        assert!(samples(&series).contains("t_seconds_count{peer=\"192.0.2.1\"} 1"));
    }

    /// Neither a handle made before the removal nor a new event brings the
    /// series back, nor reaches the peer that is added again.
    #[test]
    fn what_comes_after_the_removal_goes_nowhere() {
        let series = series();
        series.add_peer(A);
        let (gauge, counter) = metrics::with_local_recorder(&series, || {
            (
                metrics::gauge!("t_now", "peer" => A.to_string()),
                metrics::counter!("t_total", "peer" => A.to_string()),
            )
        });
        gauge.set(1.0);
        series.remove_peer(A);
        gauge.set(2.0);
        counter.increment(1);
        metrics::with_local_recorder(&series, || record(A));
        assert_eq!(samples(&series), set(&[]));

        series.add_peer(A);
        gauge.set(3.0);
        counter.increment(1);
        assert_eq!(samples(&series), set(&[]));
    }

    /// Adding a peer that is there, as after its session task was replaced,
    /// loses nothing.
    #[test]
    fn adding_a_peer_twice_keeps_its_series() {
        let series = series();
        series.add_peer(A);
        metrics::with_local_recorder(&series, || record(A));
        let before = samples(&series);
        series.add_peer(A);
        assert_eq!(samples(&series), before);
    }

    /// The text format: "All lines for a given metric must be provided as one
    /// single group", and "Only one TYPE line may exist for a given metric
    /// name".
    #[test]
    fn a_metric_is_one_group_whoever_has_samples_of_it() {
        let series = series();
        series.add_peer(A);
        series.add_peer(B);
        metrics::with_local_recorder(&series, || {
            record(A);
            record(B);
            metrics::gauge!("t_now").set(1.0);
        });
        let text = series.render();
        let mut types = BTreeSet::new();
        let mut current = String::new();
        for line in text.lines().filter(|l| !l.is_empty()) {
            if let Some(rest) = line.strip_prefix("# TYPE ") {
                current = rest.split(' ').next().unwrap().to_owned();
                assert!(types.insert(current.clone()), "{current} twice:\n{text}");
            } else {
                assert!(line.starts_with(&current), "{line} under {current}");
            }
        }
        assert_eq!(
            types,
            set(&["t_now", "t_seconds", "t_total"]),
            "every metric has its type"
        );
    }

    /// A metric that has a description is one group too, with one HELP line,
    /// whether the peer was added before the description or after it. A line
    /// break in the description, and quotes in a label, stay escaped.
    #[test]
    fn a_described_metric_is_one_group_with_its_description() {
        let series = series();
        series.add_peer(A);
        metrics::with_local_recorder(&series, || {
            metrics::describe_gauge!("t_now", "first\n\nsecond");
            metrics::describe_counter!("t_total", "a counter");
            metrics::describe_histogram!("t_seconds", Unit::Seconds, "a time");
            series.add_peer(B);
            record(A);
            record(B);
            metrics::gauge!("t_now", "state" => "a \"b\"\n\nc").set(1.0);
        });
        let text = series.render();
        for (name, help) in [
            ("t_now", "first\\n\\nsecond"),
            ("t_total", "a counter"),
            ("t_seconds", "a time"),
        ] {
            let count = |line: String| text.lines().filter(|l| *l == line).count();
            assert_eq!(count(format!("# HELP {name} {help}")), 1, "{text}");
            assert_eq!(
                text.matches(&format!("# TYPE {name} ")).count(),
                1,
                "{text}"
            );
        }
        assert!(text.contains(r#"t_now{state="a \"b\"\n\nc"} 1"#), "{text}");
        for peer in [A, B] {
            assert!(
                text.contains(&format!("t_now{{peer=\"{peer}\"}} 5")),
                "{text}"
            );
            assert!(
                text.contains(&format!("t_seconds_count{{peer=\"{peer}\"}} 1")),
                "{text}"
            );
        }
    }

    /// Rendering works on handles taken before it: it needs no lock that
    /// adding or removing a peer waits for. What was taken may still show a
    /// peer removed since; the next scrape does not.
    #[test]
    fn a_scrape_does_not_hold_up_a_removal() {
        let series = series();
        series.add_peer(A);
        metrics::with_local_recorder(&series, || record(A));
        let scrape = series.handles();
        assert!(series.inner.peers.try_write().is_ok(), "still locked");
        series.remove_peer(A);
        assert!(scrape.iter().any(|e| e.render().contains("192.0.2.1")));
        assert!(!series.render().contains("192.0.2.1"));
    }

    /// The label is what ties a series to its peer. One under any other name
    /// would outlive the peer, so a new label name has to be added here, by
    /// someone who has made sure that it does not tell peers apart.
    #[test]
    fn no_other_label_can_name_a_peer() {
        const NOT_A_PEER: &[&str] = &[
            "action",
            "afi",
            "condition",
            "family",
            "kind",
            "listener",
            "method",
            "op",
            "reason",
            "result",
            "state",
            // A BMP station, from the configuration: as many as it has.
            "station",
            "table",
            "task",
            "type_code",
        ];
        let mut found = BTreeSet::new();
        for source in ["src", "../ironbgp-session/src"] {
            let root = Path::new(env!("CARGO_MANIFEST_DIR")).join(source);
            labels_in(&root, &mut found);
        }
        assert!(found.remove(PEER_LABEL), "the scan finds nothing");
        assert_eq!(found, set(NOT_A_PEER));
    }

    fn labels_in(dir: &Path, found: &mut BTreeSet<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if path.is_dir() {
                if name != "tests" {
                    labels_in(&path, found);
                }
            } else if path.extension().is_some_and(|e| e == "rs")
                && !name.ends_with("tests.rs")
                && !path.ends_with(file!().rsplit('/').next().unwrap())
            {
                let source = std::fs::read_to_string(&path).unwrap();
                for kind in ["counter!(", "gauge!(", "histogram!("] {
                    for call in source.split(kind).skip(1) {
                        found.extend(labels_of(call));
                    }
                }
            }
        }
    }

    /// The label names in a metric macro's arguments, at the start of `call`:
    /// what stands before each `=>`.
    fn labels_of(call: &str) -> Vec<String> {
        let mut depth = 1;
        let end = call
            .find(|c| {
                depth += match c {
                    '(' => 1,
                    ')' => -1,
                    _ => 0,
                };
                depth == 0
            })
            .expect("the macro's closing parenthesis");
        let arguments = &call[..end];
        let mut names: Vec<String> = arguments
            .split("=>")
            .map(|before| {
                let name = before.rsplit(',').next().unwrap();
                name.trim().trim_matches('"').to_owned()
            })
            .collect();
        // After the last `=>` is a value.
        names.pop();
        names
    }
}
