//! gRPC client library for the `pathvector` BGP daemon management API.
//!
//! # Quick start
//!
//! ```rust,no_run
//! use pathvector_client::{DaemonClient, PathvectorClient};
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let mut client = PathvectorClient::connect("http://127.0.0.1:50051")?;
//!     for peer in client.list_peers().await? {
//!         println!("{} — {:?}", peer.address, peer.session_state);
//!     }
//!     Ok(())
//! }
//! ```

mod client_trait;
mod convert;
pub mod error;
mod proto;
pub mod types;

pub use client_trait::DaemonClient;

use std::pin::Pin;

use futures::Stream;
use tonic::transport::Channel;

use error::{ClientError, ConnectError};
use proto::{
    origination_service_client::OriginationServiceClient, peer_service_client::PeerServiceClient,
    policy_service_client::PolicyServiceClient, rib_service_client::RibServiceClient,
    rpki_service_client::RpkiServiceClient,
};
use types::OriginateRouteParams;

/// A heap-allocated, `Send` stream of fallible items.
///
/// The return type of [`DaemonClient::watch_peers`] and
/// [`DaemonClient::watch_routes`].  Use this type when you need to name the
/// stream in a variable binding, struct field, or `dyn` context.
pub type BoxStream<T> = Pin<Box<dyn Stream<Item = Result<T, ClientError>> + Send>>;

/// The largest origination response accepted. A single originated route lists
/// as a little more than the request that made it, which the daemon takes up to
/// 4 MiB, so gRPC's default of 4 MiB is not enough.
const ORIGINATION_DECODE_LIMIT: usize = 8 << 20;

/// A connected client to a running `pathvectord` daemon.
///
/// Construct one via [`PathvectorClient::connect`], then call methods from the
/// [`DaemonClient`] trait to query and control the daemon.  The client is cheap
/// to clone — it shares the underlying gRPC channel.
#[derive(Clone)]
pub struct PathvectorClient {
    peers: PeerServiceClient<Channel>,
    rib: RibServiceClient<Channel>,
    policy: PolicyServiceClient<Channel>,
    origination: OriginationServiceClient<Channel>,
    rpki: RpkiServiceClient<Channel>,
}

impl PathvectorClient {
    /// Connect to a `pathvectord` daemon.
    ///
    /// `addr` should be a URI such as `"http://127.0.0.1:50051"`.  The
    /// underlying TCP connection is lazy — it is not established until the
    /// first RPC is made.
    ///
    /// # Errors
    ///
    /// Returns [`ConnectError::InvalidEndpoint`] if the endpoint URI cannot be
    /// parsed.
    pub fn connect(addr: impl Into<String>) -> Result<Self, ConnectError> {
        let addr = addr.into();
        let channel = Channel::from_shared(addr)
            .map_err(|e| ConnectError::InvalidEndpoint(e.to_string()))?
            .connect_lazy();

        Ok(Self {
            peers: PeerServiceClient::new(channel.clone()),
            rib: RibServiceClient::new(channel.clone()),
            policy: PolicyServiceClient::new(channel.clone()),
            origination: OriginationServiceClient::new(channel.clone())
                .max_decoding_message_size(ORIGINATION_DECODE_LIMIT),
            rpki: RpkiServiceClient::new(channel),
        })
    }

    /// Inject a single locally originated route into the daemon's Loc-RIB.
    ///
    /// Idempotent: re-originating the same prefix replaces the previous route.
    /// Export policy still applies per peer.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`] with `INVALID_ARGUMENT` if the prefix or
    /// next_hop in `params` is malformed.
    pub async fn originate_route(
        &mut self,
        params: OriginateRouteParams,
    ) -> Result<(), ClientError> {
        self.origination
            .originate_route(proto::OriginateRouteRequest::from(params))
            .await?;
        Ok(())
    }

    /// Batch-inject routes into the daemon's Loc-RIB.
    ///
    /// All routes are inserted before any outbound advertisement is computed,
    /// so a single propagation pass is performed regardless of batch size.
    /// Returns the number of routes accepted.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Rpc`] with `INVALID_ARGUMENT` if any entry has
    /// a malformed prefix or next_hop.
    pub async fn originate_routes(
        &mut self,
        routes: Vec<OriginateRouteParams>,
    ) -> Result<u32, ClientError> {
        let resp = self
            .origination
            .originate_routes(proto::OriginateRoutesRequest {
                routes: routes
                    .into_iter()
                    .map(proto::OriginateRouteRequest::from)
                    .collect(),
            })
            .await?
            .into_inner();
        Ok(resp.count)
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
        self.origination
            .withdraw_originated_route(proto::WithdrawOriginatedRouteRequest {
                prefix: prefix.into(),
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
        let resp = self
            .origination
            .withdraw_originated_routes(proto::WithdrawOriginatedRoutesRequest { prefixes })
            .await?
            .into_inner();
        Ok(resp.count)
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
        for _ in 0..ATTEMPTS {
            if let Some(all) = self.read_originated_pages().await? {
                return Ok(all);
            }
        }
        Err(ClientError::Rpc(tonic::Status::aborted(
            "the daemon restarted during every attempt to list its originated routes",
        )))
    }

    /// Every page, or `None` if they did not all come from one process.
    async fn read_originated_pages(
        &mut self,
    ) -> Result<Option<types::OriginatedRoutes>, ClientError> {
        /// Routes per request at most; the daemon also ends a page by size.
        const PAGE_SIZE: u32 = 2000;
        let mut routes = Vec::new();
        let mut page_token = String::new();
        let mut instance: Option<String> = None;
        loop {
            let page = self
                .origination
                .list_originated_routes(proto::ListOriginatedRoutesRequest {
                    page_size: PAGE_SIZE,
                    page_token,
                })
                .await?
                .into_inner();
            if instance
                .as_ref()
                .is_some_and(|i| *i != page.daemon_instance_id)
            {
                return Ok(None);
            }
            instance = Some(page.daemon_instance_id);
            for route in page.routes {
                routes.push(types::Route::try_from(route)?);
            }
            if page.next_page_token.is_empty() {
                return Ok(Some(types::OriginatedRoutes {
                    daemon_instance_id: instance
                        .filter(|i| !i.is_empty())
                        .map(types::DaemonInstanceId),
                    routes,
                }));
            }
            page_token = page.next_page_token;
        }
    }
}
