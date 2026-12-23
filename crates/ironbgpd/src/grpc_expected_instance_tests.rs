//! #644, ADR-100: a write that names another daemon process is refused whole,
//! and both watch streams name the process that serves them.
//!
//! The expectations come from the issue and the schema. The routes a refused
//! request must leave alone are a model the test keeps; the store's file is
//! compared byte for byte.

use std::sync::Arc;

use prost::Message as _;
use tokio::sync::{RwLock, mpsc};
use tokio_stream::StreamExt as _;
use tonic::{Code, Request, Status};

use super::batch_tests::{Model, as_model, limits, new_store, prefix, replayed, route, state};
use super::*;
use crate::daemon::mutants::{Mutant, activate};

/// The four requests that change routes.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Call {
    Originate,
    OriginateBatch,
    Withdraw,
    WithdrawBatch,
}

const CALLS: [Call; 4] = [
    Call::Originate,
    Call::OriginateBatch,
    Call::Withdraw,
    Call::WithdrawBatch,
];

/// What each request names: routes 0 (IPv4) and 3 (IPv6), both originated at
/// first, and 4 and 7, which are not. A batch is applied over several holds.
const NAMED: [u8; 4] = [0, 3, 4, 7];
const BEFORE: [u8; 4] = [0, 1, 2, 3];

impl Call {
    async fn send(
        self,
        service: &OriginationServiceImpl,
        expected: Option<&str>,
    ) -> Result<(), Status> {
        let expect_daemon_instance_id = expected.map(str::to_owned);
        match self {
            Self::Originate => service
                .originate_route(Request::new(OriginateRouteRequest {
                    expect_daemon_instance_id,
                    ..route(NAMED[0], 2)
                }))
                .await
                .map(drop),
            Self::OriginateBatch => service
                .originate_routes(Request::new(OriginateRoutesRequest {
                    routes: NAMED.iter().map(|&i| route(i, 2)).collect(),
                    expect_daemon_instance_id,
                }))
                .await
                .map(drop),
            Self::Withdraw => service
                .withdraw_originated_route(Request::new(WithdrawOriginatedRouteRequest {
                    prefix: prefix(NAMED[0]),
                    expect_daemon_instance_id,
                }))
                .await
                .map(drop),
            Self::WithdrawBatch => service
                .withdraw_originated_routes(Request::new(WithdrawOriginatedRoutesRequest {
                    prefixes: NAMED.iter().map(|&i| prefix(i)).collect(),
                    expect_daemon_instance_id,
                }))
                .await
                .map(drop),
        }
    }

    /// The routes once it is applied to `BEFORE`, each with MED 1.
    fn applied(self) -> Model {
        let mut model = before();
        match self {
            Self::Originate => drop(model.insert(prefix(NAMED[0]), 2)),
            Self::OriginateBatch => model.extend(NAMED.iter().map(|&i| (prefix(i), 2))),
            Self::Withdraw => drop(model.remove(&prefix(NAMED[0]))),
            Self::WithdrawBatch => model.retain(|p, _| !NAMED.iter().any(|&i| prefix(i) == *p)),
        }
        model
    }
}

fn before() -> Model {
    BEFORE.iter().map(|&i| (prefix(i), 1)).collect()
}

struct World {
    state: Arc<RwLock<DaemonState>>,
    service: OriginationServiceImpl,
    path: Option<std::path::PathBuf>,
    _dir: tempfile::TempDir,
}

impl World {
    /// A daemon that originates `BEFORE`, with a store or without.
    async fn new(with_store: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let state = state();
        let (path, store) = if with_store {
            let (path, store) = new_store(&dir);
            (Some(path), Some(store))
        } else {
            (None, None)
        };
        let service = OriginationServiceImpl {
            state: Arc::clone(&state),
            instance: state.read().await.instance_id.to_string(),
            holds: batch::Holds {
                limits: limits(1),
                ..batch::Holds::default()
            },
            store,
            limit: OriginatedLimit::unlimited(),
        };
        for i in BEFORE {
            let request = Request::new(route(i, 1));
            service.originate_route(request).await.unwrap();
        }
        Self {
            state,
            service,
            path,
            _dir: dir,
        }
    }

    fn file(&self) -> Option<Vec<u8>> {
        self.path.as_ref().map(|path| std::fs::read(path).unwrap())
    }

    /// The ID as a controller gets it.
    async fn listed_instance(&self) -> String {
        self.service
            .list_originated_routes(Request::new(ListOriginatedRoutesRequest::default()))
            .await
            .unwrap()
            .into_inner()
            .daemon_instance_id
    }
}

