//! Re-exports [`DaemonClient`] from `ironbgp-client`.

pub(crate) use ironbgp_client::DaemonClient;

#[cfg(test)]
pub(crate) mod tests {
    use futures::StreamExt as _;
    use ironbgp_client::error::ClientError;

    use super::DaemonClient;

    // ── Test double ───────────────────────────────────────────────────────────

    /// Canned-response implementation of [`DaemonClient`] for unit tests.
    ///
    /// Each field holds the value that the corresponding method will return.
    /// Methods that do not return data (`set_import_default`, `set_export_default`)
    /// return `Ok(())` unconditionally unless `force_error` is set.
    ///
    /// For streaming methods (`watch_peers`, `watch_routes`), provide event
    /// sequences via `peer_events` and `route_events`. Each call drains the next
    /// batch from the front of the queue. An empty queue returns an empty stream.
    pub(crate) struct MockDaemonClient {
        pub peers: Vec<ironbgp_client::types::PeerState>,
        pub routes: Vec<ironbgp_client::types::Route>,
        pub best_route: Option<ironbgp_client::types::Route>,
        pub candidates: Vec<ironbgp_client::types::Route>,
        /// When `Some`, every method returns this error instead of its normal value.
        pub force_error: Option<ironbgp_client::error::ClientError>,
        /// Recorded calls to `set_import_default` — `(peer, accept)`.
        pub import_calls: Vec<(String, bool)>,
        /// Recorded calls to `set_export_default` — `(peer, accept)`.
        pub export_calls: Vec<(String, bool)>,
        /// Queued batches for `watch_peers`. Each `watch_peers` call drains one batch.
        pub peer_events: std::collections::VecDeque<
            Vec<Result<ironbgp_client::types::PeerEvent, ironbgp_client::error::ClientError>>,
        >,
        /// Queued batches for `watch_routes`. Each `watch_routes` call drains one batch.
        pub route_events: std::collections::VecDeque<
            Vec<Result<ironbgp_client::types::RouteEvent, ironbgp_client::error::ClientError>>,
        >,
        /// Every `originate_route` request, shared so a test can read it after
        /// the mock has been moved into `run_with`.
        pub originate_calls:
            std::sync::Arc<std::sync::Mutex<Vec<ironbgp_client::types::OriginateRouteParams>>>,
    }

    impl MockDaemonClient {
        pub(crate) fn new() -> Self {
            Self {
                peers: Vec::new(),
                routes: Vec::new(),
                best_route: None,
                candidates: Vec::new(),
                force_error: None,
                import_calls: Vec::new(),
                export_calls: Vec::new(),
                peer_events: std::collections::VecDeque::new(),
                route_events: std::collections::VecDeque::new(),
                originate_calls: std::sync::Arc::default(),
            }
        }

        fn check_error(&self) -> Option<ironbgp_client::error::ClientError> {
            use ironbgp_client::error::ClientError;
            self.force_error.as_ref().map(|e| match e {
                ClientError::Rpc(s) => ClientError::Rpc(tonic::Status::new(s.code(), s.message())),
                ClientError::Convert(c) => ClientError::Rpc(tonic::Status::internal(c.to_string())),
                ClientError::Unsupported(what) => ClientError::Unsupported(what),
            })
        }
    }

    impl DaemonClient for MockDaemonClient {
        async fn list_peers(
            &mut self,
        ) -> Result<Vec<ironbgp_client::types::PeerState>, ironbgp_client::error::ClientError>
        {
            if let Some(e) = self.check_error() {
                return Err(e);
            }
            Ok(self.peers.clone())
        }

        async fn get_peer(
            &mut self,
            _address: std::net::IpAddr,
        ) -> Result<ironbgp_client::types::PeerState, ironbgp_client::error::ClientError> {
            if let Some(e) = self.check_error() {
                return Err(e);
            }
            self.peers.first().cloned().ok_or_else(|| {
                ironbgp_client::error::ClientError::Rpc(tonic::Status::not_found("peer not found"))
            })
        }

