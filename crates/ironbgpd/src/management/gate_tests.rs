//! Issue #651: a client that is denied may ask again at will. Every denial is
//! counted by reason, and the WARN lines are bounded.

use std::collections::BTreeMap;
use std::convert::Infallible;

use metrics_util::debugging::{DebugValue, DebuggingRecorder};
use tracing::Level;

use super::*;
use crate::daemon::mutants::{Mutant, activate};
use crate::log_capture::{Captured, Line, capture_all};

/// A service that no denied request may reach.
#[derive(Clone)]
struct Unreachable;

impl Service<http::Request<()>> for Unreachable {
    type Response = http::Response<Body>;
    type Error = Infallible;
    type Future = Ready<Result<Self::Response, Infallible>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<()>) -> Self::Future {
        panic!("{} was let through", request.uri())
    }
}

const WRITE: &str = "/ironbgp.v1.OriginationService/OriginateRoutes";

fn gate() -> AccessGate {
    let reader = ClientIdentity::dns("reader.example");
    let policy = AccessPolicy::new([reader], []).unwrap();
    AccessGate::new(Some(Arc::new(policy)), Lifecycle::default())
}

/// `requests` writes by the client named `name`, on a connection of its own.
async fn ask(gate: &AccessGate, name: Option<&'static str>, requests: usize) {
    let mut service = gate.layer(Unreachable);
    for _ in 0..requests {
        let mut request = http::Request::builder().uri(WRITE).body(()).unwrap();
        let identities = name.map(|name| [ClientIdentity::dns(name)].into());
        request.extensions_mut().insert(Client { identities });
        let response = service.call(request).await.unwrap();
        assert_ne!(response.headers()["grpc-status"], "0");
    }
}

fn warnings(captured: &Captured) -> Vec<Line> {
    let mut lines = captured.with_message("management request denied");
    lines.retain(|l| l.level == Level::WARN);
    lines
}

#[test]
fn denials_are_counted_by_reason_and_their_lines_bounded() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let (captured, _guard) = capture_all();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    metrics::with_local_recorder(&recorder, || {
        runtime.block_on(async {
            let gate = gate();
            ask(&gate, Some("stranger.example"), 500).await;
            ask(&gate, Some("stranger.example"), 500).await;
            // Other reasons are told of at once all the same.
            ask(&gate, None, 20).await;
            ask(&gate, Some("reader.example"), 30).await;
            tokio::time::advance(LogLimit::INTERVAL).await;
            ask(&gate, Some("stranger.example"), 1).await;
        });
    });

    let counts: BTreeMap<_, _> = snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .map(|(key, _, _, value)| {
            let key = key.key();
            assert_eq!(key.name(), "ironbgpd_management_requests_denied_total");
            let labels: Vec<_> = key.labels().map(|l| (l.key(), l.value())).collect();
            let [("reason", reason)] = labels[..] else {
                panic!("{labels:?}")
            };
            let DebugValue::Counter(n) = value else {
                panic!("not a counter")
            };
            (reason.to_owned(), n)
        })
        .collect();
    let expected = [
        ("unknown_client", 1001),
        ("no_certificate", 20),
        ("read_only", 30),
    ];
    let expected = expected.map(|(reason, n)| (reason.to_owned(), n));
    assert_eq!(counts, expected.into());

    let lines = warnings(&captured);
    let told: Vec<_> = lines
        .iter()
        .map(|l| ["client", "reason", "denied"].map(|f| l.field(f).unwrap()))
        .collect();
    assert_eq!(
        told,
        [
            ["[\"dns:stranger.example\"]", "UnknownClient", "1"],
            ["[]", "NoCertificate", "1"],
            ["[\"dns:reader.example\"]", "ReadOnly", "1"],
            ["[\"dns:stranger.example\"]", "UnknownClient", "1000"],
        ]
    );
    assert_eq!(lines[0].field("method"), Some(WRITE));
    // DEBUG has the others.
    let all = captured.with_message("management request denied");
    assert_eq!(all.len(), 1051);
}

/// The control: without the limiter, every denial writes a line.
#[tokio::test]
async fn negative_control_unbounded_lines_fail_the_check() {
    let _mutant = activate(Mutant::LinesUnbounded);
    let (captured, _guard) = capture_all();
    ask(&gate(), Some("stranger.example"), 100).await;
    assert_eq!(warnings(&captured).len(), 100);
}