/// The process a refusal says refused it, from the wire form of its details.
fn refused_by(status: &Status) -> Option<String> {
    let details = tonic_types::pb::Status::decode(status.details()).ok()?;
    let [detail] = &details.details[..] else {
        return None;
    };
    (detail.type_url == "type.googleapis.com/ironbgp.v1.WrongDaemonInstance").then(|| {
        proto::WrongDaemonInstance::decode(detail.value.as_slice())
            .unwrap()
            .daemon_instance_id
    })
}

/// What is wrong with how `call` for another process is answered.
async fn wrong_for_another_process(call: Call, with_store: bool) -> Vec<String> {
    let world = World::new(with_store).await;
    let file = world.file();
    let mut wrong = Vec::new();
    match call.send(&world.service, Some("another-process")).await {
        Ok(()) => wrong.push("accepted".to_owned()),
        Err(status) => {
            if status.code() != Code::FailedPrecondition {
                wrong.push(format!("refused with {status:?}"));
            }
            if refused_by(&status) != Some(world.listed_instance().await) {
                wrong.push(format!("this process is not in the detail: {status:?}"));
            }
        }
    }
    if as_model(&world.state).await != before() {
        wrong.push("the routes changed".to_owned());
    }
    if world.file() != file {
        wrong.push("the store's file changed".to_owned());
    }
    wrong
}

#[tokio::test]
async fn a_write_for_another_process_is_refused_whole() {
    for with_store in [false, true] {
        for call in CALLS {
            let wrong = wrong_for_another_process(call, with_store).await;
            assert!(wrong.is_empty(), "{call:?}, store {with_store}: {wrong:?}");
        }
    }
}

/// Negative control: a daemon that ignores the field, as one before #644 does.
#[tokio::test]
async fn without_the_check_a_write_for_another_process_is_applied() {
    let _mutant = activate(Mutant::ExpectedInstanceIgnored);
    for with_store in [false, true] {
        for call in CALLS {
            let wrong = wrong_for_another_process(call, with_store).await;
            let mut expected = vec!["accepted", "the routes changed"];
            if with_store {
                expected.push("the store's file changed");
            }
            assert_eq!(wrong, expected, "{call:?}, store {with_store}");
        }
    }
}

/// With this process's ID, and without one, a write does what it did before.
#[tokio::test]
async fn a_write_for_this_process_or_for_any_is_applied() {
    for with_store in [false, true] {
        for call in CALLS {
            for name_it in [true, false] {
                let world = World::new(with_store).await;
                let instance = world.listed_instance().await;
                call.send(&world.service, name_it.then_some(&*instance))
                    .await
                    .unwrap();
                let what = format!("{call:?}, store {with_store}, named {name_it}");
                assert_eq!(as_model(&world.state).await, call.applied(), "{what}");
                if let Some(path) = &world.path {
                    assert_eq!(replayed(path), call.applied(), "{what}");
                }
            }
        }
    }
}

/// An empty ID is a caller's mistake (a field never filled in). Taken for
/// "any process" it would switch the check off without a word.
#[tokio::test]
async fn an_empty_expectation_is_an_error() {
    for call in CALLS {
        let world = World::new(true).await;
        let file = world.file();
        let status = call.send(&world.service, Some("")).await.unwrap_err();
        assert_eq!(status.code(), Code::InvalidArgument, "{call:?}: {status:?}");
        assert_eq!(refused_by(&status), None, "{call:?}");
        assert_eq!(as_model(&world.state).await, before(), "{call:?}");
        assert_eq!(world.file(), file, "{call:?}");
    }
}

/// A batch names its process once. On an entry the field is refused, whatever
/// it says, and no entry is applied.
#[tokio::test]
async fn an_expectation_on_an_entry_of_a_batch_is_an_error() {
    let world = World::new(true).await;
    let file = world.file();
    let instance = world.listed_instance().await;
    for (on_batch, on_entry) in [
        (None, instance.as_str()),
        (Some(instance.as_str()), instance.as_str()),
        (None, "another-process"),
        (None, ""),
    ] {
        let status = world
            .service
            .originate_routes(Request::new(OriginateRoutesRequest {
                routes: vec![
                    route(4, 2),
                    OriginateRouteRequest {
                        expect_daemon_instance_id: Some(on_entry.to_owned()),
                        ..route(7, 2)
                    },
                ],
                expect_daemon_instance_id: on_batch.map(str::to_owned),
            }))
            .await
            .unwrap_err();
        assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
        assert!(status.message().contains("entry 1"), "{status:?}");
        assert!(status.message().contains(&prefix(7)), "{status:?}");
        assert_eq!(as_model(&world.state).await, before());
        assert_eq!(world.file(), file);
    }
}

