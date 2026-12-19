//! An in-process management server for testing programs that watch the daemon.
//!
//! [`spawn_quiet_watch_server`] answers `WatchPeers` and `WatchRoutes` with
//! streams that stay open and carry no events, as a daemon with no peers and
//! no routes does. Every other call is answered `UNIMPLEMENTED`.

use std::{net::SocketAddr, pin::Pin};

use futures::Stream;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Request, Response, Status};

use crate::proto::{
    self, PeerEvent, RouteEvent,
    peer_service_server::{PeerService, PeerServiceServer},
    rib_service_server::{RibService, RibServiceServer},
};

type Events<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

/// Binds a loopback port, serves the quiet watch server on it from a task of
/// the current Tokio runtime, and returns the address.
///
/// # Panics
///
/// Panics if no loopback port can be bound.
pub async fn spawn_quiet_watch_server() -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback port");
    let addr = listener.local_addr().expect("the bound address");
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(PeerServiceServer::new(Quiet))
            .add_service(RibServiceServer::new(Quiet))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    addr
}

struct Quiet;

fn unimplemented<T>() -> Result<Response<T>, Status> {
    Err(Status::unimplemented(
        "not served by the quiet watch server",
    ))
}

#[tonic::async_trait]
impl PeerService for Quiet {
    type WatchPeersStream = Events<PeerEvent>;

    async fn watch_peers(
        &self,
        _: Request<proto::WatchPeersRequest>,
    ) -> Result<Response<Self::WatchPeersStream>, Status> {
        Ok(Response::new(Box::pin(futures::stream::pending())))
    }

    async fn list_peers(
        &self,
        _: Request<proto::ListPeersRequest>,
    ) -> Result<Response<proto::ListPeersResponse>, Status> {
        unimplemented()
    }

    async fn get_peer(
        &self,
        _: Request<proto::GetPeerRequest>,
    ) -> Result<Response<proto::PeerState>, Status> {
        unimplemented()
    }

    async fn add_peer(
        &self,
        _: Request<proto::AddPeerRequest>,
    ) -> Result<Response<proto::AddPeerResponse>, Status> {
        unimplemented()
    }

    async fn remove_peer(
        &self,
        _: Request<proto::RemovePeerRequest>,
    ) -> Result<Response<proto::RemovePeerResponse>, Status> {
        unimplemented()
    }

    async fn complete_replay(
        &self,
        _: Request<proto::CompleteReplayRequest>,
    ) -> Result<Response<proto::CompleteReplayResponse>, Status> {
        unimplemented()
    }

    async fn soft_reset(
        &self,
        _: Request<proto::SoftResetRequest>,
    ) -> Result<Response<proto::SoftResetResponse>, Status> {
        unimplemented()
    }

    async fn start_peer(
        &self,
        _: Request<proto::StartPeerRequest>,
    ) -> Result<Response<proto::StartPeerResponse>, Status> {
        unimplemented()
    }
}

#[tonic::async_trait]
impl RibService for Quiet {
    type WatchRoutesStream = Events<RouteEvent>;

    async fn watch_routes(
        &self,
        _: Request<proto::WatchRoutesRequest>,
    ) -> Result<Response<Self::WatchRoutesStream>, Status> {
        Ok(Response::new(Box::pin(futures::stream::pending())))
    }

    async fn get_best_route(
        &self,
        _: Request<proto::GetBestRouteRequest>,
    ) -> Result<Response<proto::RouteResponse>, Status> {
        unimplemented()
    }

    async fn list_routes(
        &self,
        _: Request<proto::ListRoutesRequest>,
    ) -> Result<Response<proto::ListRoutesResponse>, Status> {
        unimplemented()
    }

    async fn list_candidates(
        &self,
        _: Request<proto::ListCandidatesRequest>,
    ) -> Result<Response<proto::ListRoutesResponse>, Status> {
        unimplemented()
    }
}

/// Binds a loopback port and serves a route service that answers only once
/// `open` reads `true`: `ListRoutes` with `routes` copies of one originated
/// route, and `WatchRoutes` with an endless stream of withdrawals. A test can
/// so make sure a program has nothing to write until the test has done
/// something first, such as closing the program's output. Every other call
/// is answered `UNIMPLEMENTED`.
///
/// # Panics
///
/// Panics if no loopback port can be bound.
pub async fn spawn_gated_route_server(
    routes: usize,
    open: tokio::sync::watch::Receiver<bool>,
) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback port");
    let addr = listener.local_addr().expect("the bound address");
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(RibServiceServer::new(Gated { routes, open }))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    addr
}

struct Gated {
    routes: usize,
    open: tokio::sync::watch::Receiver<bool>,
}

impl Gated {
    /// Waits until the gate is open. If the sender is dropped first, the
    /// call fails `UNAVAILABLE`.
    async fn opened(&self) -> Result<(), Status> {
        self.open
            .clone()
            .wait_for(|open| *open)
            .await
            .map(|_| ())
            .map_err(|_| Status::unavailable("the gate was dropped closed"))
    }
}

/// An originated route in a documentation prefix (RFC 5737).
fn originated_route() -> proto::Route {
    proto::Route {
        prefix: "192.0.2.0/24".into(),
        peer_address: "local".into(),
        next_hop: "192.0.2.1".into(),
        origin: proto::Origin::Igp.into(),
        ..Default::default()
    }
}

#[tonic::async_trait]
impl RibService for Gated {
    type WatchRoutesStream = Events<RouteEvent>;

    async fn watch_routes(
        &self,
        _: Request<proto::WatchRoutesRequest>,
    ) -> Result<Response<Self::WatchRoutesStream>, Status> {
        self.opened().await?;
        Ok(Response::new(Box::pin(futures::stream::repeat_with(
            || {
                Ok(RouteEvent {
                    r#type: proto::RouteEventType::Withdrawn.into(),
                    route: None,
                    withdrawn_prefix: Some("192.0.2.0/24".into()),
                    daemon_instance_id: String::new(),
                })
            },
        ))))
    }

    async fn get_best_route(
        &self,
        _: Request<proto::GetBestRouteRequest>,
    ) -> Result<Response<proto::RouteResponse>, Status> {
        unimplemented()
    }

    async fn list_routes(
        &self,
        _: Request<proto::ListRoutesRequest>,
    ) -> Result<Response<proto::ListRoutesResponse>, Status> {
        self.opened().await?;
        Ok(Response::new(proto::ListRoutesResponse {
            routes: vec![originated_route(); self.routes],
            next_page_token: String::new(),
        }))
    }

    async fn list_candidates(
        &self,
        _: Request<proto::ListCandidatesRequest>,
    ) -> Result<Response<proto::ListRoutesResponse>, Status> {
        unimplemented()
    }
}
