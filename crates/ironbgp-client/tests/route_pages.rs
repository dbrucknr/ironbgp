//! `list_routes` and `list_all_routes` return the whole table or an error,
//! whatever the size of its routes and whatever the daemon does (#115).

use std::sync::{Arc, Mutex};

use ironbgp_client::{
    DaemonClient as _, IronbgpClient,
    error::{ClientError, ConvertError},
};
use prost::Message as _;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Code, Request, Response, Status};

mod proto {
    // `dead_code`: a message that only a refusal carries is used by no RPC.
    #![allow(clippy::all, dead_code, unused_qualifications)]
    tonic::include_proto!("ironbgp.v1");
}

use proto::rib_service_server::{RibService, RibServiceServer};

/// The client's own limit on a response with routes.
const DECODE_LIMIT: usize = 8 << 20;

type Answer = dyn Fn(u32, &str) -> Result<proto::ListRoutesResponse, Status> + Send + Sync;

/// Answers `ListRoutes` from (`page_size`, `page_token`), and records them.
#[derive(Clone)]
struct Daemon {
    answer: Arc<Answer>,
    asked: Arc<Mutex<Vec<(u32, String)>>>,
}

#[tonic::async_trait]
impl RibService for Daemon {
    async fn list_routes(
        &self,
        request: Request<proto::ListRoutesRequest>,
    ) -> Result<Response<proto::ListRoutesResponse>, Status> {
        let r = request.into_inner();
        let answer = (self.answer)(r.page_size, &r.page_token);
        self.asked.lock().unwrap().push((r.page_size, r.page_token));
        answer.map(Response::new)
    }

    async fn get_best_route(
        &self,
        _: Request<proto::GetBestRouteRequest>,
    ) -> Result<Response<proto::RouteResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn list_candidates(
        &self,
        _: Request<proto::ListCandidatesRequest>,
    ) -> Result<Response<proto::ListRoutesResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    type WatchRoutesStream = futures::stream::Empty<Result<proto::RouteEvent, Status>>;

    async fn watch_routes(
        &self,
        _: Request<proto::WatchRoutesRequest>,
    ) -> Result<Response<Self::WatchRoutesStream>, Status> {
        Err(Status::unimplemented("not used"))
    }
}