        async fn list_routes(
            &mut self,
            _peer: Option<std::net::IpAddr>,
        ) -> Result<Vec<ironbgp_client::types::Route>, ironbgp_client::error::ClientError> {
            if let Some(e) = self.check_error() {
                return Err(e);
            }
            Ok(self.routes.clone())
        }

        async fn get_best_route(
            &mut self,
            _prefix: &str,
        ) -> Result<Option<ironbgp_client::types::Route>, ironbgp_client::error::ClientError>
        {
            if let Some(e) = self.check_error() {
                return Err(e);
            }
            Ok(self.best_route.clone())
        }

        async fn list_candidates(
            &mut self,
            _prefix: &str,
        ) -> Result<Vec<ironbgp_client::types::Route>, ironbgp_client::error::ClientError> {
            if let Some(e) = self.check_error() {
                return Err(e);
            }
            Ok(self.candidates.clone())
        }

        async fn set_import_default(
            &mut self,
            peer: &str,
            accept: bool,
        ) -> Result<(), ironbgp_client::error::ClientError> {
            if let Some(e) = self.check_error() {
                return Err(e);
            }
            self.import_calls.push((peer.to_owned(), accept));
            Ok(())
        }

        async fn set_export_default(
            &mut self,
            peer: &str,
            accept: bool,
        ) -> Result<(), ironbgp_client::error::ClientError> {
            if let Some(e) = self.check_error() {
                return Err(e);
            }
            self.export_calls.push((peer.to_owned(), accept));
            Ok(())
        }

        async fn list_stored_policies(
            &mut self,
        ) -> Result<Vec<ironbgp_client::types::StoredPolicy>, ironbgp_client::error::ClientError>
        {
            if let Some(e) = self.check_error() {
                return Err(e);
            }
            Ok(vec![ironbgp_client::types::StoredPolicy {
                peer: "192.0.2.1".parse().unwrap(),
                direction: ironbgp_client::types::PolicyDirection::Export,
                accept: false,
                in_force_ipv4: Some(false),
                in_force_ipv6: None,
                definition_changed: true,
            }])
        }

        async fn clear_stored_policy(
            &mut self,
            _peer: std::net::IpAddr,
            _direction: ironbgp_client::types::PolicyDirection,
        ) -> Result<(), ironbgp_client::error::ClientError> {
            if let Some(e) = self.check_error() {
                return Err(e);
            }
            Ok(())
        }

        fn expect_daemon_instance(&mut self, _: Option<ironbgp_client::types::DaemonInstanceId>) {}

        async fn originate_route(
            &mut self,
            params: ironbgp_client::types::OriginateRouteParams,
        ) -> Result<Vec<ironbgp_client::types::AdvertisedNextHop>, ironbgp_client::error::ClientError>
        {
            self.originate_calls.lock().unwrap().push(params);
            if let Some(e) = self.check_error() {
                return Err(e);
            }
            Ok(Vec::new())
        }

        async fn originate_routes(
            &mut self,
            routes: Vec<ironbgp_client::types::OriginateRouteParams>,
        ) -> Result<ironbgp_client::types::OriginateRoutesOutcome, ironbgp_client::error::ClientError>
        {
            if let Some(e) = self.check_error() {
                return Err(e);
            }
            Ok(ironbgp_client::types::OriginateRoutesOutcome {
                count: u32::try_from(routes.len()).unwrap_or(u32::MAX),
            })
        }

        async fn withdraw_originated_route(
            &mut self,
            _prefix: &str,
        ) -> Result<(), ironbgp_client::error::ClientError> {
            if let Some(e) = self.check_error() {
                return Err(e);
            }
            Ok(())
        }

        async fn withdraw_originated_routes(
            &mut self,
            prefixes: Vec<String>,
        ) -> Result<u32, ironbgp_client::error::ClientError> {
            if let Some(e) = self.check_error() {
                return Err(e);
            }
            Ok(u32::try_from(prefixes.len()).unwrap_or(u32::MAX))
        }

