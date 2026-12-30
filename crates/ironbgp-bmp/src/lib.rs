//! A BGP Monitoring Protocol (BMP, RFC 7854) monitoring station, and the
//! encoder a monitored router needs.
//!
//! A monitored router connects and streams its BGP state: an Initiation, a
//! Peer Up for each Established peer, then each peer's routes as BGP UPDATEs
//! wrapped in Route Monitoring messages. This crate decodes that stream and
//! rebuilds, per monitored peer, the RIBs the router reports — the
//! pre-policy Adj-RIB-In above all, and also the post-policy Adj-RIB-In, the
//! Adj-RIB-Out (RFC 8671) and the Loc-RIB (RFC 9069) when the router sends
//! them.
//!
//! The layers can be used separately:
//!
//! - [`message`]: decoding of every BMP message type.
//! - [`codec`]: a `tokio_util` decoder splitting a TCP stream into messages.
//! - [`monitor`]: [`RouterMonitor`], one session's state, no I/O.
//! - [`station`]: [`Station`], a TCP listener running a monitor per router.
//!
//! - [`encode`]: the messages a monitored router sends to open and close a BMP
//!   session and to report its peers. `ironbgpd` sends BMP with it.
//!
//! The station only receives.
//!
//! # Example
//!
//! ```no_run
//! use ironbgp_bmp::{Station, StationConfig};
//! use tokio::net::TcpListener;
//!
//! # async fn run() -> std::io::Result<()> {
//! let station = Station::new(StationConfig {
//!     allowed_routers: Some(vec!["192.0.2.1".parse().unwrap()]),
//!     ..StationConfig::default()
//! });
//! let listener = TcpListener::bind("0.0.0.0:11019").await?;
//! let serving = station.clone();
//! tokio::spawn(async move { serving.serve(listener).await });
//!
//! for router in station.routers() {
//!     station.with_router(router, |monitor| {
//!         for (peer, state) in monitor.peers() {
//!             let routes = state.adj_rib_in().map_or(0, |rib| rib.len());
//!             println!("{router} {peer:?}: {routes} routes");
//!         }
//!     });
//! }
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]

pub mod codec;
pub mod encode;
pub mod message;
pub mod monitor;
pub mod station;
mod unknown_attrs;
mod update;

pub use codec::{BmpCodec, FrameError};
pub use message::{BmpMessage, DecodeError, PerPeerHeader};
pub use monitor::{
    Action, AddPathUse, Anomaly, Event, MonitoredPeer, PeerKey, RibKind, RibView, RouterMonitor,
};
pub use station::{Station, StationConfig, StationEvent};
pub use update::{AppliedUpdate, UpdateError};
