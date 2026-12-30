//! The [`DaemonClient`] abstraction trait.
//!
//! Importing this trait and implementing it on a test double lets you unit-test
//! any code that talks to `ironbgpd` without a running daemon.
//!
//! # Example
//!
//! ```rust
//! use std::{future::Future, net::IpAddr};
//! use ironbgp_client::{DaemonClient, error::ClientError, types::{OriginateRouteParams, PeerState, Route}};
//!
//! struct NullClient;
//!
//! impl DaemonClient for NullClient {
//!     fn list_peers(&mut self) -> impl Future<Output = Result<Vec<PeerState>, ClientError>> + Send {
//!         async { Ok(vec![]) }
//!     }
//!     fn get_peer(&mut self, _: IpAddr) -> impl Future<Output = Result<PeerState, ClientError>> + Send {
//!         async { Err(ClientError::Rpc(tonic::Status::not_found("no peers"))) }
//!     }
//!     fn list_routes(&mut self, _: Option<IpAddr>) -> impl Future<Output = Result<Vec<Route>, ClientError>> + Send {
//!         async { Ok(vec![]) }
//!     }
//!     fn list_all_routes(&mut self, _: Option<IpAddr>) -> impl Future<Output = Result<Vec<Route>, ClientError>> + Send {
//!         async { Ok(vec![]) }
//!     }
//!     fn get_best_route(&mut self, _: &str) -> impl Future<Output = Result<Option<Route>, ClientError>> + Send {
//!         async { Ok(None) }
//!     }
//!     fn list_candidates(&mut self, _: &str) -> impl Future<Output = Result<Vec<Route>, ClientError>> + Send {
//!         async { Ok(vec![]) }
//!     }
//!     fn set_import_default(&mut self, _: &str, _: bool) -> impl Future<Output = Result<(), ClientError>> + Send {
//!         async { Ok(()) }
//!     }
//!     fn set_export_default(&mut self, _: &str, _: bool) -> impl Future<Output = Result<(), ClientError>> + Send {
//!         async { Ok(()) }
//!     }
//!     fn list_stored_policies(&mut self) -> impl Future<Output = Result<Vec<ironbgp_client::types::StoredPolicy>, ClientError>> + Send {
//!         async { Ok(vec![]) }
//!     }
//!     fn clear_stored_policy(&mut self, _: IpAddr, _: ironbgp_client::types::PolicyDirection) -> impl Future<Output = Result<(), ClientError>> + Send {
//!         async { Ok(()) }
//!     }
//!     fn expect_daemon_instance(&mut self, _: Option<ironbgp_client::types::DaemonInstanceId>) {}
//!     fn originate_route(&mut self, _: OriginateRouteParams) -> impl Future<Output = Result<Vec<ironbgp_client::types::AdvertisedNextHop>, ClientError>> + Send {
//!         async { Ok(vec![]) }
//!     }
//!     fn originate_routes(&mut self, _: Vec<OriginateRouteParams>) -> impl Future<Output = Result<ironbgp_client::types::OriginateRoutesOutcome, ClientError>> + Send {
//!         async { Ok(ironbgp_client::types::OriginateRoutesOutcome { count: 0 }) }
//!     }
//!     fn withdraw_originated_route(&mut self, _: &str) -> impl Future<Output = Result<(), ClientError>> + Send {
//!         async { Ok(()) }
//!     }
//!     fn withdraw_originated_routes(&mut self, _: Vec<String>) -> impl Future<Output = Result<u32, ClientError>> + Send {
//!         async { Ok(0) }
//!     }
//!     fn originate_urgent_routes(&mut self, _: Vec<OriginateRouteParams>) -> impl Future<Output = Result<ironbgp_client::types::OriginateRoutesOutcome, ClientError>> + Send {
//!         async { Ok(ironbgp_client::types::OriginateRoutesOutcome { count: 0 }) }
//!     }
//!     fn withdraw_urgent_routes(&mut self, _: Vec<String>) -> impl Future<Output = Result<u32, ClientError>> + Send {
//!         async { Ok(0) }
//!     }
//!     fn list_originated_routes(&mut self) -> impl Future<Output = Result<Vec<Route>, ClientError>> + Send {
//!         async { Ok(vec![]) }
//!     }
//!     fn complete_replay(&mut self, _: &ironbgp_client::types::DaemonInstanceId) -> impl Future<Output = Result<ironbgp_client::types::ReplayOutcome, ClientError>> + Send {
//!         async { Ok(ironbgp_client::types::ReplayOutcome::NotEnabled) }
//!     }
//!     fn originated_routes(&mut self) -> impl Future<Output = Result<ironbgp_client::types::OriginatedRoutes, ClientError>> + Send {
//!         async { Ok(ironbgp_client::types::OriginatedRoutes { daemon_instance_id: None, routes: vec![] }) }
//!     }
//!     fn originated_routes_page(&mut self, _: std::num::NonZeroU32, _: Option<&str>) -> impl Future<Output = Result<ironbgp_client::types::OriginatedRoutesPage, ClientError>> + Send {
//!         async { Ok(ironbgp_client::types::OriginatedRoutesPage { daemon_instance_id: None, routes: vec![], next_page_token: None }) }
//!     }
//!     fn origination_limits(&mut self) -> impl Future<Output = Result<ironbgp_client::types::OriginationLimits, ClientError>> + Send {
//!         async { Err(ClientError::Unsupported("GetOriginationLimits")) }
//!     }
//!     fn get_export_status(&mut self, _: IpAddr, _: Vec<String>, _: ironbgp_client::types::ExpectedScope) -> impl Future<Output = Result<ironbgp_client::types::ExportReadback, ClientError>> + Send {
//!         async { Err(ClientError::Unsupported("GetExportStatus")) }
//!     }
//!     fn watch_routes(&mut self, _: Option<&str>) -> impl Future<Output = Result<ironbgp_client::BoxStream<ironbgp_client::types::RouteEvent>, ClientError>> + Send {
//!         async { Ok(Box::pin(futures::stream::empty()) as ironbgp_client::BoxStream<_>) }
//!     }
//!     fn watch_peers(&mut self) -> impl Future<Output = Result<ironbgp_client::BoxStream<ironbgp_client::types::PeerEvent>, ClientError>> + Send {
//!         async { Ok(Box::pin(futures::stream::empty()) as ironbgp_client::BoxStream<_>) }
//!     }
//!     fn add_peer(&mut self, _: ironbgp_client::types::AddPeerParams) -> impl Future<Output = Result<ironbgp_client::types::AddPeerOutcome, ClientError>> + Send {
//!         async { Ok(Default::default()) }
//!     }
//!     fn remove_peer(&mut self, _: IpAddr) -> impl Future<Output = Result<(), ClientError>> + Send {
//!         async { Ok(()) }
//!     }
//!     fn soft_reset(&mut self, _: IpAddr, _: &str) -> impl Future<Output = Result<(), ClientError>> + Send {
//!         async { Ok(()) }
//!     }
//!     fn start_peer(&mut self, _: IpAddr) -> impl Future<Output = Result<(), ClientError>> + Send {
//!         async { Ok(()) }
//!     }
//!     fn get_rpki_status(&mut self) -> impl Future<Output = Result<ironbgp_client::types::RpkiStatus, ClientError>> + Send {
//!         async { Ok(ironbgp_client::types::RpkiStatus {
//!             enabled: false, connected: false, rtr_version: String::new(),
//!             serial: None, roa_count: 0, last_update_unix: None, last_error: None,
//!         }) }
//!     }
//!     fn validate_roa(&mut self, _: &str, _: u32) -> impl Future<Output = Result<ironbgp_client::types::RoaValidity, ClientError>> + Send {
//!         async { Ok(ironbgp_client::types::RoaValidity::NotFound) }
//!     }
//! }
//! ```

