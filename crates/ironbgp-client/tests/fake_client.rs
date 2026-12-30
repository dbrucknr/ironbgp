//! A downstream test fake, written only against the public API, answers the
//! calls a controller makes through [`DaemonClient`]: `get_export_status`, and
//! the paged readback of the originated routes through [`OriginatedPages`].

use std::{
    collections::VecDeque,
    net::{IpAddr, Ipv4Addr},
    num::NonZeroU32,
};

use ironbgp_client::{
    BoxStream, DaemonClient, OriginatedPages,
    error::ClientError,
    types::{
        AddPeerOutcome, AddPeerParams, AdvertisedNextHop, DaemonInstanceId, EndOfRibStatus,
        ExpectedScope, ExportDelivery, ExportEligibility, ExportFamilyScope, ExportPending,
        ExportReadback, ExportScope, ExportStatus, Origin, OriginateRouteParams,
        OriginateRoutesOutcome, OriginatedRoutes, OriginatedRoutesPage, OriginationLimits,
        PeerEvent, PeerState, PeerType, PolicyDirection, Prefix, ReplayOutcome, RoaValidity, Route,
        RouteEvent, RouteSource, RpkiStatus, StoredPolicy,
    },
};

/// An originated route for `prefix`, with nothing else set.
fn route(prefix: &str) -> Route {
    Route {
        prefix: prefix.parse().unwrap(),
        peer_address: None,
        peer_type: PeerType::Local,
        next_hop: None,
        as_path: vec![],
        origin: Origin::Igp,
        local_pref: None,
        med: None,
        communities: vec![],
        large_communities: vec![],
        extended_communities: vec![],
        atomic_aggregate: false,
        aggregator: None,
        advertised_next_hops: vec![],
        next_hop_required: false,
    }
}

/// `count` distinct /32 routes: 10.0.0.0/32, 10.0.0.1/32, …
fn table(count: u32) -> Vec<Route> {
    (0..count)
        .map(|i| route(&format!("{}/32", Ipv4Addr::from(0x0a00_0000 + i))))
        .collect()
}

/// Serves a table of originated routes a page at a time, with an offset as
/// the page token, and answers export readback from a script.
#[derive(Default)]
struct Fake {
    table: Vec<Route>,
    /// The instance each page request is answered from, in turn; `"one"`
    /// once the script runs out.
    instances: VecDeque<&'static str>,
    /// Fail the page request with this index (0-based) once.
    fail_request: Option<usize>,
    /// Every page request: (page size, token).
    page_requests: Vec<(u32, Option<String>)>,
    /// Every export request: (peer, prefixes, expectation).
    export_requests: Vec<(IpAddr, Vec<String>, ExpectedScope)>,
    export_answer: Option<ExportReadback>,
}

impl DaemonClient for Fake {
    async fn originated_routes_page(
        &mut self,
        page_size: NonZeroU32,
        page_token: Option<&str>,
    ) -> Result<OriginatedRoutesPage, ClientError> {
        let request = self.page_requests.len();
        self.page_requests
            .push((page_size.get(), page_token.map(str::to_owned)));
        if self.fail_request == Some(request) {
            self.fail_request = None;
            return Err(ClientError::Rpc(tonic::Status::unavailable("scripted")));
        }
        let start: usize = page_token.map_or(0, |t| t.parse().unwrap());
        let end = (start + page_size.get() as usize).min(self.table.len());
        Ok(OriginatedRoutesPage {
            daemon_instance_id: Some(DaemonInstanceId(
                self.instances.pop_front().unwrap_or("one").to_owned(),
            )),
            routes: self.table[start..end].to_vec(),
            next_page_token: (end < self.table.len()).then(|| end.to_string()),
        })
    }

    async fn origination_limits(&mut self) -> Result<OriginationLimits, ClientError> {
        unimplemented!()
    }

    async fn get_export_status(
        &mut self,
        peer: IpAddr,
        prefixes: Vec<String>,
        expect: ExpectedScope,
    ) -> Result<ExportReadback, ClientError> {
        self.export_requests.push((peer, prefixes, expect));
        self.export_answer
            .clone()
            .ok_or(ClientError::Unsupported("GetExportStatus"))
    }

    // Not used by these tests.
    async fn list_peers(&mut self) -> Result<Vec<PeerState>, ClientError> {
        unimplemented!()
    }
    async fn get_peer(&mut self, _: IpAddr) -> Result<PeerState, ClientError> {
        unimplemented!()
    }
    async fn list_routes(&mut self, _: Option<IpAddr>) -> Result<Vec<Route>, ClientError> {
        unimplemented!()
    }
    async fn list_all_routes(&mut self, _: Option<IpAddr>) -> Result<Vec<Route>, ClientError> {
        unimplemented!()
    }
    async fn get_best_route(&mut self, _: &str) -> Result<Option<Route>, ClientError> {
        unimplemented!()
    }
    async fn list_candidates(&mut self, _: &str) -> Result<Vec<Route>, ClientError> {
        unimplemented!()
    }
    async fn set_import_default(&mut self, _: &str, _: bool) -> Result<(), ClientError> {
        unimplemented!()
    }
    async fn set_export_default(&mut self, _: &str, _: bool) -> Result<(), ClientError> {
        unimplemented!()
    }
    async fn list_stored_policies(&mut self) -> Result<Vec<StoredPolicy>, ClientError> {
        unimplemented!()
    }
    async fn clear_stored_policy(
        &mut self,
        _: IpAddr,
        _: PolicyDirection,
    ) -> Result<(), ClientError> {
        unimplemented!()
    }
    fn expect_daemon_instance(&mut self, _: Option<ironbgp_client::types::DaemonInstanceId>) {}

