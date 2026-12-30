//! gRPC client library for the `ironbgp` BGP daemon management API.
//!
//! # Quick start
//!
//! ```rust,no_run
//! use ironbgp_client::{DaemonClient, IronbgpClient};
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let mut client = IronbgpClient::connect("http://127.0.0.1:50051")?;
//!     for peer in client.list_peers().await? {
//!         println!("{} — {:?}", peer.address, peer.session_state);
//!     }
//!     Ok(())
//! }
//! ```
//!
//! # Mutual TLS
//!
//! A daemon with `[daemon.management.tls]` needs a client certificate:
//!
//! ```rust,no_run
//! use ironbgp_client::{ClientTls, IronbgpClient};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! # let _runtime = tokio::runtime::Runtime::new()?;
//! # let _guard = _runtime.enter();
//! let tls = ClientTls::from_files("ca.pem", "client.pem", "client.key")?;
//! let client = IronbgpClient::connect_tls("https://192.0.2.10:50051", &tls)?;
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]

mod client_trait;
mod convert;
pub mod error;
#[doc(hidden)]
pub mod fuzzing;
mod pages;
mod prefix;
mod proto;
mod refusal;
#[cfg(feature = "test-util")]
pub mod test_pki;
#[cfg(feature = "test-util")]
pub mod test_server;
mod tls;
pub mod types;
mod watch;

pub use client_trait::DaemonClient;
pub use pages::OriginatedPages;
pub use tls::ClientTls;

/// Compiles the README's Rust examples as doctests, so that they keep up with
/// the API. Exists only under `cargo test --doc`.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
pub struct ReadmeDoctests;

use std::{num::NonZeroU32, pin::Pin, time::Duration};

use futures::Stream;
use tonic::transport::{Channel, Endpoint};

use error::{ClientError, ConnectError};
use proto::{
    daemon_service_client::DaemonServiceClient,
    origination_service_client::OriginationServiceClient, peer_service_client::PeerServiceClient,
    policy_service_client::PolicyServiceClient, rib_service_client::RibServiceClient,
    rpki_service_client::RpkiServiceClient,
};
use types::{
    AddPeerOutcome, AddPeerParams, NextHopRequirement, OriginateRouteParams, OriginatedNextHop,
};

/// A heap-allocated, `Send` stream of fallible items.
///
/// The return type of [`DaemonClient::watch_peers`] and
/// [`DaemonClient::watch_routes`].  Use this type when you need to name the
/// stream in a variable binding, struct field, or `dyn` context. The watch
/// streams end after their first error.
pub type BoxStream<T> = Pin<Box<dyn Stream<Item = Result<T, ClientError>> + Send>>;

/// The largest response with routes accepted. A single originated route lists
/// as a little more than the request that made it, which the daemon takes up to
/// 4 MiB, so gRPC's default of 4 MiB is not enough.
const ROUTES_DECODE_LIMIT: usize = 8 << 20;

/// While a call is open, a daemon not heard from for this long is sent an
/// HTTP/2 PING. A watch stream is silent while nothing changes, so without it
/// the loss of the daemon's host, which sends nothing either, would never show.
const PING_AFTER: Duration = Duration::from_secs(30);

/// The connection is given up, and its calls fail, if the PING is not answered
/// for this long. The daemon's runtime answers it, whatever its state lock is
/// doing.
const PING_ANSWERED_WITHIN: Duration = Duration::from_secs(20);

fn endpoint(addr: String) -> Result<Endpoint, ConnectError> {
    let endpoint =
        Channel::from_shared(addr).map_err(|e| ConnectError::InvalidEndpoint(e.to_string()))?;
    Ok(endpoint
        .http2_keep_alive_interval(PING_AFTER)
        .keep_alive_timeout(PING_ANSWERED_WITHIN))
}