async fn serve(
    answer: impl Fn(u32, &str) -> Result<proto::ListRoutesResponse, Status> + Send + Sync + 'static,
) -> (IronbgpClient, Daemon) {
    let daemon = Daemon {
        answer: Arc::new(answer),
        asked: Arc::default(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(RibServiceServer::new(daemon.clone()))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    let client = IronbgpClient::connect(format!("http://{addr}")).unwrap();
    (client, daemon)
}

fn prefix(i: usize) -> String {
    format!("10.{}.{}.{}/32", i >> 16, (i >> 8) & 255, i & 255)
}

fn route(i: usize, communities: usize) -> proto::Route {
    proto::Route {
        prefix: prefix(i),
        peer_address: "local".to_owned(),
        communities: vec![0xffff_0000; communities],
        ..Default::default()
    }
}

/// A daemon from before #115: pages counted in routes, and the token is the
/// index of the next one.
fn counted(
    table: Vec<proto::Route>,
) -> impl Fn(u32, &str) -> Result<proto::ListRoutesResponse, Status> {
    move |page_size, token| {
        let start: usize = if token.is_empty() {
            0
        } else {
            token.parse().unwrap()
        };
        let end = match page_size {
            0 => table.len(),
            n => table.len().min(start + n as usize),
        };
        Ok(proto::ListRoutesResponse {
            routes: table[start..end].to_vec(),
            next_page_token: if end < table.len() {
                end.to_string()
            } else {
                String::new()
            },
        })
    }
}

fn assert_whole(listed: &[ironbgp_client::types::Route], n: usize) {
    let listed: Vec<&str> = listed.iter().map(|r| r.prefix.as_str()).collect();
    let all: Vec<String> = (0..n).map(prefix).collect();
    assert_eq!(listed, all);
}

/// Both spellings of the call, whose contract is one.
async fn both(
    client: &mut IronbgpClient,
) -> [Result<Vec<ironbgp_client::types::Route>, ClientError>; 2] {
    [
        client.list_routes(None).await,
        client.list_all_routes(None).await,
    ]
}

/// The issue's case: 5,000 routes of 256 communities, one page of 6.6 MB to a
/// daemon that counts routes.
#[tokio::test]
async fn a_page_over_the_default_limit_is_read() {
    let table: Vec<_> = (0..5_000).map(|i| route(i, 256)).collect();
    let (mut client, _) = serve(counted(table)).await;
    for listed in both(&mut client).await {
        assert_whole(&listed.unwrap(), 5_000);
    }
}

/// Pages over the client's own limit are asked for again, smaller, from the
/// same place; the size that worked is kept.
#[tokio::test]
async fn a_page_over_the_clients_limit_is_asked_for_in_smaller_ones() {
    // 5 kB each: 5,000 are 25 MB, 2,500 are 12.6 MB, 1,250 are 6.3 MB.
    let table: Vec<_> = (0..6_000).map(|i| route(i, 1_000)).collect();
    let (mut client, daemon) = serve(counted(table)).await;

    assert_whole(&client.list_all_routes(None).await.unwrap(), 6_000);

    let asked = daemon.asked.lock().unwrap().clone();
    let asked: Vec<(u32, &str)> = asked.iter().map(|(n, t)| (*n, t.as_str())).collect();
    assert_eq!(
        asked,
        [
            (5_000, ""),
            (2_500, ""),
            (1_250, ""),
            (1_250, "1250"),
            (1_250, "2500"),
            (1_250, "3750"),
            (1_250, "5000"),
        ]
    );
}

/// The largest response is decoded; one byte more, with a single route in it,
/// cannot be made smaller, and the listing fails rather than leave it out.
#[tokio::test]
async fn a_single_route_is_read_up_to_the_limit_and_fails_past_it() {
    let sized = |size: usize| {
        let response = |next_hop: usize| proto::ListRoutesResponse {
            routes: vec![proto::Route {
                // Not an address, so only what the client decodes gets as far
                // as saying so.
                next_hop: "x".repeat(next_hop),
                ..route(0, 0)
            }],
            next_page_token: String::new(),
        };
        let guess = 2 * size - response(size).encoded_len();
        let response = response(guess);
        assert_eq!(response.encoded_len(), size);
        response
    };
    let (exact, over) = (sized(DECODE_LIMIT), sized(DECODE_LIMIT + 1));

    let (mut client, daemon) = serve(move |_, _| Ok(exact.clone())).await;
    let e = client.list_all_routes(None).await.unwrap_err();
    assert!(matches!(e, ClientError::Convert(_)), "not decoded: {e}");
    assert_eq!(daemon.asked.lock().unwrap().len(), 1);

    let (mut client, daemon) = serve(move |_, _| Ok(over.clone())).await;
    let e = client.list_all_routes(None).await.unwrap_err();
    assert!(
        matches!(&e, ClientError::Rpc(s) if s.code() == Code::OutOfRange),
        "{e}"
    );
    let sizes: Vec<u32> = daemon.asked.lock().unwrap().iter().map(|a| a.0).collect();
    assert_eq!(
        sizes.last(),
        Some(&1),
        "gave up before one route: {sizes:?}"
    );
    assert!(sizes.windows(2).all(|w| w[1] < w[0]), "{sizes:?}");
}

/// A token that comes back, at once or after a while, would have the listing
/// gather the same routes for ever.
#[tokio::test]
async fn a_listing_that_goes_round_fails() {
    for (next, requests) in [
        // Every page names itself.
        ((|_| "a") as fn(&str) -> &'static str, 2),
        // a, b, c, a, ...
        (
            |token| match token {
                "" | "c" => "a",
                "a" => "b",
                _ => "c",
            },
            4,
        ),
    ] {
        let (mut client, daemon) = serve(move |_, token| {
            Ok(proto::ListRoutesResponse {
                routes: vec![route(0, 0)],
                next_page_token: next(token).to_owned(),
            })
        })
        .await;
        let e = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            client.list_all_routes(None),
        )
        .await
        .expect("the listing went on for ever")
        .unwrap_err();
        assert!(
            matches!(&e, ClientError::Convert(ConvertError::RepeatedPageToken(t)) if t == "a"),
            "{e}"
        );
        assert_eq!(daemon.asked.lock().unwrap().len(), requests);
    }
}

/// A later page that fails fails the listing: the pages before it are not
/// passed off as the table. Only a page that is too large is asked for again.
#[tokio::test]
async fn a_later_page_that_fails_fails_the_listing() {
    let table = counted((0..12_000).map(|i| route(i, 0)).collect());
    let (mut client, daemon) = serve(move |page_size, token| {
        if token == "10000" {
            return Err(Status::unavailable("shutting down"));
        }
        table(page_size, token)
    })
    .await;
    let e = client.list_all_routes(None).await.unwrap_err();
    assert!(
        matches!(&e, ClientError::Rpc(s) if s.code() == Code::Unavailable),
        "{e}"
    );
    assert_eq!(daemon.asked.lock().unwrap().len(), 3);
}
