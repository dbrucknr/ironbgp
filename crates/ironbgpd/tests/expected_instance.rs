//! #644, ADR-100: a controller whose connection outlives the daemon process
//! notices the restart, by its next write or by its watch streams.
//!
//! The controller's channel goes through a relay that the test owns, at one
//! address for the whole test, and the relay passes each connection on to the
//! daemon that runs now. So the channel reconnects by itself, as it does to a
//! daemon that comes back on its own port, and no port has to be free twice.

mod common;

use std::sync::{
    Arc,
    atomic::{AtomicU16, Ordering},
};
use std::time::Duration;

use common::*;
use futures::StreamExt as _;
use ironbgp_client::{
    BoxStream, DaemonClient as _, IronbgpClient,
    error::ClientError,
    types::{DaemonInstanceId, PeerEvent, RouteEvent},
};
use tokio::net::{TcpListener, TcpStream};

/// A client whose connections go to whichever daemon `port` names.
async fn controller(port: &Arc<AtomicU16>) -> IronbgpClient {
    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = relay.local_addr().unwrap();
    let port = Arc::clone(port);
    tokio::spawn(async move {
        while let Ok((mut near, _)) = relay.accept().await {
            let daemon = ("127.0.0.1", port.load(Ordering::SeqCst));
            tokio::spawn(async move {
                // A daemon that is gone ends the client's connection too.
                if let Ok(mut far) = TcpStream::connect(daemon).await {
                    let _ = tokio::io::copy_bidirectional(&mut near, &mut far).await;
                }
            });
        }
    });
    IronbgpClient::connect(format!("http://{address}")).unwrap()
}

/// Calls until the connection works again: a channel reports the connection it
/// lost once before it makes another. Any answer of a daemon ends this.
async fn answered<T>(
    mut call: impl AsyncFnMut() -> Result<T, ClientError>,
) -> Result<T, ClientError> {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            match call().await {
                // No daemon of these tests answers with either: what the
                // channel says of a connection that broke or was refused.
                Err(ClientError::Rpc(s))
                    if matches!(s.code(), tonic::Code::Unavailable | tonic::Code::Unknown) =>
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                answer => return answer,
            }
        }
    })
    .await
    .expect("liveness: no daemon answered")
}

/// A controller's next write after a restart is refused, with the new process
/// named, and nothing of it is applied; the same write without the expectation
/// is accepted, which is what hides the restart.
#[tokio::test]
async fn after_a_restart_a_write_for_the_old_process_is_refused() {
    let peer = FakePeer::bind().await;
    let site = Site::new(peer.table(""));
    let mut daemon = site.start().await;
    let port = Arc::new(AtomicU16::new(daemon.grpc_port));
    let mut client = controller(&port).await;

    let old = daemon.originated().await.0;
    client.expect_daemon_instance(Some(old.clone()));
    client
        .originate_route(route("198.51.100.0/24"))
        .await
        .unwrap();
    client
        .originate_routes(vec![route("203.0.113.0/24"), route("2001:db8::/32")])
        .await
        .unwrap();
    assert_eq!(daemon.originated().await.1.len(), 3);
    daemon.kill();

    let mut daemon = site.start().await;
    port.store(daemon.grpc_port, Ordering::SeqCst);
    let new = daemon.originated().await.0;
    assert_ne!(new, old);

    // One of the routes it had, and one it had not: the controller does not
    // know that the others are gone.
    let error = answered(async || client.originate_route(route("198.51.100.0/24")).await)
        .await
        .unwrap_err();
    assert_eq!(
        error.wrong_daemon_instance(),
        Some(new.clone()),
        "{error:?}"
    );
    let batch = || vec![route("203.0.113.0/24"), route("192.0.2.128/25")];
    let error = client.originate_routes(batch()).await.unwrap_err();
    assert_eq!(
        error.wrong_daemon_instance(),
        Some(new.clone()),
        "{error:?}"
    );
    let error = client
        .withdraw_originated_route("198.51.100.0/24")
        .await
        .unwrap_err();
    assert_eq!(
        error.wrong_daemon_instance(),
        Some(new.clone()),
        "{error:?}"
    );
    let error = client
        .withdraw_originated_routes(vec!["198.51.100.0/24".to_owned()])
        .await
        .unwrap_err();
    assert_eq!(
        error.wrong_daemon_instance(),
        Some(new.clone()),
        "{error:?}"
    );
    assert_eq!(daemon.originated().await, (new.clone(), vec![]));
    // The same refusal from `CompleteReplay`.
    let error = client.complete_replay(&old).await.unwrap_err();
    assert_eq!(
        error.wrong_daemon_instance(),
        Some(new.clone()),
        "{error:?}"
    );

    client.expect_daemon_instance(None);
    client.originate_routes(batch()).await.unwrap();
    assert_eq!(daemon.originated().await.1.len(), 2);
    // And for the new process by name.
    client.expect_daemon_instance(Some(new));
    client
        .originate_route(route("198.51.100.0/24"))
        .await
        .unwrap();
    assert_eq!(daemon.originated().await.1.len(), 3);
}