    async fn originate_route(
        &mut self,
        _: OriginateRouteParams,
    ) -> Result<Vec<AdvertisedNextHop>, ClientError> {
        unimplemented!()
    }
    async fn originate_routes(
        &mut self,
        _: Vec<OriginateRouteParams>,
    ) -> Result<OriginateRoutesOutcome, ClientError> {
        unimplemented!()
    }
    async fn withdraw_originated_route(&mut self, _: &str) -> Result<(), ClientError> {
        unimplemented!()
    }
    async fn withdraw_originated_routes(&mut self, _: Vec<String>) -> Result<u32, ClientError> {
        unimplemented!()
    }
    async fn originate_urgent_routes(
        &mut self,
        _: Vec<OriginateRouteParams>,
    ) -> Result<OriginateRoutesOutcome, ClientError> {
        unimplemented!()
    }
    async fn withdraw_urgent_routes(&mut self, _: Vec<String>) -> Result<u32, ClientError> {
        unimplemented!()
    }
    async fn list_originated_routes(&mut self) -> Result<Vec<Route>, ClientError> {
        unimplemented!()
    }
    async fn originated_routes(&mut self) -> Result<OriginatedRoutes, ClientError> {
        unimplemented!()
    }
    async fn complete_replay(
        &mut self,
        _: &DaemonInstanceId,
    ) -> Result<ReplayOutcome, ClientError> {
        unimplemented!()
    }
    async fn watch_routes(
        &mut self,
        _: Option<&str>,
    ) -> Result<BoxStream<RouteEvent>, ClientError> {
        unimplemented!()
    }
    async fn watch_peers(&mut self) -> Result<BoxStream<PeerEvent>, ClientError> {
        unimplemented!()
    }
    async fn add_peer(&mut self, _: AddPeerParams) -> Result<AddPeerOutcome, ClientError> {
        unimplemented!()
    }
    async fn remove_peer(&mut self, _: IpAddr) -> Result<(), ClientError> {
        unimplemented!()
    }
    async fn soft_reset(&mut self, _: IpAddr, _: &str) -> Result<(), ClientError> {
        unimplemented!()
    }
    async fn start_peer(&mut self, _: IpAddr) -> Result<(), ClientError> {
        unimplemented!()
    }
    async fn get_rpki_status(&mut self) -> Result<RpkiStatus, ClientError> {
        unimplemented!()
    }
    async fn validate_roa(&mut self, _: &str, _: u32) -> Result<RoaValidity, ClientError> {
        unimplemented!()
    }
}

fn page_size(n: u32) -> NonZeroU32 {
    NonZeroU32::new(n).unwrap()
}

// ── Export readback through the trait ────────────────────────────────────────

/// What a controller generic over the client might do: ask which of its
/// prefixes have been handed to the peer's session.
async fn handed_over<C: DaemonClient>(
    client: &mut C,
    peer: IpAddr,
    prefixes: &[&str],
) -> Result<Vec<Prefix>, ClientError> {
    let readback = client
        .get_export_status(
            peer,
            prefixes.iter().map(|p| (*p).to_owned()).collect(),
            ExpectedScope {
                config_generation: Some(7),
                session_generation: None,
            },
        )
        .await?;
    Ok(readback
        .statuses
        .into_iter()
        .filter(|s| s.delivery == ExportDelivery::Sent)
        .map(|s| s.prefix)
        .collect())
}

fn status(prefix: &str, delivery: ExportDelivery) -> ExportStatus {
    ExportStatus {
        prefix: prefix.parse().unwrap(),
        selected: Some(RouteSource::Originated),
        selected_next_hop: None,
        originated: None,
        eligibility: ExportEligibility::Eligible,
        export_next_hop: None,
        delivery,
        outbound_next_hop: None,
    }
}