/// A batch that the shutdown of the process it names cuts short is not refused
/// for its process: the answer says how much was applied, as without the field.
#[tokio::test]
async fn a_batch_for_this_process_that_a_shutdown_stops_says_how_much_it_applied() {
    let mut world = World::new(false).await;
    let lifecycle = crate::management::Lifecycle::default();
    let (between, mut paused) = mpsc::channel(1);
    world.service.holds = batch::Holds {
        limits: limits(1),
        lifecycle: lifecycle.clone(),
        between: Some(between),
        written: None,
    };
    let instance = world.listed_instance().await;
    let World { state, service, .. } = world;
    let call = async move { Call::OriginateBatch.send(&service, Some(&instance)).await };
    let stop = async {
        while let Some(pause) = paused.recv().await {
            use crate::shutdown::coordinator::Management as _;
            if pause.applied == 2 {
                lifecycle.refuse_mutations();
            }
            pause.resume.send(()).unwrap();
        }
    };
    let (answer, ()) = tokio::join!(call, stop);
    let status = answer.unwrap_err();
    assert_eq!(status.code(), Code::Unavailable, "{status:?}");
    assert!(
        status.message().contains("the first 2 of the 4"),
        "{status:?}"
    );
    let mut expected = before();
    expected.extend(NAMED[..2].iter().map(|&i| (prefix(i), 2)));
    assert_eq!(as_model(&state).await, expected);
}

/// `CompleteReplay` gives the same detail, so that a controller needs one way
/// to notice a restart.
#[tokio::test]
async fn a_replay_to_another_process_names_this_one() {
    let state = state();
    let instance = state.read().await.instance_id.to_string();
    let (cmd_tx, _commands) = mpsc::channel(1);
    let service = PeerServiceImpl {
        state,
        cmd_tx,
        stop_senders: Arc::default(),
    };
    let status = service
        .complete_replay(Request::new(CompleteReplayRequest {
            daemon_instance_id: "another-process".to_owned(),
        }))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::FailedPrecondition);
    assert_eq!(refused_by(&status), Some(instance));
}

// ── The streams ─────────────────────────────────────────────────────────────

/// Both streams name the process on their first event, whichever that is, and
/// on no other, and it is the process that `ListOriginatedRoutes` names.
#[tokio::test]
async fn the_first_event_of_a_watch_stream_names_the_process() {
    // The table, and which of it the watcher asks for. With the last, every
    // route is filtered out, so END_INITIAL comes first though there are some.
    for (routes, filter) in [(0, ""), (3, ""), (3, "local"), (3, "192.0.2.77")] {
        let state = state();
        let service = OriginationServiceImpl::new(Arc::clone(&state));
        for i in 0..routes {
            let request = Request::new(route(i, 1));
            service.originate_route(request).await.unwrap();
        }
        let instance = service
            .list_originated_routes(Request::new(ListOriginatedRoutesRequest::default()))
            .await
            .unwrap()
            .into_inner()
            .daemon_instance_id;
        assert!(!instance.is_empty());

        let rib = RibServiceImpl {
            state: Arc::clone(&state),
        };
        let mut stream = rib
            .watch_routes(Request::new(WatchRoutesRequest {
                peer_address: filter.to_owned(),
            }))
            .await
            .unwrap()
            .into_inner();
        let mut named = Vec::new();
        loop {
            let event = stream.next().await.unwrap().unwrap();
            let last = event.r#type == RouteEventType::EndInitial as i32;
            named.push(event.daemon_instance_id);
            if last {
                break;
            }
        }
        // A change after the snapshot.
        let request = Request::new(route(9, 1));
        service.originate_route(request).await.unwrap();
        named.push(stream.next().await.unwrap().unwrap().daemon_instance_id);

        let shown = if filter == "192.0.2.77" { 0 } else { routes };
        let mut expected = vec![String::new(); usize::from(shown) + 2];
        expected[0] = instance;
        assert_eq!(named, expected, "{routes} routes, filter {filter:?}");
    }
}

#[tokio::test]
async fn the_first_event_of_a_peer_stream_names_the_process() {
    for peers in [0, 1] {
        let state = state();
        if peers == 0 {
            let mut state = state.write().await;
            Arc::make_mut(&mut state.rib).peer_remote_as.clear();
        }
        let instance = state.read().await.instance_id.to_string();
        let (cmd_tx, _commands) = mpsc::channel(1);
        let service = PeerServiceImpl {
            state: Arc::clone(&state),
            cmd_tx,
            stop_senders: Arc::default(),
        };
        let mut stream = service
            .watch_peers(Request::new(WatchPeersRequest {}))
            .await
            .unwrap()
            .into_inner();
        let mut named = Vec::new();
        for _ in 0..=peers {
            named.push(stream.next().await.unwrap().unwrap().daemon_instance_id);
        }
        let mut expected = vec![String::new(); peers + 1];
        expected[0] = instance;
        assert_eq!(named, expected, "{peers} peers");
    }
}