use std::{future::Future, net::IpAddr, num::NonZeroU32};

use crate::{
    BoxStream, IronbgpClient,
    error::ClientError,
    pages::RoutePages,
    proto::{
        ClearStoredPolicyRequest, CompleteReplayRequest, GetBestRouteRequest, GetPeerRequest,
        GetRpkiStatusRequest, ListCandidatesRequest, ListPeersRequest, ListStoredPoliciesRequest,
        PolicyAction, PolicyDirection as ProtoPolicyDirection, RemovePeerRequest,
        SetExportDefaultRequest, SetImportDefaultRequest, SoftResetRequest, StartPeerRequest,
        ValidateRoaRequest, WatchPeersRequest, WatchRoutesRequest,
    },
    types::{
        AddPeerOutcome, AddPeerParams, AdvertisedNextHop, DaemonInstanceId, ExpectedScope,
        ExportReadback, OriginateRouteParams, OriginateRoutesOutcome, OriginatedRoutes,
        OriginatedRoutesPage, OriginationLimits, PeerEvent, PeerState, PolicyDirection,
        ReplayOutcome, RoaValidity, Route, RouteEvent, RpkiStatus, StoredPolicy,
    },
};

/// Abstracts the gRPC calls used to manage a running `ironbgpd` daemon.
///
/// [`IronbgpClient`] implements this trait.  Implement it on your own type
/// to write unit tests that exercise command or business logic without a live
/// daemon.  Because the bound is a plain generic (no `dyn`), the compiler
/// monomorphises a separate call path for each concrete type — zero runtime
/// overhead.
///
/// All returned futures are `Send` so implementors can be used in multi-threaded
/// Tokio runtimes.  Single-threaded implementations (e.g. `#[cfg(test)]` mocks)
/// satisfy this automatically when they produce futures that do not hold
/// non-`Send` state across `.await` points.
pub trait DaemonClient {
    /// List all configured BGP peers and their current session state.
    fn list_peers(&mut self) -> impl Future<Output = Result<Vec<PeerState>, ClientError>> + Send;

    /// Return the operational state of a single peer by IP address.
    fn get_peer(
        &mut self,
        address: IpAddr,
    ) -> impl Future<Output = Result<PeerState, ClientError>> + Send;

    /// Return all best routes, optionally filtered to routes won by `peer`.
    ///
    /// The same as [`list_all_routes`](Self::list_all_routes).
    fn list_routes(
        &mut self,
        peer: Option<IpAddr>,
    ) -> impl Future<Output = Result<Vec<Route>, ClientError>> + Send;

    /// Return all best routes, optionally filtered to routes won by `peer`,
    /// read a page at a time and gathered in memory.
    ///
    /// The daemon ends a page by encoded size, so large attributes make more
    /// pages, not a failure. An older daemon counts routes only; a page of its
    /// that is over this client's 8 MiB limit is asked for again in smaller
    /// ones. Routes that change while the pages are read may or may not be
    /// included, and a daemon restart in between is not detected.
    ///
    /// # Errors
    ///
    /// The listing is whole or it fails: an error on any page returns none of
    /// the routes read before it. [`ClientError::Rpc`] as the RPC fails, with
    /// `OUT_OF_RANGE` if a single route is over the limit;
    /// [`ClientError::Convert`] if the daemon returns malformed data, or
    /// ([`RepeatedPageToken`](crate::error::ConvertError::RepeatedPageToken))
    /// the same page twice.
    fn list_all_routes(
        &mut self,
        peer: Option<IpAddr>,
    ) -> impl Future<Output = Result<Vec<Route>, ClientError>> + Send;

    /// Return the best route for a CIDR prefix, or `None` if absent.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Convert`] if the response says a route was found
    /// and carries none, or the reverse.
    fn get_best_route(
        &mut self,
        prefix: &str,
    ) -> impl Future<Output = Result<Option<Route>, ClientError>> + Send;

    /// Return all candidate routes for a CIDR prefix across all peers.
    fn list_candidates(
        &mut self,
        prefix: &str,
    ) -> impl Future<Output = Result<Vec<Route>, ClientError>> + Send;

    /// Change the import-policy default for a peer at runtime (soft reconfiguration).
    ///
    /// Pass `accept = true` to admit all routes from this peer by default;
    /// `false` to revert to RFC 8212 reject-by-default.
    fn set_import_default(
        &mut self,
        peer: &str,
        accept: bool,
    ) -> impl Future<Output = Result<(), ClientError>> + Send;

    /// Change the export-policy default for a peer at runtime (soft reconfiguration).
    ///
    /// Pass `accept = true` to advertise all best routes to this peer by default;
    /// `false` to stop advertising.
    fn set_export_default(
        &mut self,
        peer: &str,
        accept: bool,
    ) -> impl Future<Output = Result<(), ClientError>> + Send;

    /// Return every saved policy change. `set_import_default` and
    /// `set_export_default` are saved before they succeed.
    fn list_stored_policies(
        &mut self,
    ) -> impl Future<Output = Result<Vec<StoredPolicy>, ClientError>> + Send;

    /// Delete a saved policy change and return the peer to its definition.
    ///
    /// # Errors
    ///
    /// `NOT_FOUND` if nothing is saved for that peer and direction.
    fn clear_stored_policy(
        &mut self,
        peer: IpAddr,
        direction: PolicyDirection,
    ) -> impl Future<Output = Result<(), ClientError>> + Send;

    /// Send every origination and withdrawal from now on to the daemon process
    /// `instance` only (`None`: to whichever answers). A daemon that has
    /// restarted refuses them, with
    /// [`ClientError::wrong_daemon_instance`]. Sends nothing itself; see
    /// [`IronbgpClient::expect_daemon_instance`].
    fn expect_daemon_instance(&mut self, instance: Option<DaemonInstanceId>);

    /// Inject a single locally originated route into the daemon's Loc-RIB.
    /// Returns the next hop each established peer has for it; see
    /// [`IronbgpClient::originate_route`].
    fn originate_route(
        &mut self,
        params: OriginateRouteParams,
    ) -> impl Future<Output = Result<Vec<AdvertisedNextHop>, ClientError>> + Send;

    /// Batch-inject routes into the daemon's Loc-RIB.  Returns the number of
    /// routes accepted; see [`IronbgpClient::originate_routes`].
    fn originate_routes(
        &mut self,
        routes: Vec<OriginateRouteParams>,
    ) -> impl Future<Output = Result<OriginateRoutesOutcome, ClientError>> + Send;

    /// Withdraw a single locally originated route.  No-op if not previously
    /// originated.
    fn withdraw_originated_route(
        &mut self,
        prefix: &str,
    ) -> impl Future<Output = Result<(), ClientError>> + Send;

