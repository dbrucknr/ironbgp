//! Issue #258, ADR-080: the per-route lines the origination API writes, and
//! the summary of what it changed.
//!
//! Expectations come from ADR-080, not from the code: one DEBUG line per
//! route an API call originates or withdraws, on `ironbgpd::route`, with
//! the route's prefix (canonical, RFC 4271 §4.3), next hop and family, written
//! after the call applied it; none at all unless that target is enabled at
//! DEBUG; and an INFO summary, at most once per interval, counting the routes
//! originated and the originated routes withdrawn.

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use tokio::sync::{RwLock, mpsc};
use tonic::Request;
use tracing::Level;
use tracing_subscriber::EnvFilter;

use super::*;
use crate::log_capture::{Line, capture};
use crate::route_log::{ROUTE_LOG_TARGET, RouteActivity, SUMMARY_INTERVAL};

fn state() -> Arc<RwLock<DaemonState>> {
    let cfg: crate::config::Config = toml::from_str(
        "[daemon]\nlocal_as = 64497\nbgp_id = \"192.0.2.254\"\n\
         [[peers]]\naddress = \"192.0.2.10\"\nremote_as = 64496\n",
    )
    .unwrap();
    let senders = cfg
        .peers
        .iter()
        .map(|p| (p.address, mpsc::channel(64).0))
        .collect();
    Arc::new(RwLock::new(DaemonState::new(
        64497,
        cfg.daemon.bgp_id,
        None,
        None,
        None,
        &cfg.peers,
        senders,
        vec![],
    )))
}

fn route(prefix: &str, next_hop: &str) -> OriginateRouteRequest {
    OriginateRouteRequest {
        prefix: prefix.into(),
        next_hop: next_hop.into(),
        ..OriginateRouteRequest::default()
    }
}