        async fn originate_urgent_routes(
            &mut self,
            routes: Vec<ironbgp_client::types::OriginateRouteParams>,
        ) -> Result<ironbgp_client::types::OriginateRoutesOutcome, ironbgp_client::error::ClientError>
        {
            self.originate_routes(routes).await
        }

        async fn withdraw_urgent_routes(
            &mut self,
            prefixes: Vec<String>,
        ) -> Result<u32, ironbgp_client::error::ClientError> {
            self.withdraw_originated_routes(prefixes).await
        }

        async fn complete_replay(
            &mut self,
            _instance: &ironbgp_client::types::DaemonInstanceId,
        ) -> Result<ironbgp_client::types::ReplayOutcome, ironbgp_client::error::ClientError>
        {
            if let Some(e) = self.check_error() {
                return Err(e);
            }
            Ok(ironbgp_client::types::ReplayOutcome::NotEnabled)
        }

        async fn originated_routes_page(
            &mut self,
            _page_size: std::num::NonZeroU32,
            _page_token: Option<&str>,
        ) -> Result<ironbgp_client::types::OriginatedRoutesPage, ClientError> {
            if let Some(e) = self.check_error() {
                return Err(e);
            }
            Ok(ironbgp_client::types::OriginatedRoutesPage {
                daemon_instance_id: None,
                routes: self.list_originated_routes().await?,
                next_page_token: None,
            })
        }

        async fn origination_limits(
            &mut self,
        ) -> Result<ironbgp_client::types::OriginationLimits, ClientError> {
            if let Some(e) = self.check_error() {
                return Err(e);
            }
            let limit = ironbgp_client::types::OriginationLimit {
                max_routes: None,
                originated: 0,
                in_progress: 0,
            };
            Ok(ironbgp_client::types::OriginationLimits {
                daemon_instance_id: ironbgp_client::types::DaemonInstanceId(
                    "mock-instance".to_owned(),
                ),
                ipv4: limit,
                ipv6: limit,
            })
        }

        async fn get_export_status(
            &mut self,
            _peer: std::net::IpAddr,
            _prefixes: Vec<String>,
            _expect: ironbgp_client::types::ExpectedScope,
        ) -> Result<ironbgp_client::types::ExportReadback, ClientError> {
            Err(ClientError::Unsupported("GetExportStatus"))
        }

        async fn originated_routes(
            &mut self,
        ) -> Result<ironbgp_client::types::OriginatedRoutes, ironbgp_client::error::ClientError>
        {
            Ok(ironbgp_client::types::OriginatedRoutes {
                routes: self.list_originated_routes().await?,
                daemon_instance_id: Some(ironbgp_client::types::DaemonInstanceId(
                    "mock-instance".to_owned(),
                )),
            })
        }

        async fn list_originated_routes(
            &mut self,
        ) -> Result<Vec<ironbgp_client::types::Route>, ironbgp_client::error::ClientError> {
            if let Some(e) = self.check_error() {
                return Err(e);
            }
            Ok(vec![])
        }

        async fn list_all_routes(
            &mut self,
            _peer: Option<std::net::IpAddr>,
        ) -> Result<Vec<ironbgp_client::types::Route>, ironbgp_client::error::ClientError> {
            if let Some(e) = self.check_error() {
                return Err(e);
            }
            Ok(self.routes.clone())
        }

        async fn watch_routes(
            &mut self,
            _peer: Option<&str>,
        ) -> Result<
            ironbgp_client::BoxStream<ironbgp_client::types::RouteEvent>,
            ironbgp_client::error::ClientError,
        > {
            let events = self.route_events.pop_front().unwrap_or_default();
            Ok(Box::pin(futures::stream::iter(events)))
        }

        async fn watch_peers(
            &mut self,
        ) -> Result<
            ironbgp_client::BoxStream<ironbgp_client::types::PeerEvent>,
            ironbgp_client::error::ClientError,
        > {
            let events = self.peer_events.pop_front().unwrap_or_default();
            Ok(Box::pin(futures::stream::iter(events)))
        }