    /// Batch-withdraw locally originated routes.  Returns the number of
    /// prefixes withdrawn.
    fn withdraw_originated_routes(
        &mut self,
        prefixes: Vec<String>,
    ) -> impl Future<Output = Result<u32, ClientError>> + Send;

    /// Originate up to 1,024 routes ahead of what else waits for each peer; see
    /// [`IronbgpClient::originate_urgent_routes`].
    fn originate_urgent_routes(
        &mut self,
        routes: Vec<OriginateRouteParams>,
    ) -> impl Future<Output = Result<OriginateRoutesOutcome, ClientError>> + Send;

    /// Withdraw up to 1,024 routes ahead of what else waits for each peer; see
    /// [`IronbgpClient::withdraw_urgent_routes`].
    fn withdraw_urgent_routes(
        &mut self,
        prefixes: Vec<String>,
    ) -> impl Future<Output = Result<u32, ClientError>> + Send;

    /// Return all currently originated routes.
    fn list_originated_routes(
        &mut self,
    ) -> impl Future<Output = Result<Vec<Route>, ClientError>> + Send;

    /// Return the originated routes together with the daemon process that
    /// holds them. Originated routes do not survive a daemon restart: compare
    /// [`OriginatedRoutes::daemon_instance_id`] to notice one.
    fn originated_routes(
        &mut self,
    ) -> impl Future<Output = Result<OriginatedRoutes, ClientError>> + Send;

    /// Tell a daemon started with `replay_timeout` that every originated route
    /// is in, so that it starts the BGP sessions it is holding. `instance` is
    /// the process that was replayed to, from
    /// [`originated_routes`](Self::originated_routes). Until this call no peer
    /// is sent End-of-RIB, even once the replay timeout has started the
    /// sessions; after a timeout, the call sends it.
    ///
    /// Safe to repeat; the outcome says what the call did.
    ///
    /// # Errors
    ///
    /// [`ClientError::Rpc`] with `FAILED_PRECONDITION` if the daemon restarted
    /// since `instance` was read; [`ClientError::wrong_daemon_instance`] then
    /// names the new process, if the daemon is recent enough to say.
    fn complete_replay(
        &mut self,
        instance: &DaemonInstanceId,
    ) -> impl Future<Output = Result<ReplayOutcome, ClientError>> + Send;

    /// Read one page of the originated routes: at most `page_size` routes,
    /// starting at `page_token` (`None` for the first page).
    ///
    /// The pages of one read may come from different daemon processes if the
    /// daemon restarts between them. [`OriginatedPages`](crate::OriginatedPages)
    /// reads every page, a page at a time, and refuses a mix.
    ///
    /// # Errors
    ///
    /// [`ClientError::Rpc`] on gRPC failure (`INVALID_ARGUMENT` for a token
    /// the daemon did not issue); [`ClientError::Convert`] on a malformed
    /// answer.
    fn originated_routes_page(
        &mut self,
        page_size: NonZeroU32,
        page_token: Option<&str>,
    ) -> impl Future<Output = Result<OriginatedRoutesPage, ClientError>> + Send;

    /// Return each family's limit on originated routes and what counts toward
    /// it now. See
    /// [`IronbgpClient::origination_limits`](crate::IronbgpClient::origination_limits).
    ///
    /// # Errors
    ///
    /// [`ClientError::Unsupported`] if the daemon does not serve it;
    /// [`ClientError::Rpc`] on gRPC failure; [`ClientError::Convert`] on a
    /// malformed answer.
    fn origination_limits(
        &mut self,
    ) -> impl Future<Output = Result<OriginationLimits, ClientError>> + Send;

    /// Per-peer export readback (ADR-066): for each of `prefixes` (1 to
    /// 1,024, either family), whether `peer` is to hold the selected route,
    /// and how far the daemon has got with it. `expect` pins the answer to a
    /// scope read before. See
    /// [`IronbgpClient::get_export_status`](crate::IronbgpClient::get_export_status)
    /// for what each status means and the errors.
    ///
    /// # Errors
    ///
    /// [`ClientError::Unsupported`] if the daemon does not serve it;
    /// [`ClientError::Rpc`] on gRPC failure or a refused request;
    /// [`ClientError::Convert`] on a malformed answer.
    fn get_export_status(
        &mut self,
        peer: IpAddr,
        prefixes: Vec<String>,
        expect: ExpectedScope,
    ) -> impl Future<Output = Result<ExportReadback, ClientError>> + Send;

    /// Subscribe to live Loc-RIB changes.
    ///
    /// The returned stream first delivers the current best routes as
    /// [`RouteEvent::Current`] events, then a single
    /// [`RouteEvent::EndInitial`] sentinel, then live
    /// [`RouteEvent::Announced`] / [`RouteEvent::Withdrawn`] deltas.
    ///
    /// Pass `peer` (an IP address, or `"local"` for originated routes) to
    /// filter the initial snapshot to routes that peer won. The live deltas
    /// are not filtered.
    ///
    /// The deltas give each changed prefix's state as it is when sent:
    /// changes made while the reader was behind are coalesced, and a slow
    /// reader is not cut off for being slow (the daemon's ADR-083).
    ///
    /// The first error ends the stream, since a view built from it would be
    /// wrong from then on; open a new stream for a fresh snapshot. The stream
    /// cannot be resumed. The errors are [`ClientError::Rpc`] and
    /// [`ClientError::Convert`] for a message that breaks the schema's rules.
    fn watch_routes(
        &mut self,
        peer: Option<&str>,
    ) -> impl Future<Output = Result<BoxStream<RouteEvent>, ClientError>> + Send;

    /// Subscribe to live peer session changes.
    ///
    /// The returned stream first delivers the current state of every configured
    /// peer as [`PeerEvent::Current`] events, then a single
    /// [`PeerEvent::EndInitial`] sentinel, then live
    /// [`PeerEvent::Changed`] events as sessions transition and
    /// [`PeerEvent::Removed`] events as peers are removed.
    ///
    /// The first error ends the stream, as for
    /// [`watch_routes`](Self::watch_routes).
    fn watch_peers(
        &mut self,
    ) -> impl Future<Output = Result<BoxStream<PeerEvent>, ClientError>> + Send;

    /// Add a new BGP peer at runtime without restarting the daemon.
    ///
    /// Idempotent — calling this for an already-configured address returns `Ok`
    /// without modifying the existing session.
    ///
    /// `Ok` means the daemon has the peer, and has saved it unless its config
    /// file names the address. It does not mean the session is up. A daemon
    /// older than this answer (one that does not list
    /// `FEATURE_PEER_ADD_CONFIRMED`) returns `Ok` before it applies the peer.
    ///
    /// [`AddPeerOutcome::warnings`] is worth showing to whoever asked for the
    /// peer: settings that are allowed, but may not do what was meant.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`], with nothing added, for:
    ///
    /// - `INVALID_ARGUMENT`: a malformed address, `remote_as = 0`,
    ///   `remote_as = 23456 (AS_TRANS)`, or a setting the daemon's config file
    ///   would be refused for. The message names each;
    /// - `FAILED_PRECONDITION`: the address is still being removed; retry once
    ///   [`list_peers`](Self::list_peers) no longer shows it;
    /// - `INTERNAL`: the peer could not be saved, or its TCP MD5 key could not
    ///   be put on the daemon's listener. The message says which.
    ///
    /// After `UNAVAILABLE`, a deadline or a lost connection the peer may have
    /// been added: call again, which is safe.
    fn add_peer(
        &mut self,
        params: AddPeerParams,
    ) -> impl Future<Output = Result<AddPeerOutcome, ClientError>> + Send;