fn route_lines(lines: &[Line]) -> Vec<(String, Option<String>, String, String)> {
    lines
        .iter()
        .filter(|l| l.target == ROUTE_LOG_TARGET && l.level == Level::DEBUG)
        .map(|l| {
            (
                l.message.clone(),
                l.field("next_hop").map(str::to_owned),
                l.field("prefix").unwrap_or_default().to_owned(),
                l.field("afi").unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

fn line(
    message: &str,
    prefix: &str,
    next_hop: Option<&str>,
    afi: &str,
) -> (String, Option<String>, String, String) {
    (
        message.to_owned(),
        next_hop.map(str::to_owned),
        prefix.to_owned(),
        afi.to_owned(),
    )
}

/// Drives one call of each kind. The batch has a prefix with host bits set,
/// which the line names by its canonical spelling.
async fn drive(service: &OriginationServiceImpl) {
    service
        .originate_routes(Request::new(OriginateRoutesRequest {
            routes: vec![
                route("198.51.100.1/24", "192.0.2.1"),
                route("2001:db8:1::/48", "2001:db8::1"),
            ],
            expect_daemon_instance_id: None,
        }))
        .await
        .unwrap();
    service
        .originate_route(Request::new(route("203.0.113.0/24", "192.0.2.2")))
        .await
        .unwrap();
    service
        .withdraw_originated_routes(Request::new(WithdrawOriginatedRoutesRequest {
            prefixes: vec!["198.51.100.0/24".to_owned(), "2001:db8:1::/48".to_owned()],
            expect_daemon_instance_id: None,
        }))
        .await
        .unwrap();
    service
        .withdraw_originated_route(Request::new(WithdrawOriginatedRouteRequest {
            prefix: "203.0.113.0/24".to_owned(),
            expect_daemon_instance_id: None,
        }))
        .await
        .unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn each_route_originated_or_withdrawn_is_one_debug_line() {
    let state = state();
    let service = OriginationServiceImpl::new(Arc::clone(&state));
    let (captured, _guard) = capture(EnvFilter::new("warn,ironbgpd::route=debug"));

    drive(&service).await;

    assert_eq!(
        route_lines(&captured.lines()),
        [
            line(
                "route originated",
                "198.51.100.0/24",
                Some("192.0.2.1"),
                "ipv4"
            ),
            line(
                "route originated",
                "2001:db8:1::/48",
                Some("2001:db8::1"),
                "ipv6"
            ),
            line(
                "route originated",
                "203.0.113.0/24",
                Some("192.0.2.2"),
                "ipv4"
            ),
            line("route withdrawn", "198.51.100.0/24", None, "ipv4"),
            line("route withdrawn", "2001:db8:1::/48", None, "ipv6"),
            line("route withdrawn", "203.0.113.0/24", None, "ipv4"),
        ]
    );
}

/// The default filter and `RUST_LOG=info` write no per-route line.
#[tokio::test(flavor = "current_thread")]
async fn without_debug_on_the_route_target_no_route_line_is_written() {
    for filter in ["warn,ironbgpd::session=info,ironbgpd::route=info", "info"] {
        let state = state();
        let service = OriginationServiceImpl::new(Arc::clone(&state));
        let (captured, _guard) = capture(EnvFilter::new(filter));

        drive(&service).await;

        assert_eq!(route_lines(&captured.lines()), [], "{filter}");
    }
}

/// What the calls above add to the summary: three routes originated, all
/// three withdrawn; a withdrawal of a prefix not originated is not counted.
#[tokio::test(flavor = "current_thread")]
async fn the_api_calls_are_counted_for_the_summary() {
    let state = state();
    let service = OriginationServiceImpl::new(Arc::clone(&state));
    drive(&service).await;
    service
        .withdraw_originated_route(Request::new(WithdrawOriginatedRouteRequest {
            prefix: "192.0.2.128/25".to_owned(),
            expect_daemon_instance_id: None,
        }))
        .await
        .unwrap();

    let (captured, _guard) = capture(EnvFilter::new("ironbgpd::route=info"));
    let s = state.read().await;
    s.route_activity
        .summarize(Instant::now() + SUMMARY_INTERVAL, 0, 0)
        .expect("a summary is due")
        .log();
    let line = captured.one("originated routes changed");
    assert_eq!(line.field("originated_ipv4"), Some("2"));
    assert_eq!(line.field("originated_ipv6"), Some("1"));
    assert_eq!(line.field("withdrawn_ipv4"), Some("2"));
    assert_eq!(line.field("withdrawn_ipv6"), Some("1"));
}

fn summarize(activity: &RouteActivity, now: Instant, v4: usize, v6: usize) {
    if let Some(summary) = activity.summarize(now, v4, v6) {
        summary.log();
    }
}

/// At most one summary per interval, only when something changed, and each
/// change counted in exactly one summary.
#[test]
fn the_summary_is_at_most_once_per_interval_and_counts_each_change_once() {
    let t0 = Instant::now();
    let activity = RouteActivity::new(t0);
    let (captured, _guard) = capture(EnvFilter::new("ironbgpd::route=info"));

    activity.originated(false, 3);
    summarize(
        &activity,
        t0 + SUMMARY_INTERVAL.saturating_sub(Duration::from_millis(1)),
        3,
        0,
    );
    assert!(captured.lines().is_empty(), "a summary before the interval");

    summarize(&activity, t0 + SUMMARY_INTERVAL, 3, 0);
    let first = captured.one("originated routes changed");
    assert_eq!(first.level, Level::INFO);
    assert_eq!(first.target, ROUTE_LOG_TARGET);
    assert_eq!(first.field("originated_ipv4"), Some("3"));
    assert_eq!(first.field("withdrawn_ipv4"), Some("0"));
    assert_eq!(first.field("total_ipv4"), Some("3"));
    assert_eq!(first.field("seconds"), Some("10"));

    // Nothing changed: no line, however long.
    summarize(&activity, t0 + 10 * SUMMARY_INTERVAL, 3, 0);
    assert_eq!(captured.lines().len(), 1);

    // A change is reported once, then not again.
    activity.withdrawn(true, 2);
    activity.originated(true, 5);
    summarize(&activity, t0 + 11 * SUMMARY_INTERVAL, 3, 3);
    summarize(&activity, t0 + 13 * SUMMARY_INTERVAL, 3, 3);
    let lines = captured.with_message("originated routes changed");
    assert_eq!(lines.len(), 2, "{lines:#?}");
    assert_eq!(lines[1].field("originated_ipv6"), Some("5"));
    assert_eq!(lines[1].field("withdrawn_ipv6"), Some("2"));
    assert_eq!(lines[1].field("originated_ipv4"), Some("0"));
    assert_eq!(lines[1].field("total_ipv6"), Some("3"));
}

/// A change of any one kind is enough for a summary.
#[test]
fn a_change_of_any_kind_alone_is_summarized() {
    for (kind, changed) in [
        ("originated_ipv4", [1, 0, 0, 0]),
        ("originated_ipv6", [0, 1, 0, 0]),
        ("withdrawn_ipv4", [0, 0, 1, 0]),
        ("withdrawn_ipv6", [0, 0, 0, 1]),
    ] {
        let t0 = Instant::now();
        let activity = RouteActivity::new(t0);
        let (captured, _guard) = capture(EnvFilter::new("ironbgpd::route=info"));
        activity.originated(false, changed[0]);
        activity.originated(true, changed[1]);
        activity.withdrawn(false, changed[2]);
        activity.withdrawn(true, changed[3]);
        summarize(&activity, t0 + SUMMARY_INTERVAL, 0, 0);
        let line = captured.one("originated routes changed");
        assert_eq!(line.field(kind), Some("1"));
    }
}

/// Issue #258: the cost of the per-route lines at a full table, through the
/// daemon's own formatter, to a file. Run by hand, release build, under the
/// lab lock:
///
/// ```text
/// cargo test --release -p ironbgpd --bin ironbgpd -- --ignored \
///     per_route_lines_cost --nocapture --test-threads 1
/// ```
#[tokio::test(flavor = "current_thread")]
#[ignore = "a measurement, not a test"]
async fn per_route_lines_cost_at_a_full_table() {
    const ROUTES: u32 = 2_900_000;
    const BATCH: u32 = 100_000;
    let dir = tempfile::tempdir().unwrap();

    for lines_on in [false, true] {
        let path = dir.path().join(format!("log-{lines_on}"));
        let file = std::fs::File::create(&path).unwrap();
        let filter = if lines_on {
            "warn,ironbgpd::session=info,ironbgpd::route=debug"
        } else {
            "warn,ironbgpd::session=info,ironbgpd::route=info"
        };
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter(EnvFilter::new(filter))
            .with_ansi(false)
            .event_format(crate::log_output::PriorityPrefix::new(false))
            .with_writer(std::sync::Mutex::new(std::io::BufWriter::new(file)))
            .finish();
        crate::log_capture::guard_interest();
        let guard = tracing::subscriber::set_default(subscriber);

        let state = state();
        let service = OriginationServiceImpl::new(Arc::clone(&state));
        let started = Instant::now();
        let mut first = 0;
        while first < ROUTES {
            let routes = (first..first + BATCH)
                .map(|i| {
                    route(
                        &format!("{}/32", Ipv4Addr::from(0x0a00_0000 + i)),
                        "192.0.2.1",
                    )
                })
                .collect();
            service
                .originate_routes(Request::new(OriginateRoutesRequest {
                    routes,
                    expect_daemon_instance_id: None,
                }))
                .await
                .unwrap();
            first += BATCH;
        }
        let elapsed = started.elapsed();
        // The lines alone, without the daemon's work: formatting and writing.
        let emitting = Instant::now();
        if lines_on {
            crate::route_log::originated(
                false,
                (0..ROUTES).map(|i| {
                    (
                        format!("{}/32", Ipv4Addr::from(0x0a00_0000 + i)),
                        Some(ironbgp_types::NextHop::V4(Ipv4Addr::new(192, 0, 2, 1))),
                    )
                }),
            );
        }
        let emitted = emitting.elapsed();
        drop(guard);
        let bytes = std::fs::metadata(&path).unwrap().len();
        println!(
            "per-route lines {}: {ROUTES} routes in batches of {BATCH}: {:.2} s; \
             the lines alone again: {:.2} s; log {bytes} bytes",
            if lines_on { "on " } else { "off" },
            elapsed.as_secs_f64(),
            emitted.as_secs_f64(),
        );
    }
}