        async fn add_peer(
            &mut self,
            _params: ironbgp_client::types::AddPeerParams,
        ) -> Result<ironbgp_client::types::AddPeerOutcome, ironbgp_client::error::ClientError>
        {
            if let Some(e) = self.check_error() {
                return Err(e);
            }
            Ok(ironbgp_client::types::AddPeerOutcome::default())
        }

        async fn remove_peer(
            &mut self,
            _address: std::net::IpAddr,
        ) -> Result<(), ironbgp_client::error::ClientError> {
            if let Some(e) = self.check_error() {
                return Err(e);
            }
            Ok(())
        }

        async fn soft_reset(
            &mut self,
            _address: std::net::IpAddr,
            _afi_safi: &str,
        ) -> Result<(), ironbgp_client::error::ClientError> {
            if let Some(e) = self.check_error() {
                return Err(e);
            }
            Ok(())
        }

        async fn start_peer(
            &mut self,
            _address: std::net::IpAddr,
        ) -> Result<(), ironbgp_client::error::ClientError> {
            if let Some(e) = self.check_error() {
                return Err(e);
            }
            Ok(())
        }

        async fn get_rpki_status(
            &mut self,
        ) -> Result<ironbgp_client::types::RpkiStatus, ironbgp_client::error::ClientError> {
            if let Some(e) = self.check_error() {
                return Err(e);
            }
            Ok(ironbgp_client::types::RpkiStatus {
                enabled: false,
                connected: false,
                rtr_version: String::new(),
                serial: None,
                roa_count: 0,
                last_update_unix: None,
                last_error: None,
            })
        }

        async fn validate_roa(
            &mut self,
            _prefix: &str,
            _origin_as: u32,
        ) -> Result<ironbgp_client::types::RoaValidity, ironbgp_client::error::ClientError>
        {
            if let Some(e) = self.check_error() {
                return Err(e);
            }
            Ok(ironbgp_client::types::RoaValidity::NotFound)
        }
    }

    // ── Tests ─────────────────────────────────────────────────────────────────

    fn rpc_err() -> ClientError {
        ClientError::Rpc(tonic::Status::unavailable("no daemon"))
    }

    /// `list_routes` returns `Err` when `force_error` is set.
    #[tokio::test]
    async fn list_routes_propagates_error() {
        let mut mock = MockDaemonClient::new();
        mock.force_error = Some(rpc_err());
        let result = mock.list_routes(None).await;
        assert!(result.is_err());
    }

    /// `watch_routes` returns the queued event batch and drains it.
    #[tokio::test]
    async fn watch_routes_yields_queued_events() {
        use ironbgp_client::types::RouteEvent;
        let mut mock = MockDaemonClient::new();
        let event = RouteEvent::EndInitial;
        mock.route_events.push_back(vec![Ok(event)]);

        let mut stream = mock.watch_routes(None).await.unwrap();
        assert!(stream.next().await.is_some());
        assert!(stream.next().await.is_none());
    }

    /// `watch_routes` with an empty queue returns an empty stream.
    #[tokio::test]
    async fn watch_routes_empty_queue_returns_empty_stream() {
        let mut mock = MockDaemonClient::new();
        let mut stream = mock.watch_routes(None).await.unwrap();
        assert!(stream.next().await.is_none());
    }

    /// `watch_peers` returns the queued event batch and drains it.
    #[tokio::test]
    async fn watch_peers_yields_queued_events() {
        use ironbgp_client::types::PeerEvent;
        let mut mock = MockDaemonClient::new();
        let event = PeerEvent::EndInitial;
        mock.peer_events.push_back(vec![Ok(event)]);

        let mut stream = mock.watch_peers().await.unwrap();
        assert!(stream.next().await.is_some());
        assert!(stream.next().await.is_none());
    }

    /// `watch_peers` with an empty queue returns an empty stream.
    #[tokio::test]
    async fn watch_peers_empty_queue_returns_empty_stream() {
        let mut mock = MockDaemonClient::new();
        let mut stream = mock.watch_peers().await.unwrap();
        assert!(stream.next().await.is_none());
    }
}