    /// Remove a BGP peer at runtime.
    ///
    /// Sends a Cease / Peer De-configured NOTIFICATION to the peer (RFC 4486
    /// §4; inside a Hard Reset when both speakers set the RFC 8538 "N" bit),
    /// withdraws all routes received from it, and removes it from the daemon's
    /// configuration. The peer's `shutdown_message` is not sent.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`] with `INVALID_ARGUMENT` for a malformed
    /// address, or `NOT_FOUND` if the address is not a configured peer.
    fn remove_peer(
        &mut self,
        address: IpAddr,
    ) -> impl Future<Output = Result<(), ClientError>> + Send;

    /// Send a ROUTE-REFRESH to the peer for the given address family (RFC 2918).
    ///
    /// `afi_safi` is `"ipv4"` or `"ipv6"`.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`] with `NOT_FOUND` if the peer is not
    /// configured, `FAILED_PRECONDITION` if the session is not Established or
    /// if the peer did not negotiate the Route Refresh capability, and
    /// `ABORTED` if the session's command queue is full: nothing was queued,
    /// so call again after a pause.
    fn soft_reset(
        &mut self,
        address: IpAddr,
        afi_safi: &str,
    ) -> impl Future<Output = Result<(), ClientError>> + Send;

    /// Start a peer's session that the daemon is holding down, keeping the
    /// peer's settings (RFC 4271 §8.1.2 `ManualStart`): after a
    /// maximum-prefix limit, or once RFC 4486 §4's bound on consecutive
    /// automatic restarts is reached. A session that is not held down is
    /// unaffected.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`] with `NOT_FOUND` if the peer is not
    /// configured, `FAILED_PRECONDITION` if it is being removed, has no
    /// session, or the daemon holds every session until `CompleteReplay`, and
    /// `UNAVAILABLE` if the session is busy (retry).
    fn start_peer(
        &mut self,
        address: IpAddr,
    ) -> impl Future<Output = Result<(), ClientError>> + Send;

    /// Return RTR session status and ROA cache statistics.
    ///
    /// `enabled: false` if `[daemon.rpki]` is not configured on the daemon —
    /// this is not an error, just an empty/disabled status.
    fn get_rpki_status(&mut self) -> impl Future<Output = Result<RpkiStatus, ClientError>> + Send;

    /// Validate a single `(prefix, origin AS)` pair against the daemon's
    /// live ROA cache (RFC 6811 §2). Read-only — does not affect route
    /// processing.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`] with `FAILED_PRECONDITION` if RPKI is not
    /// configured on the daemon, or `INVALID_ARGUMENT` if `prefix` is not
    /// valid CIDR notation. Returns [`ClientError::Convert`] if the response
    /// names none of the three states.
    fn validate_roa(
        &mut self,
        prefix: &str,
        origin_as: u32,
    ) -> impl Future<Output = Result<RoaValidity, ClientError>> + Send;
}

// ── Implementation for the real client ───────────────────────────────────────

impl DaemonClient for IronbgpClient {
    /// Return the operational state of every configured BGP peer.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`] on gRPC failure, or
    /// [`ClientError::Convert`] if the server returns malformed data.
    async fn list_peers(&mut self) -> Result<Vec<PeerState>, ClientError> {
        let resp = self
            .peers
            .list_peers(ListPeersRequest {})
            .await?
            .into_inner();

        resp.peers
            .into_iter()
            .map(|p| PeerState::try_from(p).map_err(ClientError::from))
            .collect()
    }

    /// Return the operational state of a single peer identified by its address.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`] with status `NOT_FOUND` if the address is
    /// not a configured peer, `INVALID_ARGUMENT` if it is not a valid IP
    /// address, or [`ClientError::Convert`] if the server returns malformed
    /// data.
    async fn get_peer(&mut self, address: IpAddr) -> Result<PeerState, ClientError> {
        let resp = self
            .peers
            .get_peer(GetPeerRequest {
                address: address.to_string(),
            })
            .await?
            .into_inner();

        PeerState::try_from(resp).map_err(ClientError::from)
    }

    async fn list_routes(&mut self, peer: Option<IpAddr>) -> Result<Vec<Route>, ClientError> {
        self.list_all_routes(peer).await
    }

    async fn list_all_routes(&mut self, peer: Option<IpAddr>) -> Result<Vec<Route>, ClientError> {
        /// Routes per request at most; the daemon also ends a page by size.
        const PAGE_SIZE: NonZeroU32 = NonZeroU32::new(5_000).unwrap();
        let peer_address = peer.map_or_else(String::new, |a| a.to_string());
        let mut pages = RoutePages::new(self, peer_address, PAGE_SIZE);
        let mut all = Vec::new();
        while let Some(page) = pages.next_page().await? {
            all.extend(page);
        }
        Ok(all)
    }

    /// Return the best route for a single prefix, or [`None`] if no route
    /// exists.
    ///
    /// `prefix` must be valid CIDR notation, e.g. `"10.0.0.0/8"`.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`] with status `INVALID_ARGUMENT` if
    /// `prefix` is not valid CIDR, or [`ClientError::Convert`] if the server
    /// returns malformed data.
    async fn get_best_route(&mut self, prefix: &str) -> Result<Option<Route>, ClientError> {
        let resp = self
            .rib
            .get_best_route(GetBestRouteRequest {
                prefix: prefix.into(),
            })
            .await?
            .into_inner();

        Ok(crate::convert::best_route(resp)?)
    }