/// Another FAILED_PRECONDITION of the same call: the caller can tell.
#[tokio::test]
async fn an_exact_next_hop_that_is_refused_is_not_taken_for_a_restart() {
    let peer = FakePeer::bind().await;
    let site = Site::new(peer.table("export_default = \"accept\""));
    let mut daemon = site.start().await;
    let mut session = peer.accept().await;
    session.initial_update().await;
    let instance = daemon.originated().await.0;
    daemon.client.expect_daemon_instance(Some(instance));
    let mut exact = route("198.51.100.0/24");
    exact.next_hop_requirement = ironbgp_client::types::NextHopRequirement::Exact;
    let error = daemon.client.originate_route(exact).await.unwrap_err();
    assert!(
        matches!(&error, ClientError::Rpc(s) if s.code() == tonic::Code::FailedPrecondition),
        "{error:?}"
    );
    assert_eq!(error.wrong_daemon_instance(), None);
}

/// The first event of each stream.
async fn first_events(
    client: &mut IronbgpClient,
) -> (
    (DaemonInstanceId, BoxStream<RouteEvent>),
    (DaemonInstanceId, BoxStream<PeerEvent>),
) {
    let mut routes = answered(async || client.watch_routes(Some("local")).await)
        .await
        .unwrap();
    let mut peers = client.watch_peers().await.unwrap();
    let route_event = routes.next().await.unwrap().unwrap();
    let peer_event = peers.next().await.unwrap().unwrap();
    let (RouteEvent::Instance(by_routes), PeerEvent::Instance(by_peers)) =
        (route_event, peer_event)
    else {
        panic!("a stream did not begin with its process");
    };
    ((by_routes, routes), (by_peers, peers))
}

/// Reads to the end: a status, or the end of the stream.
async fn ends<E>(mut stream: BoxStream<E>) {
    tokio::time::timeout(TIMEOUT, async {
        while let Some(Ok(_)) = stream.next().await {}
    })
    .await
    .expect("liveness: the stream of a dead daemon did not end");
}

/// A watching controller: its streams end with the process, and the ones it
/// opens next name another, also where the table is empty and there is nothing
/// else to notice.
#[tokio::test]
async fn after_a_restart_a_watch_stream_names_another_process() {
    let peer = FakePeer::bind().await;
    let site = Site::new(peer.table(""));
    let mut daemon = site.start().await;
    let port = Arc::new(AtomicU16::new(daemon.grpc_port));
    let mut client = controller(&port).await;

    let ((by_routes, routes), (by_peers, peers)) = first_events(&mut client).await;
    let old = daemon.originated().await.0;
    assert_eq!((&by_routes, &by_peers), (&old, &old));
    daemon.kill();
    ends(routes).await;
    ends(peers).await;

    let mut daemon = site.start().await;
    port.store(daemon.grpc_port, Ordering::SeqCst);
    let ((by_routes, _routes), (by_peers, _peers)) = first_events(&mut client).await;
    let new = daemon.originated().await.0;
    assert_eq!((&by_routes, &by_peers), (&new, &new));
    assert_ne!(new, old);
}
