//! The real client and the real daemon, over a real connection: a table of
//! routes with many communities, far over gRPC's 4 MiB message limit, is
//! listed whole by every call that lists (#115).

mod common;

use common::*;
use ironbgp_client::{DaemonClient as _, types::OriginateRouteParams};

const ROUTES: u32 = 5_000;

fn prefix(i: u32) -> String {
    format!("{}/32", std::net::Ipv4Addr::from(0x6440_0000 + i))
}

#[tokio::test]
async fn a_table_of_large_routes_is_listed_whole() {
    let site = Site::new("");
    let mut daemon = site.start().await;
    let all: Vec<String> = (0..ROUTES).map(prefix).collect();
    // 256 communities are 1.3 kB on the wire: 6.6 MB in all. A request takes
    // 4 MiB, so they go in batches of 1,000.
    for batch in all.chunks(1_000) {
        let routes = batch
            .iter()
            .map(|prefix| OriginateRouteParams {
                communities: (0..256).map(|c| 0xfde9_0000 + c).collect(),
                ..route(prefix)
            })
            .collect();
        daemon.client.originate_routes(routes).await.unwrap();
    }

    let client = &mut daemon.client;
    for (call, listed) in [
        ("list_routes", client.list_routes(None).await.unwrap()),
        (
            "list_all_routes",
            client.list_all_routes(None).await.unwrap(),
        ),
        (
            "list_originated_routes",
            client.list_originated_routes().await.unwrap(),
        ),
    ] {
        let listed: Vec<String> = listed.into_iter().map(|r| r.prefix.to_string()).collect();
        assert_eq!(listed, all, "{call}");
    }
}