    /// Return all candidate routes (from every peer) for a single prefix.
    ///
    /// Candidates are routes that passed import policy and are tracked in the
    /// Loc-RIB candidate map.  Use [`get_best_route`] to identify which
    /// candidate won best-path selection.
    ///
    /// [`get_best_route`]: Self::get_best_route
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`] with status `INVALID_ARGUMENT` if
    /// `prefix` is not valid CIDR, or [`ClientError::Convert`] if the server
    /// returns malformed data.
    async fn list_candidates(&mut self, prefix: &str) -> Result<Vec<Route>, ClientError> {
        let resp = self
            .rib
            .list_candidates(ListCandidatesRequest {
                prefix: prefix.into(),
            })
            .await?
            .into_inner();

        resp.routes
            .into_iter()
            .map(|r| Route::try_from(r).map_err(ClientError::from))
            .collect()
    }

    /// Replace the import-policy default for `peer` and immediately
    /// re-evaluate the peer's Adj-RIB-In against the new policy.  Routes that
    /// change accepted/rejected status are reflected in the Loc-RIB, and the
    /// resulting best-path changes are propagated to all established peers.
    ///
    /// `accept` — `true` to set the default to **Accept**, `false` for **Reject**.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`] with status `INVALID_ARGUMENT` if `peer`
    /// is not a valid IP address, `NOT_FOUND` if it is not a configured peer.
    async fn set_import_default(&mut self, peer: &str, accept: bool) -> Result<(), ClientError> {
        let action = if accept {
            PolicyAction::Accept as i32
        } else {
            PolicyAction::Reject as i32
        };
        self.policy
            .set_import_default(SetImportDefaultRequest {
                peer_address: peer.into(),
                action,
            })
            .await?;
        Ok(())
    }

    /// Replace the export-policy default for `peer` and immediately
    /// re-evaluate the Loc-RIB for that peer against the new policy.  The peer
    /// receives UPDATEs for newly accepted prefixes and WITHDRAWs for newly
    /// rejected ones.  Has no effect on the wire if the peer is not currently
    /// established.
    ///
    /// `accept` — `true` to set the default to **Accept**, `false` for **Reject**.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`] with status `INVALID_ARGUMENT` if `peer`
    /// is not a valid IP address, `NOT_FOUND` if it is not a configured peer.
    async fn set_export_default(&mut self, peer: &str, accept: bool) -> Result<(), ClientError> {
        let action = if accept {
            PolicyAction::Accept as i32
        } else {
            PolicyAction::Reject as i32
        };
        self.policy
            .set_export_default(SetExportDefaultRequest {
                peer_address: peer.into(),
                action,
            })
            .await?;
        Ok(())
    }

    async fn list_stored_policies(&mut self) -> Result<Vec<StoredPolicy>, ClientError> {
        let response = self
            .policy
            .list_stored_policies(ListStoredPoliciesRequest {})
            .await?
            .into_inner();
        response
            .policies
            .into_iter()
            .map(|p| StoredPolicy::try_from(p).map_err(ClientError::from))
            .collect()
    }

    async fn clear_stored_policy(
        &mut self,
        peer: IpAddr,
        direction: PolicyDirection,
    ) -> Result<(), ClientError> {
        let direction = match direction {
            PolicyDirection::Import => ProtoPolicyDirection::Import,
            PolicyDirection::Export => ProtoPolicyDirection::Export,
        };
        self.policy
            .clear_stored_policy(ClearStoredPolicyRequest {
                peer_address: peer.to_string(),
                direction: direction as i32,
            })
            .await?;
        Ok(())
    }

    fn expect_daemon_instance(&mut self, instance: Option<DaemonInstanceId>) {
        IronbgpClient::expect_daemon_instance(self, instance);
    }

    async fn originate_route(
        &mut self,
        params: OriginateRouteParams,
    ) -> Result<Vec<AdvertisedNextHop>, ClientError> {
        IronbgpClient::originate_route(self, params).await
    }

    async fn originate_routes(
        &mut self,
        routes: Vec<OriginateRouteParams>,
    ) -> Result<OriginateRoutesOutcome, ClientError> {
        IronbgpClient::originate_routes(self, routes).await
    }

    async fn withdraw_originated_route(&mut self, prefix: &str) -> Result<(), ClientError> {
        IronbgpClient::withdraw_originated_route(self, prefix).await
    }

    async fn withdraw_originated_routes(
        &mut self,
        prefixes: Vec<String>,
    ) -> Result<u32, ClientError> {
        IronbgpClient::withdraw_originated_routes(self, prefixes).await
    }

    async fn originate_urgent_routes(
        &mut self,
        routes: Vec<OriginateRouteParams>,
    ) -> Result<OriginateRoutesOutcome, ClientError> {
        IronbgpClient::originate_urgent_routes(self, routes).await
    }

    async fn withdraw_urgent_routes(&mut self, prefixes: Vec<String>) -> Result<u32, ClientError> {
        IronbgpClient::withdraw_urgent_routes(self, prefixes).await
    }

    async fn list_originated_routes(&mut self) -> Result<Vec<Route>, ClientError> {
        IronbgpClient::list_originated_routes(self).await
    }

    async fn originated_routes(&mut self) -> Result<OriginatedRoutes, ClientError> {
        IronbgpClient::originated_routes(self).await
    }

    async fn complete_replay(
        &mut self,
        instance: &DaemonInstanceId,
    ) -> Result<ReplayOutcome, ClientError> {
        let response = self
            .peers
            .complete_replay(CompleteReplayRequest {
                daemon_instance_id: instance.0.clone(),
            })
            .await?
            .into_inner();
        Ok(ReplayOutcome::try_from(response.outcome)?)
    }

    async fn originated_routes_page(
        &mut self,
        page_size: NonZeroU32,
        page_token: Option<&str>,
    ) -> Result<OriginatedRoutesPage, ClientError> {
        IronbgpClient::originated_routes_page(self, page_size, page_token).await
    }

    async fn origination_limits(&mut self) -> Result<OriginationLimits, ClientError> {
        IronbgpClient::origination_limits(self).await
    }

    async fn get_export_status(
        &mut self,
        peer: IpAddr,
        prefixes: Vec<String>,
        expect: ExpectedScope,
    ) -> Result<ExportReadback, ClientError> {
        IronbgpClient::get_export_status(self, peer, prefixes, expect).await
    }

    async fn watch_routes(
        &mut self,
        peer: Option<&str>,
    ) -> Result<BoxStream<RouteEvent>, ClientError> {
        let stream = self
            .rib
            .watch_routes(WatchRoutesRequest {
                peer_address: peer.unwrap_or("").to_owned(),
            })
            .await?
            .into_inner();

        Ok(crate::watch::until_first_error(stream))
    }

    async fn watch_peers(&mut self) -> Result<BoxStream<PeerEvent>, ClientError> {
        let stream = self
            .peers
            .watch_peers(WatchPeersRequest {})
            .await?
            .into_inner();

        Ok(crate::watch::until_first_error(stream))
    }

    async fn add_peer(&mut self, params: AddPeerParams) -> Result<AddPeerOutcome, ClientError> {
        IronbgpClient::add_peer(self, params).await
    }

    async fn remove_peer(&mut self, address: IpAddr) -> Result<(), ClientError> {
        self.peers
            .remove_peer(RemovePeerRequest {
                address: address.to_string(),
            })
            .await?;
        Ok(())
    }

    async fn soft_reset(&mut self, address: IpAddr, afi_safi: &str) -> Result<(), ClientError> {
        self.peers
            .soft_reset(SoftResetRequest {
                address: address.to_string(),
                afi_safi: afi_safi.to_string(),
            })
            .await?;
        Ok(())
    }

    async fn start_peer(&mut self, address: IpAddr) -> Result<(), ClientError> {
        self.peers
            .start_peer(StartPeerRequest {
                address: address.to_string(),
            })
            .await?;
        Ok(())
    }

    /// Return RTR session status and ROA cache statistics.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`] on gRPC failure.
    async fn get_rpki_status(&mut self) -> Result<RpkiStatus, ClientError> {
        let resp = self
            .rpki
            .get_rpki_status(GetRpkiStatusRequest {})
            .await?
            .into_inner();
        Ok(RpkiStatus::from(resp))
    }

    /// Validate a single `(prefix, origin AS)` pair against the daemon's live
    /// ROA cache.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`] with `FAILED_PRECONDITION` if RPKI is not
    /// configured on the daemon, `INVALID_ARGUMENT` if `prefix` is not valid
    /// CIDR notation, or [`ClientError::Convert`] if the server returns an
    /// unrecognized validity state.
    async fn validate_roa(
        &mut self,
        prefix: &str,
        origin_as: u32,
    ) -> Result<RoaValidity, ClientError> {
        let resp = self
            .rpki
            .validate_roa(ValidateRoaRequest {
                prefix: prefix.to_string(),
                origin_as,
            })
            .await?
            .into_inner();
        RoaValidity::try_from(resp.state).map_err(ClientError::from)
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use super::*;

    // Minimal mock that returns fixed values for every method.
    struct StubClient;

    impl DaemonClient for StubClient {
        async fn list_peers(&mut self) -> Result<Vec<PeerState>, ClientError> {
            Ok(vec![])
        }

        async fn get_peer(&mut self, _address: IpAddr) -> Result<PeerState, ClientError> {
            Err(ClientError::Rpc(tonic::Status::not_found("no peer")))
        }

        async fn list_routes(&mut self, _peer: Option<IpAddr>) -> Result<Vec<Route>, ClientError> {
            Ok(vec![])
        }

        async fn list_all_routes(
            &mut self,
            _peer: Option<IpAddr>,
        ) -> Result<Vec<Route>, ClientError> {
            Ok(vec![])
        }

        async fn get_best_route(&mut self, _prefix: &str) -> Result<Option<Route>, ClientError> {
            Ok(None)
        }

        async fn list_candidates(&mut self, _prefix: &str) -> Result<Vec<Route>, ClientError> {
            Ok(vec![])
        }

        async fn set_import_default(
            &mut self,
            _peer: &str,
            _accept: bool,
        ) -> Result<(), ClientError> {
            Ok(())
        }

        async fn list_stored_policies(&mut self) -> Result<Vec<StoredPolicy>, ClientError> {
            Ok(vec![])
        }

        async fn clear_stored_policy(
            &mut self,
            _: IpAddr,
            _: PolicyDirection,
        ) -> Result<(), ClientError> {
            Ok(())
        }

        async fn set_export_default(
            &mut self,
            _peer: &str,
            _accept: bool,
        ) -> Result<(), ClientError> {
            Ok(())
        }

        fn expect_daemon_instance(&mut self, _: Option<DaemonInstanceId>) {}

        async fn originate_route(
            &mut self,
            _: OriginateRouteParams,
        ) -> Result<Vec<AdvertisedNextHop>, ClientError> {
            Ok(Vec::new())
        }

        async fn originate_routes(
            &mut self,
            routes: Vec<OriginateRouteParams>,
        ) -> Result<OriginateRoutesOutcome, ClientError> {
            Ok(OriginateRoutesOutcome {
                count: u32::try_from(routes.len()).unwrap_or(u32::MAX),
            })
        }

        async fn withdraw_originated_route(&mut self, _: &str) -> Result<(), ClientError> {
            Ok(())
        }

        async fn withdraw_originated_routes(
            &mut self,
            prefixes: Vec<String>,
        ) -> Result<u32, ClientError> {
            Ok(u32::try_from(prefixes.len()).unwrap_or(u32::MAX))
        }

        async fn originate_urgent_routes(
            &mut self,
            routes: Vec<OriginateRouteParams>,
        ) -> Result<OriginateRoutesOutcome, ClientError> {
            self.originate_routes(routes).await
        }

        async fn withdraw_urgent_routes(
            &mut self,
            prefixes: Vec<String>,
        ) -> Result<u32, ClientError> {
            self.withdraw_originated_routes(prefixes).await
        }

        async fn complete_replay(
            &mut self,
            _: &DaemonInstanceId,
        ) -> Result<ReplayOutcome, ClientError> {
            Ok(ReplayOutcome::NotEnabled)
        }

        async fn originated_routes_page(
            &mut self,
            _: NonZeroU32,
            _: Option<&str>,
        ) -> Result<OriginatedRoutesPage, ClientError> {
            Ok(OriginatedRoutesPage {
                daemon_instance_id: None,
                routes: vec![],
                next_page_token: None,
            })
        }

        async fn origination_limits(&mut self) -> Result<OriginationLimits, ClientError> {
            Err(ClientError::Unsupported("GetOriginationLimits"))
        }

        async fn get_export_status(
            &mut self,
            _: IpAddr,
            _: Vec<String>,
            _: ExpectedScope,
        ) -> Result<ExportReadback, ClientError> {
            Err(ClientError::Unsupported("GetExportStatus"))
        }

        async fn originated_routes(&mut self) -> Result<OriginatedRoutes, ClientError> {
            Ok(OriginatedRoutes {
                daemon_instance_id: None,
                routes: vec![],
            })
        }

        async fn list_originated_routes(&mut self) -> Result<Vec<Route>, ClientError> {
            Ok(vec![])
        }

        async fn watch_routes(
            &mut self,
            _peer: Option<&str>,
        ) -> Result<BoxStream<RouteEvent>, ClientError> {
            Ok(Box::pin(futures::stream::empty()))
        }

        async fn watch_peers(&mut self) -> Result<BoxStream<PeerEvent>, ClientError> {
            Ok(Box::pin(futures::stream::empty()))
        }

        async fn add_peer(&mut self, _: AddPeerParams) -> Result<AddPeerOutcome, ClientError> {
            Ok(AddPeerOutcome::default())
        }

        async fn remove_peer(&mut self, _: IpAddr) -> Result<(), ClientError> {
            Ok(())
        }

        async fn soft_reset(&mut self, _: IpAddr, _: &str) -> Result<(), ClientError> {
            Ok(())
        }

        async fn start_peer(&mut self, _: IpAddr) -> Result<(), ClientError> {
            Ok(())
        }

        async fn get_rpki_status(&mut self) -> Result<RpkiStatus, ClientError> {
            Ok(RpkiStatus {
                enabled: false,
                connected: false,
                rtr_version: String::new(),
                serial: None,
                roa_count: 0,
                last_update_unix: None,
                last_error: None,
            })
        }

        async fn validate_roa(&mut self, _: &str, _: u32) -> Result<RoaValidity, ClientError> {
            Ok(RoaValidity::NotFound)
        }
    }

    use crate::types::{Origin, OriginateRouteParams};

    fn make_params() -> OriginateRouteParams {
        OriginateRouteParams {
            prefix: "1.2.3.4/32".into(),
            next_hop: "10.0.0.1".into(),
            origin: Origin::Igp,
            communities: vec![],
            large_communities: vec![],
            extended_communities: vec![],
            local_pref: None,
            med: None,
            next_hop_requirement: Default::default(),
        }
    }

    /// Each method of `StubClient` returns the correct value as documented.
    #[tokio::test]
    async fn stub_client_returns_correct_values() {
        let mut c = StubClient;

        assert_eq!(c.list_peers().await.unwrap(), vec![]);
        assert_eq!(c.list_routes(None).await.unwrap(), vec![]);
        assert_eq!(
            c.list_routes(Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))))
                .await
                .unwrap(),
            vec![]
        );
        assert_eq!(c.list_all_routes(None).await.unwrap(), vec![]);
        assert_eq!(c.get_best_route("10.0.0.0/8").await.unwrap(), None);
        assert_eq!(c.list_candidates("10.0.0.0/8").await.unwrap(), vec![]);
        assert!(c.set_import_default("10.0.0.1", true).await.is_ok());
        assert!(c.set_export_default("10.0.0.1", false).await.is_ok());
        assert!(c.originate_route(make_params()).await.is_ok());
        assert_eq!(
            c.originate_routes(vec![make_params(), make_params()])
                .await
                .unwrap()
                .count,
            2
        );
        assert!(c.withdraw_originated_route("1.2.3.4/32").await.is_ok());
        assert_eq!(
            c.withdraw_originated_routes(vec!["1.2.3.4/32".into(), "5.6.7.8/32".into()])
                .await
                .unwrap(),
            2
        );
        assert_eq!(c.list_originated_routes().await.unwrap(), vec![]);
        assert!(c.watch_routes(None).await.is_ok());
        assert!(c.watch_routes(Some("10.0.0.1")).await.is_ok());
        assert!(c.watch_peers().await.is_ok());
        assert!(
            c.add_peer(AddPeerParams::new(
                IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
                65001
            ))
            .await
            .is_ok()
        );
        assert!(
            c.remove_peer(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)))
                .await
                .is_ok()
        );
        assert!(
            c.soft_reset(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), "ipv4")
                .await
                .is_ok()
        );

        let err = c
            .get_peer(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)))
            .await
            .unwrap_err();
        assert!(matches!(err, ClientError::Rpc(_)));

        let status = c.get_rpki_status().await.unwrap();
        assert!(!status.enabled);
        assert!(!status.connected);

        assert_eq!(
            c.validate_roa("10.0.0.0/8", 65001).await.unwrap(),
            RoaValidity::NotFound
        );
    }

    /// A function generic over [`DaemonClient`] compiles and dispatches correctly.
    ///
    /// Validates that the trait bound and `impl Future + Send` constraints are
    /// usable from call sites that don't know the concrete type.
    #[tokio::test]
    async fn trait_works_as_generic_bound() {
        async fn count_peers<C: DaemonClient>(client: &mut C) -> usize {
            client.list_peers().await.unwrap_or_default().len()
        }

        let mut c = StubClient;
        assert_eq!(count_peers(&mut c).await, 0);
    }

    /// `impl DaemonClient for IronbgpClient` contains the real gRPC logic.
    /// `connect_lazy` does not open a socket, so constructing the client succeeds
    /// even without a daemon running.  Every call fails with `ClientError::Rpc`
    /// (connection refused), exercising each method body in the trait impl.
    #[tokio::test]
    async fn daemon_client_impl_exercises_each_method() {
        // Port 1 is reserved and will always refuse connections.
        let mut c = crate::IronbgpClient::connect("http://127.0.0.1:1").unwrap();

        assert!(matches!(c.list_peers().await, Err(ClientError::Rpc(_))));
        assert!(matches!(
            c.get_peer(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))).await,
            Err(ClientError::Rpc(_))
        ));
        assert!(matches!(
            c.list_routes(None).await,
            Err(ClientError::Rpc(_))
        ));
        assert!(matches!(
            c.get_best_route("10.0.0.0/8").await,
            Err(ClientError::Rpc(_))
        ));
        assert!(matches!(
            c.list_candidates("10.0.0.0/8").await,
            Err(ClientError::Rpc(_))
        ));
        assert!(matches!(
            c.set_import_default("10.0.0.1", true).await,
            Err(ClientError::Rpc(_))
        ));
        assert!(matches!(
            c.set_export_default("10.0.0.1", false).await,
            Err(ClientError::Rpc(_))
        ));
        assert!(matches!(
            c.originate_route(make_params()).await,
            Err(ClientError::Rpc(_))
        ));
        assert!(matches!(
            c.originate_routes(vec![make_params()]).await,
            Err(ClientError::Rpc(_))
        ));
        assert!(matches!(
            c.withdraw_originated_route("1.2.3.4/32").await,
            Err(ClientError::Rpc(_))
        ));
        assert!(matches!(
            c.withdraw_originated_routes(vec!["1.2.3.4/32".into()])
                .await,
            Err(ClientError::Rpc(_))
        ));
        assert!(matches!(
            c.withdraw_urgent_routes(vec!["1.2.3.4/32".into()]).await,
            Err(ClientError::Rpc(_))
        ));
        assert!(matches!(
            c.list_originated_routes().await,
            Err(ClientError::Rpc(_))
        ));
        assert!(matches!(
            DaemonClient::originated_routes_page(&mut c, NonZeroU32::MIN, None).await,
            Err(ClientError::Rpc(_))
        ));
        assert!(matches!(
            DaemonClient::origination_limits(&mut c).await,
            Err(ClientError::Rpc(_))
        ));
        assert!(matches!(
            DaemonClient::get_export_status(
                &mut c,
                IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
                vec!["10.0.0.0/8".into()],
                ExpectedScope::default(),
            )
            .await,
            Err(ClientError::Rpc(_))
        ));
        assert!(matches!(
            c.list_all_routes(None).await,
            Err(ClientError::Rpc(_))
        ));
        assert!(matches!(
            c.watch_routes(None).await,
            Err(ClientError::Rpc(_))
        ));
        assert!(matches!(c.watch_peers().await, Err(ClientError::Rpc(_))));
        assert!(matches!(
            c.add_peer(AddPeerParams::new(
                IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
                65001
            ))
            .await,
            Err(ClientError::Rpc(_))
        ));
        assert!(matches!(
            c.remove_peer(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))).await,
            Err(ClientError::Rpc(_))
        ));
        assert!(matches!(
            c.soft_reset(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), "ipv4")
                .await,
            Err(ClientError::Rpc(_))
        ));
        assert!(matches!(
            c.get_rpki_status().await,
            Err(ClientError::Rpc(_))
        ));
        assert!(matches!(
            c.validate_roa("10.0.0.0/8", 65001).await,
            Err(ClientError::Rpc(_))
        ));
    }

    /// `list_all_routes` can be called through the trait bound and accumulates
    /// results from each call.
    ///
    /// The real pagination loop lives in `IronbgpClient::list_all_routes` and
    /// issues multiple gRPC requests; testing that loop end-to-end requires a mock
    /// gRPC server and belongs in an integration test.  This test verifies that the
    /// method is callable through the trait and that a mock implementation that
    /// tracks call count works correctly — exercising the RPIT bound.
    #[tokio::test]
    async fn list_all_routes_callable_through_trait_and_tracks_calls() {
        use std::sync::{Arc, Mutex};

        struct CountingClient {
            call_count: Arc<Mutex<u32>>,
        }

        impl DaemonClient for CountingClient {
            async fn list_peers(&mut self) -> Result<Vec<PeerState>, ClientError> {
                Ok(vec![])
            }
            async fn get_peer(&mut self, _: IpAddr) -> Result<PeerState, ClientError> {
                Err(ClientError::Rpc(tonic::Status::not_found("")))
            }
            async fn list_routes(&mut self, _: Option<IpAddr>) -> Result<Vec<Route>, ClientError> {
                Ok(vec![])
            }
            async fn list_all_routes(
                &mut self,
                _: Option<IpAddr>,
            ) -> Result<Vec<Route>, ClientError> {
                *self.call_count.lock().unwrap() += 1;
                Ok(vec![])
            }
            async fn get_best_route(&mut self, _: &str) -> Result<Option<Route>, ClientError> {
                Ok(None)
            }
            async fn list_candidates(&mut self, _: &str) -> Result<Vec<Route>, ClientError> {
                Ok(vec![])
            }
            async fn set_import_default(&mut self, _: &str, _: bool) -> Result<(), ClientError> {
                Ok(())
            }
            async fn list_stored_policies(&mut self) -> Result<Vec<StoredPolicy>, ClientError> {
                Ok(vec![])
            }

            async fn clear_stored_policy(
                &mut self,
                _: IpAddr,
                _: PolicyDirection,
            ) -> Result<(), ClientError> {
                Ok(())
            }

            async fn set_export_default(&mut self, _: &str, _: bool) -> Result<(), ClientError> {
                Ok(())
            }
            fn expect_daemon_instance(&mut self, _: Option<DaemonInstanceId>) {}

            async fn originate_route(
                &mut self,
                _: OriginateRouteParams,
            ) -> Result<Vec<AdvertisedNextHop>, ClientError> {
                Ok(Vec::new())
            }
            async fn originate_routes(
                &mut self,
                r: Vec<OriginateRouteParams>,
            ) -> Result<OriginateRoutesOutcome, ClientError> {
                Ok(OriginateRoutesOutcome {
                    count: u32::try_from(r.len()).unwrap_or(u32::MAX),
                })
            }
            async fn withdraw_originated_route(&mut self, _: &str) -> Result<(), ClientError> {
                Ok(())
            }
            async fn withdraw_originated_routes(
                &mut self,
                p: Vec<String>,
            ) -> Result<u32, ClientError> {
                Ok(u32::try_from(p.len()).unwrap_or(u32::MAX))
            }
            async fn originate_urgent_routes(
                &mut self,
                routes: Vec<OriginateRouteParams>,
            ) -> Result<OriginateRoutesOutcome, ClientError> {
                self.originate_routes(routes).await
            }
            async fn withdraw_urgent_routes(&mut self, p: Vec<String>) -> Result<u32, ClientError> {
                self.withdraw_originated_routes(p).await
            }
            async fn complete_replay(
                &mut self,
                _: &DaemonInstanceId,
            ) -> Result<ReplayOutcome, ClientError> {
                Ok(ReplayOutcome::NotEnabled)
            }
            async fn originated_routes_page(
                &mut self,
                _: NonZeroU32,
                _: Option<&str>,
            ) -> Result<OriginatedRoutesPage, ClientError> {
                Ok(OriginatedRoutesPage {
                    daemon_instance_id: None,
                    routes: vec![],
                    next_page_token: None,
                })
            }
            async fn origination_limits(&mut self) -> Result<OriginationLimits, ClientError> {
                Err(ClientError::Unsupported("GetOriginationLimits"))
            }
            async fn get_export_status(
                &mut self,
                _: IpAddr,
                _: Vec<String>,
                _: ExpectedScope,
            ) -> Result<ExportReadback, ClientError> {
                Err(ClientError::Unsupported("GetExportStatus"))
            }

            async fn originated_routes(&mut self) -> Result<OriginatedRoutes, ClientError> {
                Ok(OriginatedRoutes {
                    daemon_instance_id: None,
                    routes: vec![],
                })
            }

            async fn list_originated_routes(&mut self) -> Result<Vec<Route>, ClientError> {
                Ok(vec![])
            }
            async fn watch_routes(
                &mut self,
                _: Option<&str>,
            ) -> Result<BoxStream<RouteEvent>, ClientError> {
                Ok(Box::pin(futures::stream::empty()))
            }
            async fn watch_peers(&mut self) -> Result<BoxStream<PeerEvent>, ClientError> {
                Ok(Box::pin(futures::stream::empty()))
            }
            async fn add_peer(&mut self, _: AddPeerParams) -> Result<AddPeerOutcome, ClientError> {
                Ok(AddPeerOutcome::default())
            }
            async fn remove_peer(&mut self, _: IpAddr) -> Result<(), ClientError> {
                Ok(())
            }
            async fn soft_reset(&mut self, _: IpAddr, _: &str) -> Result<(), ClientError> {
                Ok(())
            }
            async fn start_peer(&mut self, _: IpAddr) -> Result<(), ClientError> {
                Ok(())
            }
            async fn get_rpki_status(&mut self) -> Result<RpkiStatus, ClientError> {
                Ok(RpkiStatus {
                    enabled: false,
                    connected: false,
                    rtr_version: String::new(),
                    serial: None,
                    roa_count: 0,
                    last_update_unix: None,
                    last_error: None,
                })
            }
            async fn validate_roa(&mut self, _: &str, _: u32) -> Result<RoaValidity, ClientError> {
                Ok(RoaValidity::NotFound)
            }
        }

        let call_count = Arc::new(Mutex::new(0u32));
        let mut client = CountingClient {
            call_count: Arc::clone(&call_count),
        };

        let routes = client.list_all_routes(None).await.unwrap();
        assert!(routes.is_empty());
        let routes = client
            .list_all_routes(Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))))
            .await
            .unwrap();
        assert!(routes.is_empty());

        assert_eq!(
            *call_count.lock().unwrap(),
            2,
            "list_all_routes must be called once per invocation"
        );

        // CountingClient implements the full DaemonClient trait (required to
        // satisfy the bound), but this test's focus is list_all_routes's call
        // counting above. Exercise the remaining canned-response methods here
        // too, so this local stub isn't left provably untested.
        assert!(client.list_peers().await.unwrap().is_empty());
        assert!(matches!(
            client
                .get_peer(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)))
                .await,
            Err(ClientError::Rpc(_))
        ));
        assert!(client.list_routes(None).await.unwrap().is_empty());
        assert_eq!(client.get_best_route("10.0.0.0/8").await.unwrap(), None);
        assert!(
            client
                .list_candidates("10.0.0.0/8")
                .await
                .unwrap()
                .is_empty()
        );
        assert!(client.set_import_default("10.0.0.1", true).await.is_ok());
        assert!(client.set_export_default("10.0.0.1", false).await.is_ok());
        assert!(client.originate_route(make_params()).await.is_ok());
        assert_eq!(
            client
                .originate_routes(vec![make_params(), make_params()])
                .await
                .unwrap()
                .count,
            2
        );
        assert!(client.withdraw_originated_route("1.2.3.4/32").await.is_ok());
        assert_eq!(
            client
                .withdraw_originated_routes(vec!["1.2.3.4/32".into()])
                .await
                .unwrap(),
            1
        );
        assert!(client.list_originated_routes().await.unwrap().is_empty());
        assert!(client.watch_routes(None).await.is_ok());
        assert!(client.watch_peers().await.is_ok());
        assert!(
            client
                .add_peer(AddPeerParams::new(
                    IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
                    65001
                ))
                .await
                .is_ok()
        );
        assert!(
            client
                .remove_peer(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)))
                .await
                .is_ok()
        );
        assert!(
            client
                .soft_reset(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), "ipv4")
                .await
                .is_ok()
        );
        let status = client.get_rpki_status().await.unwrap();
        assert!(!status.enabled);
        assert_eq!(
            client.validate_roa("10.0.0.0/8", 65001).await.unwrap(),
            RoaValidity::NotFound
        );
    }
}
