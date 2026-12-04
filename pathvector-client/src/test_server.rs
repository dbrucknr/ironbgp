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