#[tokio::test]
async fn a_fake_answers_get_export_status_through_the_trait() {
    let peer: IpAddr = "192.0.2.1".parse().unwrap();
    let family = ExportFamilyScope {
        negotiated: true,
        selection_deferred: false,
        end_of_rib: EndOfRibStatus::Sent,
    };
    let mut fake = Fake {
        export_answer: Some(ExportReadback {
            scope: ExportScope {
                peer,
                daemon_instance_id: DaemonInstanceId("one".into()),
                config_generation: 7,
                established: true,
                session_generation: 3,
                ipv4: family,
                ipv6: family,
                session_queue_depth: 0,
            },
            statuses: vec![
                status("198.51.100.0/24", ExportDelivery::Sent),
                status(
                    "203.0.113.0/24",
                    ExportDelivery::Pending(ExportPending::NoSession),
                ),
            ],
        }),
        ..Fake::default()
    };

    let sent = handed_over(&mut fake, peer, &["198.51.100.0/24", "203.0.113.0/24"])
        .await
        .unwrap();

    assert_eq!(sent, ["198.51.100.0/24"]);
    assert_eq!(
        fake.export_requests,
        [(
            peer,
            vec!["198.51.100.0/24".to_owned(), "203.0.113.0/24".to_owned()],
            ExpectedScope {
                config_generation: Some(7),
                session_generation: None,
            },
        )],
        "the request reached the fake unchanged"
    );
}

#[tokio::test]
async fn a_fake_refusing_get_export_status_reaches_the_caller() {
    let mut fake = Fake::default();
    let error = handed_over(&mut fake, "192.0.2.1".parse().unwrap(), &["10.0.0.0/8"])
        .await
        .unwrap_err();
    assert!(
        matches!(error, ClientError::Unsupported("GetExportStatus")),
        "{error}"
    );
}

// ── Paged readback ───────────────────────────────────────────────────────────

/// 2,500 routes in pages of 1,000: three requests (ceil(2500 / 1000), worked
/// out by hand), each following the token before it, and no page larger than
/// asked for. The reader hands each page over as it arrives, so the caller
/// never holds more than one page unless it chooses to.
#[tokio::test]
async fn pages_are_read_one_at_a_time_and_bounded() {
    let mut fake = Fake {
        table: table(2500),
        ..Fake::default()
    };
    let mut sizes = Vec::new();
    let mut seen = 0;
    {
        let mut pages = OriginatedPages::new(&mut fake, page_size(1000));
        assert_eq!(pages.daemon_instance_id(), None, "nothing read yet");
        while let Some(routes) = pages.next_page().await.unwrap() {
            sizes.push(routes.len());
            // Every route, in order, exactly once.
            for route in routes {
                assert_eq!(
                    route.prefix,
                    format!("{}/32", Ipv4Addr::from(0x0a00_0000 + seen))
                );
                seen += 1;
            }
        }
        assert_eq!(
            pages.daemon_instance_id(),
            Some(&DaemonInstanceId("one".into()))
        );
        assert_eq!(pages.next_page().await.unwrap(), None, "stays ended");
    }
    assert_eq!(seen, 2500);
    assert_eq!(sizes, [1000, 1000, 500]);
    assert_eq!(
        fake.page_requests,
        [
            (1000, None),
            (1000, Some("1000".to_owned())),
            (1000, Some("2000".to_owned())),
        ],
        "no request after the last page"
    );
}

#[tokio::test]
async fn an_empty_table_is_one_empty_page() {
    let mut fake = Fake::default();
    let mut pages = OriginatedPages::new(&mut fake, page_size(10));
    assert_eq!(pages.next_page().await.unwrap(), Some(vec![]));
    assert_eq!(pages.next_page().await.unwrap(), None);
    drop(pages);
    assert_eq!(fake.page_requests.len(), 1);
}

/// Originated routes do not survive a restart, so a page from another process
/// must not be joined to the pages before it.
#[tokio::test]
async fn a_restart_between_pages_ends_the_read() {
    let mut fake = Fake {
        table: table(30),
        instances: ["one", "two"].into(),
        ..Fake::default()
    };
    let mut pages = OriginatedPages::new(&mut fake, page_size(10));
    assert_eq!(pages.next_page().await.unwrap().map(|r| r.len()), Some(10));
    let error = pages.next_page().await.unwrap_err();
    assert!(
        matches!(&error, ClientError::Rpc(s) if s.code() == tonic::Code::Aborted),
        "{error}"
    );
    assert_eq!(pages.next_page().await.unwrap(), None, "the read has ended");
    assert_eq!(
        pages.daemon_instance_id(),
        Some(&DaemonInstanceId("one".into()))
    );
    drop(pages);
    assert_eq!(
        fake.page_requests.len(),
        2,
        "nothing asked after the restart"
    );
}

/// After a failed request the same page is asked for again: nothing skipped.
#[tokio::test]
async fn a_failed_request_is_retried_at_the_same_page() {
    let mut fake = Fake {
        table: table(20),
        fail_request: Some(1),
        ..Fake::default()
    };
    let mut pages = OriginatedPages::new(&mut fake, page_size(10));
    assert_eq!(pages.next_page().await.unwrap().map(|r| r.len()), Some(10));
    let error = pages.next_page().await.unwrap_err();
    assert!(
        matches!(&error, ClientError::Rpc(s) if s.code() == tonic::Code::Unavailable),
        "{error}"
    );
    assert_eq!(pages.next_page().await.unwrap().map(|r| r.len()), Some(10));
    assert_eq!(pages.next_page().await.unwrap(), None);
    drop(pages);
    assert_eq!(
        fake.page_requests,
        [
            (10, None),
            (10, Some("10".to_owned())),
            (10, Some("10".to_owned())),
        ]
    );
}