/// `tonic`'s transport error says only "transport error"; the reason is in its
/// sources.
fn error_chain(error: &dyn std::error::Error) -> String {
    std::iter::successors(Some(error), |e| e.source())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

/// A connected client to a running `ironbgpd` daemon.
///
/// Construct one via [`IronbgpClient::connect`] or
/// [`IronbgpClient::connect_tls`], then call methods from the
/// [`DaemonClient`] trait to query and control the daemon.  The client is cheap
/// to clone — it shares the underlying gRPC channel.
#[derive(Clone)]
pub struct IronbgpClient {
    peers: PeerServiceClient<Channel>,
    rib: RibServiceClient<Channel>,
    policy: PolicyServiceClient<Channel>,
    origination: OriginationServiceClient<Channel>,
    rpki: RpkiServiceClient<Channel>,
    daemon: DaemonServiceClient<Channel>,
    /// The process every origination and withdrawal is meant for.
    expected_instance: Option<types::DaemonInstanceId>,
}

/// The error for `status`, an answer to `method`: a daemon too old to have the
/// method answers `UNIMPLEMENTED`.
fn unless_served(status: tonic::Status, method: &'static str) -> ClientError {
    if status.code() == tonic::Code::Unimplemented {
        ClientError::Unsupported(method)
    } else {
        status.into()
    }
}

impl IronbgpClient {
    /// Connect to an `ironbgpd` daemon in plaintext.
    ///
    /// `addr` should be a URI such as `"http://127.0.0.1:50051"`.  The
    /// underlying TCP connection is lazy — it is not established until the
    /// first RPC is made.
    ///
    /// # Errors
    ///
    /// Returns [`ConnectError::InvalidEndpoint`] if the endpoint URI cannot be
    /// parsed.
    ///
    /// # Panics
    ///
    /// If called outside a Tokio runtime: the lazy channel starts a background
    /// task. The same holds for [`connect_tls`](Self::connect_tls).
    pub fn connect(addr: impl Into<String>) -> Result<Self, ConnectError> {
        Ok(Self::over(endpoint(addr.into())?.connect_lazy()))
    }

    /// Connect to an `ironbgpd` daemon with mutual TLS.
    ///
    /// `addr` must be an `https://` URI.  The daemon's certificate must name
    /// its host, unless [`ClientTls::with_server_name`] says otherwise.  As
    /// with [`connect`](Self::connect), nothing is sent until the first RPC,
    /// so a certificate either side rejects shows up there.
    ///
    /// # Errors
    ///
    /// Returns [`ConnectError::InvalidEndpoint`] if the URI cannot be parsed
    /// or is not `https`, and [`ConnectError::Tls`] if the certificates or key
    /// cannot be used.
    pub fn connect_tls(addr: impl Into<String>, tls: &ClientTls) -> Result<Self, ConnectError> {
        let endpoint = endpoint(addr.into())?;
        // With any other scheme the channel would ignore the TLS configuration
        // and send plaintext.
        if endpoint.uri().scheme_str() != Some("https") {
            return Err(ConnectError::InvalidEndpoint(format!(
                "{} is not an https:// URI",
                endpoint.uri()
            )));
        }
        let channel = endpoint
            .tls_config(tls.config())
            .map_err(|e| ConnectError::Tls(error_chain(&e)))?
            .connect_lazy();
        Ok(Self::over(channel))
    }

    fn over(channel: Channel) -> Self {
        Self {
            peers: PeerServiceClient::new(channel.clone()),
            rib: RibServiceClient::new(channel.clone())
                .max_decoding_message_size(ROUTES_DECODE_LIMIT),
            policy: PolicyServiceClient::new(channel.clone()),
            origination: OriginationServiceClient::new(channel.clone())
                .max_decoding_message_size(ROUTES_DECODE_LIMIT),
            rpki: RpkiServiceClient::new(channel.clone()),
            daemon: DaemonServiceClient::new(channel),
            expected_instance: None,
        }
    }

    /// Fails with [`ClientError::Unsupported`] unless the daemon implements
    /// `feature`.
    ///
    /// proto3 lets a daemon that predates a request field ignore it and
    /// report success, so a request whose meaning depends on such a field
    /// must not be sent until the daemon says it knows it. Asked each time,
    /// not cached: the daemon behind the channel can be replaced by an older
    /// one between calls. A daemon without `GetFeatures` answers
    /// `UNIMPLEMENTED`, which means it implements none of them.
    async fn require(
        &mut self,
        feature: proto::Feature,
        what: &'static str,
    ) -> Result<(), ClientError> {
        let features = match self.daemon.get_features(proto::GetFeaturesRequest {}).await {
            Ok(response) => response.into_inner().features,
            Err(status) if status.code() == tonic::Code::Unimplemented => Vec::new(),
            Err(status) => return Err(status.into()),
        };
        if features.contains(&(feature as i32)) {
            Ok(())
        } else {
            Err(ClientError::Unsupported(what))
        }
    }

    /// Send every origination and withdrawal from now on to the daemon process
    /// `instance` only; `None`, the default, sends them to whichever process
    /// answers.
    ///
    /// The channel reconnects by itself, so after a daemon restart the next
    /// write reaches a new process, which has none of the routes originated
    /// before. Without this it succeeds, and hides that the others are gone.
    /// With it, the daemon refuses the write whole, and
    /// [`ClientError::wrong_daemon_instance`] names the process that answered:
    /// originate the whole set again, and expect that one from then on.
    ///
    /// The ID is the one that [`originated_routes`](Self::originated_routes) or
    /// the first event of a watch stream gave. This sends nothing itself. It
    /// holds for [`originate_route`](Self::originate_route),
    /// [`originate_routes`](Self::originate_routes),
    /// [`withdraw_originated_route`](Self::withdraw_originated_route) and
    /// [`withdraw_originated_routes`](Self::withdraw_originated_routes) on this
    /// client; a clone made later starts with the same expectation and keeps its
    /// own.
    ///
    /// An older daemon would ignore the expectation, so while one is set each of
    /// those calls first asks the daemon whether it honours it, and returns
    /// [`ClientError::Unsupported`], with nothing sent, if it does not.
    pub fn expect_daemon_instance(&mut self, instance: Option<types::DaemonInstanceId>) {
        self.expected_instance = instance;
    }

    /// The expectation for a request, once the daemon is known to honour it.
    async fn require_expected_instance(&mut self) -> Result<Option<String>, ClientError> {
        let Some(instance) = self.expected_instance.clone() else {
            return Ok(None);
        };
        self.require(
            proto::Feature::ExpectDaemonInstance,
            "expect_daemon_instance_id",
        )
        .await?;
        Ok(Some(instance.0))
    }

    /// [`require`](Self::require)s what `routes` depend on.
    async fn require_for_origination(
        &mut self,
        routes: &[OriginateRouteParams],
    ) -> Result<(), ClientError> {
        if routes
            .iter()
            .any(|r| r.next_hop_requirement == NextHopRequirement::Exact)
        {
            self.require(
                proto::Feature::OriginateExactNextHop,
                "next_hop_requirement EXACT",
            )
            .await?;
        }
        Ok(())
    }

    /// Add a dynamic peer; see [`DaemonClient::add_peer`].
    ///
    /// # Errors
    ///
    /// [`ClientError::Unsupported`], with nothing sent, if `params` sets an
    /// originated next-hop mode other than the default, or any later setting
    /// from `advertisement_interval` on, and the daemon does not implement it;
    /// otherwise as the RPC fails.
    pub async fn add_peer(&mut self, params: AddPeerParams) -> Result<AddPeerOutcome, ClientError> {
        // An older daemon would ignore the settings and add the peer with the
        // defaults: without GTSM, say.
        if params.gives_peer_settings() {
            self.require(
                proto::Feature::PeerSettings,
                "AddPeer settings from hold_time to automatic_retry_limit",
            )
            .await?;
        }
        // An older daemon would ignore the limits and add the peer without
        // them: a peer meant to be limited would not be.
        if params.max_prefixes_v4.is_some()
            || params.max_prefixes_v6.is_some()
            || params.max_prefixes_restart.is_some()
        {
            self.require(
                proto::Feature::PeerMaxPrefixes,
                "max_prefixes_v4/_v6/_restart",
            )
            .await?;
        }
        // An older daemon would ignore the limit and send at full speed.
        if params.send_rate_limit.is_some() {
            self.require(proto::Feature::PeerSendRateLimit, "send_rate_limit")
                .await?;
        }
        if params.advertisement_interval.is_some() {
            self.require(
                proto::Feature::PeerAdvertisementInterval,
                "advertisement_interval",
            )
            .await?;
        }
        if params.originated_next_hop_v4 != OriginatedNextHop::Rewrite
            || params.originated_next_hop_v6 != OriginatedNextHop::Rewrite
        {
            self.require(
                proto::Feature::PeerOriginatedNextHop,
                "originated_next_hop_v4/_v6 other than rewrite",
            )
            .await?;
        }
        let response = self
            .peers
            .add_peer(proto::AddPeerRequest::from(params))
            .await?
            .into_inner();
        Ok(AddPeerOutcome {
            warnings: response.warnings,
        })
    }

    /// Inject a single locally originated route into the daemon's Loc-RIB.
    ///
    /// Idempotent: re-originating the same prefix replaces the previous route.
    /// Export policy still applies per peer.
    ///
    /// **Success acknowledges local acceptance only**: the daemon holds the
    /// route, subject to best-path selection and export policy. It does not
    /// mean any peer has received or installed it; a down session, export
    /// policy, an unresolved next hop, a better competing path or MRAI can
    /// each keep a peer from having it now. Whether a receiving router accepts
    /// it has to be checked at that router.
    ///
    /// Returns the next hop in each peer's Adj-RIB-Out entry for the prefix as
    /// the call returns: an observation, which can be a better learned path's
    /// or an earlier advertisement's (see
    /// [`Route::advertised_next_hops`](types::Route::advertised_next_hops)).
    /// **Nor does success mean a peer is sent `params.next_hop`**: by default
    /// an eBGP peer is sent the daemon's own address. Compare the result with
    /// the next hop you gave, or set
    /// [`NextHopRequirement::Exact`] to have
    /// the call fail instead; with it, success also means no established peer
    /// export policy admits is, or later will be, sent this originated route
    /// with another next hop. That does not constrain a competing learned
    /// route for the same prefix, nor require this route to win best-path
    /// selection.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`] with `INVALID_ARGUMENT` if the prefix or
    /// next_hop in `params` is malformed, and with `FAILED_PRECONDITION` if
    /// the next hop is required exactly and an established peer would be sent
    /// this route with another (nothing is originated then). Returns
    /// [`ClientError::Unsupported`], with nothing sent, if the next hop is
    /// required exactly and the daemon is too old to honour that. If the route
    /// would pass the daemon's limit on originated routes it is not originated,
    /// and [`ClientError::origination_limit_exceeded`] gives the numbers.
    pub async fn originate_route(
        &mut self,
        params: OriginateRouteParams,
    ) -> Result<Vec<types::AdvertisedNextHop>, ClientError> {
        self.require_for_origination(std::slice::from_ref(&params))
            .await?;
        let expected = self.require_expected_instance().await?;
        let response = self
            .origination
            .originate_route(proto::OriginateRouteRequest {
                expect_daemon_instance_id: expected,
                ..params.into()
            })
            .await?
            .into_inner();
        Ok(response
            .advertised_next_hops
            .into_iter()
            .map(types::AdvertisedNextHop::try_from)
            .collect::<Result<_, _>>()?)
    }

    /// Batch-inject routes into the daemon's Loc-RIB.
    ///
    /// Every route is checked before any is applied; the daemon then applies
    /// them in order, a few thousand at a time, so the batch is not atomic to
    /// other readers, and a cancelled call may have applied its first routes.
    /// Returns the number of routes accepted. Success means what it means for
    /// [`originate_route`](Self::originate_route). The response does not say
    /// what each peer has for each route: read that with
    /// [`originated_routes`](Self::originated_routes)
    /// ([`Route::advertised_next_hops`](types::Route::advertised_next_hops)).
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`] with `OUT_OF_RANGE` if the encoded request
    /// is over the daemon's 4 MiB limit: nothing is originated then, and the
    /// batch can be split and sent again.
    ///
    /// Returns [`ClientError::Rpc`] with `INVALID_ARGUMENT` if any entry has
    /// a malformed prefix or next_hop, and with `FAILED_PRECONDITION` if any
    /// entry requires its next hop exactly and cannot get it: none is
    /// originated then. `INVALID_ARGUMENT` too if two entries name the same
    /// prefix (host bits ignored) with different routes. Returns
    /// [`ClientError::Unsupported`], with nothing sent, if any entry requires
    /// its next hop exactly and the daemon is too old to honour that. If the
    /// batch would pass the daemon's limit on originated routes none of it is
    /// originated, and [`ClientError::origination_limit_exceeded`] gives the
    /// numbers.
    pub async fn originate_routes(
        &mut self,
        routes: Vec<OriginateRouteParams>,
    ) -> Result<types::OriginateRoutesOutcome, ClientError> {
        self.require_for_origination(&routes).await?;
        let expected = self.require_expected_instance().await?;
        let resp = self
            .origination
            .originate_routes(proto::OriginateRoutesRequest {
                routes: routes
                    .into_iter()
                    .map(proto::OriginateRouteRequest::from)
                    .collect(),
                expect_daemon_instance_id: expected,
            })
            .await?
            .into_inner();
        Ok(types::OriginateRoutesOutcome { count: resp.count })
    }

    /// Withdraw a single locally originated route.
    ///
    /// No-op if the prefix was not previously originated.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`] with `INVALID_ARGUMENT` if `prefix` is not
    /// valid CIDR notation.
    pub async fn withdraw_originated_route(&mut self, prefix: &str) -> Result<(), ClientError> {
        let expected = self.require_expected_instance().await?;
        self.origination
            .withdraw_originated_route(proto::WithdrawOriginatedRouteRequest {
                prefix: prefix.into(),
                expect_daemon_instance_id: expected,
            })
            .await?;
        Ok(())
    }

    /// Batch-withdraw locally originated routes.
    ///
    /// Returns the number of prefixes withdrawn.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`] with `INVALID_ARGUMENT` if any prefix is
    /// not valid CIDR notation.
    pub async fn withdraw_originated_routes(
        &mut self,
        prefixes: Vec<String>,
    ) -> Result<u32, ClientError> {
        let expected = self.require_expected_instance().await?;
        let resp = self
            .origination
            .withdraw_originated_routes(proto::WithdrawOriginatedRoutesRequest {
                prefixes,
                expect_daemon_instance_id: expected,
            })
            .await?
            .into_inner();
        Ok(resp.count)
    }

    /// Originate up to 1,024 routes ahead of what else waits for each peer:
    /// for routes that should reach peers soon, while a large batch or a table
    /// is still being sent. Otherwise as
    /// [`originate_routes`](Self::originate_routes).
    ///
    /// While a peer is owed both, 3 of every 4 UPDATEs it is sent carry urgent
    /// changes. Use a client with a connection of its own for these calls: on
    /// one that is also carrying a large batch, the batch's bytes arrive
    /// first. And do not send the same prefix in an ordinary batch at the same
    /// time: the last change the daemon applies decides, not the urgent one.
    ///
    /// # Errors
    ///
    /// As [`originate_routes`](Self::originate_routes); `OUT_OF_RANGE` also
    /// for more than 1,024 routes, and none is originated then.
    /// [`ClientError::Unsupported`] if the daemon is too old to have the call:
    /// nothing is originated, and `originate_routes` can be used instead.
    pub async fn originate_urgent_routes(
        &mut self,
        routes: Vec<OriginateRouteParams>,
    ) -> Result<types::OriginateRoutesOutcome, ClientError> {
        self.require_for_origination(&routes).await?;
        let expected = self.require_expected_instance().await?;
        let resp = self
            .origination
            .originate_urgent_routes(proto::OriginateRoutesRequest {
                routes: routes
                    .into_iter()
                    .map(proto::OriginateRouteRequest::from)
                    .collect(),
                expect_daemon_instance_id: expected,
            })
            .await
            .map_err(|status| unless_served(status, "OriginateUrgentRoutes"))?
            .into_inner();
        Ok(types::OriginateRoutesOutcome { count: resp.count })
    }

    /// Withdraw up to 1,024 routes, however they were originated, ahead of
    /// what else waits for each peer; see
    /// [`originate_urgent_routes`](Self::originate_urgent_routes). Returns the
    /// number of prefixes withdrawn.
    ///
    /// # Errors
    ///
    /// As [`withdraw_originated_routes`](Self::withdraw_originated_routes);
    /// `OUT_OF_RANGE` also for more than 1,024 prefixes, and none is withdrawn
    /// then. [`ClientError::Unsupported`] if the daemon is too old to have the
    /// call: nothing is withdrawn.
    pub async fn withdraw_urgent_routes(
        &mut self,
        prefixes: Vec<String>,
    ) -> Result<u32, ClientError> {
        let expected = self.require_expected_instance().await?;
        let resp = self
            .origination
            .withdraw_urgent_routes(proto::WithdrawOriginatedRoutesRequest {
                prefixes,
                expect_daemon_instance_id: expected,
            })
            .await
            .map_err(|status| unless_served(status, "WithdrawUrgentRoutes"))?
            .into_inner();
        Ok(resp.count)
    }

    /// Return each family's limit on originated routes, the routes originated
    /// now and the places held by requests in progress, all as of one instant.
    ///
    /// Cheap whatever the size of the table, and answered while the daemon
    /// applies batches. A controller calls it when it starts, and after a
    /// daemon restart, to check its own limit against the daemon's. It need not
    /// be called after a refusal, which carries the same numbers: see
    /// [`ClientError::origination_limit_exceeded`].
    ///
    /// # Errors
    ///
    /// [`ClientError::Unsupported`] if the daemon does not serve it;
    /// [`ClientError::Rpc`] with `ABORTED` if too many reads are in progress
    /// (ask again); [`ClientError::Convert`] on a malformed answer.
    pub async fn origination_limits(&mut self) -> Result<types::OriginationLimits, ClientError> {
        self.require(proto::Feature::OriginationLimits, "GetOriginationLimits")
            .await?;
        let response = self
            .origination
            .get_origination_limits(proto::GetOriginationLimitsRequest {})
            .await?
            .into_inner();
        Ok(response.try_into()?)
    }

    /// Per-peer export readback (ADR-066): for each of `prefixes` (1 to
    /// 1,024, either family), whether `peer` is to hold the selected route,
    /// and how far the daemon has got with it. `expect` pins the answer to a
    /// scope read before: the call fails with `FAILED_PRECONDITION` if the
    /// peer's session or export configuration has changed since.
    ///
    /// `Sent` is a handoff to the local session, never remote installation:
    /// check that at the receiving router.
    ///
    /// # Errors
    ///
    /// [`ClientError::Unsupported`] if the daemon does not serve it;
    /// [`ClientError::Rpc`] with `INVALID_ARGUMENT` (a malformed address or
    /// prefix, or no prefixes or more than 1,024), `NOT_FOUND` (no such
    /// peer), `FAILED_PRECONDITION` (`expect` is not current) or `ABORTED`
    /// (the scope changed while the request was read: ask again);
    /// [`ClientError::Convert`] on a malformed answer.
    pub async fn get_export_status(
        &mut self,
        peer: std::net::IpAddr,
        prefixes: Vec<String>,
        expect: types::ExpectedScope,
    ) -> Result<types::ExportReadback, ClientError> {
        self.require(proto::Feature::ExportStatus, "GetExportStatus")
            .await?;
        let response = self
            .origination
            .get_export_status(proto::GetExportStatusRequest {
                peer_address: peer.to_string(),
                prefixes,
                expect_config_generation: expect.config_generation,
                expect_session_generation: expect.session_generation,
            })
            .await?
            .into_inner();
        Ok(response.try_into()?)
    }

    /// Return all currently originated routes.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`] on gRPC failure, or [`ClientError::Convert`]
    /// if the server returns malformed data.
    pub async fn list_originated_routes(&mut self) -> Result<Vec<types::Route>, ClientError> {
        Ok(self.originated_routes().await?.routes)
    }

    /// Return the originated routes together with the daemon process that holds
    /// them, so that a caller can tell that the daemon restarted.
    ///
    /// The routes are read a page at a time, so any table size fits in the
    /// gRPC message limit, and all pages come from one daemon process. Changes
    /// made while the pages are read may or may not be included.
    ///
    /// # Errors
    ///
    /// As [`list_originated_routes`](Self::list_originated_routes), and
    /// [`ClientError::Rpc`] with `ABORTED` if the daemon restarted during
    /// every attempt.
    pub async fn originated_routes(&mut self) -> Result<types::OriginatedRoutes, ClientError> {
        const ATTEMPTS: u32 = 3;
        /// Routes per request at most; the daemon also ends a page by size.
        const PAGE_SIZE: NonZeroU32 = NonZeroU32::new(2000).unwrap();
        'attempt: for _ in 0..ATTEMPTS {
            let mut pages = OriginatedPages::new(self, PAGE_SIZE);
            let mut routes = Vec::new();
            loop {
                match pages.step().await? {
                    pages::Step::Page(page) => routes.extend(page),
                    pages::Step::Restarted => continue 'attempt,
                    pages::Step::Done => {
                        return Ok(types::OriginatedRoutes {
                            daemon_instance_id: pages.daemon_instance_id().cloned(),
                            routes,
                        });
                    }
                }
            }
        }
        Err(ClientError::Rpc(tonic::Status::aborted(
            "the daemon restarted during every attempt to list its originated routes",
        )))
    }

    /// Read one page of the originated routes: at most `page_size` routes,
    /// starting at `page_token` (`None` for the first page). To read them
    /// all a page at a time, use [`OriginatedPages`].
    ///
    /// # Errors
    ///
    /// As [`DaemonClient::originated_routes_page`].
    pub async fn originated_routes_page(
        &mut self,
        page_size: NonZeroU32,
        page_token: Option<&str>,
    ) -> Result<types::OriginatedRoutesPage, ClientError> {
        let page = self
            .origination
            .list_originated_routes(proto::ListOriginatedRoutesRequest {
                page_size: page_size.get(),
                page_token: page_token.unwrap_or_default().to_owned(),
            })
            .await?
            .into_inner();
        Ok(types::OriginatedRoutesPage {
            daemon_instance_id: Some(page.daemon_instance_id)
                .filter(|i| !i.is_empty())
                .map(types::DaemonInstanceId),
            routes: page
                .routes
                .into_iter()
                .map(types::Route::try_from)
                .collect::<Result<_, _>>()?,
            next_page_token: Some(page.next_page_token).filter(|t| !t.is_empty()),
        })
    }
}
