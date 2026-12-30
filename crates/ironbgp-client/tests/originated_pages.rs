//! `originated_routes` reads every page, and only pages from one daemon
//! process.

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
};

use ironbgp_client::{
    IronbgpClient, OriginatedPages,
    error::{ClientError, ConvertError},
    types::DaemonInstanceId,
};
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Request, Response, Status};

mod proto {
    // `dead_code`: a message that only a refusal carries is used by no RPC.
    #![allow(clippy::all, dead_code, unused_qualifications)]
    tonic::include_proto!("ironbgp.v1");
}

use proto::origination_service_server::{OriginationService, OriginationServiceServer};

/// One scripted page: (instance, prefix, next token).
type Page = (&'static str, &'static str, &'static str);

/// Answers each request for a page with the next scripted (instance, prefix,
/// next token), and records the tokens asked for.
#[derive(Clone, Default)]
struct Pages {
    script: Arc<Mutex<Vec<Page>>>,
    asked: Arc<Mutex<Vec<String>>>,
}

#[tonic::async_trait]
impl OriginationService for Pages {
    async fn list_originated_routes(
        &self,
        request: Request<proto::ListOriginatedRoutesRequest>,
    ) -> Result<Response<proto::ListOriginatedRoutesResponse>, Status> {
        let request = request.into_inner();
        assert!(request.page_size > 0, "the table must be read in pages");
        self.asked.lock().unwrap().push(request.page_token);
        let mut script = self.script.lock().unwrap();
        if script.is_empty() {
            return Err(Status::internal("script exhausted"));
        }
        let (instance, prefix, next) = script.remove(0);
        Ok(Response::new(proto::ListOriginatedRoutesResponse {
            routes: vec![proto::Route {
                prefix: prefix.to_owned(),
                peer_address: "local".to_owned(),
                peer_type: proto::PeerType::Unspecified as i32,
                ..Default::default()
            }],
            daemon_instance_id: instance.to_owned(),
            next_page_token: next.to_owned(),
        }))
    }

    async fn originate_route(
        &self,
        _: Request<proto::OriginateRouteRequest>,
    ) -> Result<Response<proto::OriginateRouteResponse>, Status> {
        Err(Status::unimplemented(""))
    }

    async fn originate_routes(
        &self,
        _: Request<proto::OriginateRoutesRequest>,
    ) -> Result<Response<proto::OriginateRoutesResponse>, Status> {
        Err(Status::unimplemented(""))
    }

    async fn withdraw_originated_route(
        &self,
        _: Request<proto::WithdrawOriginatedRouteRequest>,
    ) -> Result<Response<proto::WithdrawOriginatedRouteResponse>, Status> {
        Err(Status::unimplemented(""))
    }

    async fn withdraw_originated_routes(
        &self,
        _: Request<proto::WithdrawOriginatedRoutesRequest>,
    ) -> Result<Response<proto::WithdrawOriginatedRoutesResponse>, Status> {
        Err(Status::unimplemented(""))
    }

    async fn originate_urgent_routes(
        &self,
        request: Request<proto::OriginateRoutesRequest>,
    ) -> Result<Response<proto::OriginateRoutesResponse>, Status> {
        let _ = request;
        Err(Status::unimplemented(""))
    }

    async fn withdraw_urgent_routes(
        &self,
        request: Request<proto::WithdrawOriginatedRoutesRequest>,
    ) -> Result<Response<proto::WithdrawOriginatedRoutesResponse>, Status> {
        let _ = request;
        Err(Status::unimplemented(""))
    }

    async fn get_origination_limits(
        &self,
        _: Request<proto::GetOriginationLimitsRequest>,
    ) -> Result<Response<proto::GetOriginationLimitsResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn get_export_status(
        &self,
        _: Request<proto::GetExportStatusRequest>,
    ) -> Result<Response<proto::GetExportStatusResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
}

async fn serve(script: &[Page]) -> (IronbgpClient, Pages) {
    let pages = Pages::default();
    pages.script.lock().unwrap().extend_from_slice(script);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(OriginationServiceServer::new(pages.clone()))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    let client = IronbgpClient::connect(format!("http://{addr}")).unwrap();
    (client, pages)
}

fn prefixes(routes: &[ironbgp_client::types::Route]) -> Vec<&str> {
    routes.iter().map(|r| r.prefix.as_str()).collect()
}

#[tokio::test]
async fn every_page_is_read() {
    let (mut client, pages) =
        serve(&[("a", "10.0.0.0/8", "10.0.0.0/8"), ("a", "11.0.0.0/8", "")]).await;

    let listed = client.originated_routes().await.unwrap();

    assert_eq!(
        listed.daemon_instance_id,
        Some(DaemonInstanceId("a".into()))
    );
    assert_eq!(prefixes(&listed.routes), ["10.0.0.0/8", "11.0.0.0/8"]);
    assert_eq!(*pages.asked.lock().unwrap(), ["", "10.0.0.0/8"]);
}

/// Pages from two processes are not one inventory: the old process's routes
/// are gone.
#[tokio::test]
async fn a_restart_between_pages_starts_the_listing_again() {
    let (mut client, pages) = serve(&[
        ("a", "10.0.0.0/8", "10.0.0.0/8"),
        ("b", "11.0.0.0/8", ""),
        ("b", "12.0.0.0/8", ""),
    ])
    .await;

    let listed = client.originated_routes().await.unwrap();

    assert_eq!(
        listed.daemon_instance_id,
        Some(DaemonInstanceId("b".into()))
    );
    assert_eq!(prefixes(&listed.routes), ["12.0.0.0/8"]);
    assert_eq!(*pages.asked.lock().unwrap(), ["", "10.0.0.0/8", ""]);
}

#[tokio::test]
async fn a_daemon_that_keeps_restarting_is_an_error() {
    let flapping = [
        ("a", "10.0.0.0/8", "x"),
        ("b", "10.0.0.0/8", "x"),
        ("c", "10.0.0.0/8", "x"),
        ("d", "10.0.0.0/8", "x"),
        ("e", "10.0.0.0/8", "x"),
        ("f", "10.0.0.0/8", "x"),
    ];
    let (mut client, _) = serve(&flapping).await;

    let error = client.originated_routes().await.unwrap_err();

    assert!(
        matches!(&error, ClientError::Rpc(s) if s.code() == tonic::Code::Aborted),
        "{error}"
    );
}

/// Code written against the [`DaemonClient`] trait (a controller generic
/// over its client, for example) gets the same restart-safe inventory: the
/// trait method must not fall back to a single page or skip the instance
/// check.
///
/// [`DaemonClient`]: ironbgp_client::DaemonClient
#[tokio::test]
async fn the_trait_method_reads_every_page_of_one_process() {
    async fn via_trait<C: ironbgp_client::DaemonClient>(
        client: &mut C,
    ) -> Result<ironbgp_client::types::OriginatedRoutes, ClientError> {
        client.originated_routes().await
    }
    let (mut client, pages) = serve(&[
        ("a", "10.0.0.0/8", "10.0.0.0/8"),
        ("b", "11.0.0.0/8", ""),
        ("b", "12.0.0.0/8", ""),
    ])
    .await;

    let listed = via_trait(&mut client).await.unwrap();

    assert_eq!(
        listed.daemon_instance_id,
        Some(DaemonInstanceId("b".into()))
    );
    assert_eq!(prefixes(&listed.routes), ["12.0.0.0/8"]);
    assert_eq!(*pages.asked.lock().unwrap(), ["", "10.0.0.0/8", ""]);
}

/// A token that comes back would have the listing go round for ever (#115).
/// The reader stays where it was: asked again, it does not say that the
/// listing is complete.
#[tokio::test]
async fn a_listing_that_goes_round_fails() {
    let page = |next| ("a", "10.0.0.0/8", next);
    let round = [page("x"), page("y"), page("x"), page("x")];
    let repeated = |e: ClientError| {
        assert!(
            matches!(&e, ClientError::Convert(ConvertError::RepeatedPageToken(t)) if t == "x"),
            "{e}"
        );
    };

    let (mut client, pages) = serve(&round).await;
    repeated(client.originated_routes().await.unwrap_err());
    assert_eq!(*pages.asked.lock().unwrap(), ["", "x", "y"]);

    let (mut client, _) = serve(&round).await;
    let mut reader = OriginatedPages::new(&mut client, std::num::NonZeroU32::MIN);
    assert!(reader.next_page().await.unwrap().is_some());
    assert!(reader.next_page().await.unwrap().is_some());
    repeated(reader.next_page().await.unwrap_err());
    repeated(reader.next_page().await.unwrap_err());
}
