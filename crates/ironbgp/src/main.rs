//! `ironbgp` — CLI management tool for the ironbgp BGP daemon.
//!
//! Connects to a running `ironbgpd` over its gRPC management API.
//!
//! # Usage
//!
//! ```text
//! ironbgp [--address <url>] <COMMAND>
//!
//! Commands:
//!   peer list                                              List all configured peers
//!   peer get <ADDRESS>                                     Show detailed state for one peer
//!   peer add <ADDRESS> --remote-as <ASN> [opts]            Add a peer at runtime (no restart)
//!   peer remove <ADDRESS>                                  Remove a peer at runtime
//!   route list [--peer <ADDRESS>]                          List all best routes (optional peer filter)
//!   route best <PREFIX>                                    Best route for a CIDR prefix
//!   route candidates <PREFIX>                              All candidate routes for a prefix
//!   route originate <PREFIX> --next-hop <IP> [opts]        Inject a locally originated route
//!   route withdraw <PREFIX>                                Withdraw a locally originated route
//!   route list-originated                                  List all locally originated routes
//!   policy set-import <ADDR> <DECISION>                    Change import-policy default (no session reset)
//!   policy set-export <ADDR> <DECISION>                    Change export-policy default (no session reset)
//!   watch routes [--peer <ADDRESS>]                        Stream live Loc-RIB changes to stdout
//!   watch peers                                            Stream live peer session changes to stdout
//!   dashboard                                              Live-updating TUI (press q to quit)
//! ```
//!
//! The `--address` flag and `IRONBGP_ADDRESS` environment variable both
//! accept a URI such as `http://127.0.0.1:50051` (the default).

#![forbid(unsafe_code)]

mod cli;
mod client_trait;
mod connection;
mod dashboard;
mod error;
mod output;
mod stdout;

use std::net::IpAddr;

use clap::Parser;
use futures::StreamExt as _;
use ironbgp_client::{
    IronbgpClient,
    types::{
        AddPeerParams, NextHopRequirement, OriginateRouteParams, PeerEvent, PolicyDirection,
        RouteEvent,
    },
};

use cli::{
    Cli, Commands, Decision, DirectionArg, OriginArg, PeerCommands, PolicyCommands, RouteCommands,
    RpkiCommands, WatchCommands,
};
use client_trait::DaemonClient;
use connection::Transport;
use error::CliError;
use stdout::outln;

/// Printed after a change the daemon does not save.
const EPHEMERAL: &str = "note: ephemeral, lost when ironbgpd restarts";

/// Printed after a policy change, which the daemon saves before it answers.
const SAVED: &str = "note: saved; it applies across ironbgpd restarts (see `policy list`)";

/// Printed after a peer change, which the daemon saves unless its config file
/// names the peer.
const SAVED_UNLESS_STATIC: &str = "note: saved across ironbgpd restarts. NOT saved if the peer is in its config file: \
     the config file's entry applies again at the next start";

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

/// Entry point: parse the CLI then hand off to the testable core.
async fn run() -> Result<(), CliError> {
    let args = Cli::parse();

    let transport = Transport::from_args(&args)?;

    // Watch commands require IronbgpClient directly (streaming RPCs are not
    // on the DaemonClient trait), so they bypass run_with.
    if let Commands::Watch { command } = args.command {
        let mut client = transport.connect(&args.address)?;
        return run_watch(&mut client, command).await;
    }

    let dashboard_transport = transport.clone();
    run_with(
        args,
        |addr| transport.connect(addr),
        |addr| async move {
            let client = dashboard_transport.connect(&addr)?;
            dashboard::run_dashboard(client, addr).await
        },
    )
    .await
}

/// Drive watch commands against a live `IronbgpClient`.
///
/// Streams events to stdout until the daemon closes the stream or the user
/// presses Ctrl-C.
async fn run_watch(client: &mut IronbgpClient, command: WatchCommands) -> Result<(), CliError> {
    match command {
        WatchCommands::Routes { peer } => {
            let mut stream = client.watch_routes(peer.as_deref()).await?;
            loop {
                tokio::select! {
                    item = stream.next() => {
                        match item {
                            // To stderr, as `route list-originated` does.
                            Some(Ok(RouteEvent::Instance(id))) => {
                                eprintln!("daemon instance: {id}");
                            }
                            Some(Ok(event)) => output::print_route_event(&event),
                            Some(Err(e)) => return Err(CliError::from(e)),
                            None => break,
                        }
                    }
                    _ = tokio::signal::ctrl_c() => break,
                }
            }
        }
        WatchCommands::Peers => {
            let mut stream = client.watch_peers().await?;
            loop {
                tokio::select! {
                    item = stream.next() => {
                        match item {
                            Some(Ok(PeerEvent::Instance(id))) => {
                                eprintln!("daemon instance: {id}");
                            }
                            Some(Ok(event)) => output::print_peer_event(&event),
                            Some(Err(e)) => return Err(CliError::from(e)),
                            None => break,
                        }
                    }
                    _ = tokio::signal::ctrl_c() => break,
                }
            }
        }
    }
    Ok(())
}

/// Testable dispatch core.
///
/// Accepts a `connect` closure so that tests can inject a `MockDaemonClient`
/// without any network I/O, and a `run_dashboard_fn` so that tests can stub
/// the TUI dashboard without opening a real terminal.
///
/// Production code passes `dashboard::run_dashboard` directly.
#[allow(clippy::too_many_lines)]
async fn run_with<C, F, D, Fut>(args: Cli, connect: F, run_dashboard_fn: D) -> Result<(), CliError>
where
    C: DaemonClient,
    F: FnOnce(&str) -> Result<C, CliError>,
    D: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<(), CliError>>,
{
    let addr = args.address.as_str();

    match args.command {
        Commands::Dashboard => {
            run_dashboard_fn(args.address).await?;
        }

        Commands::Peer { command } => {
            let mut client = connect(addr)?;
            match command {
                PeerCommands::List => {
                    let peers = client.list_peers().await?;
                    output::print_peer_table(&peers);
                }
                PeerCommands::Get { peer } => {
                    let ip: IpAddr = peer.parse().map_err(|_| {
                        ironbgp_client::error::ClientError::Rpc(tonic::Status::invalid_argument(
                            format!("'{peer}' is not a valid IP address"),
                        ))
                    })?;
                    let peer_state = client.get_peer(ip).await?;
                    output::print_peer_detail(&peer_state);
                }
                PeerCommands::Add {
                    peer,
                    remote_as,
                    port,
                    import_default,
                    export_default,
                    md5_password,
                    originated_next_hop_v4,
                    originated_next_hop_v6,
                    advertisement_interval,
                    max_prefixes_v4,
                    max_prefixes_v6,
                    max_prefixes_restart,
                    settings,
                } => {
                    let ip: IpAddr = peer.parse().map_err(|_| {
                        ironbgp_client::error::ClientError::Rpc(tonic::Status::invalid_argument(
                            format!("'{peer}' is not a valid IP address"),
                        ))
                    })?;
                    let added = client
                        .add_peer(AddPeerParams {
                            address: ip,
                            remote_as,
                            port,
                            import_default: import_default.map(Decision::as_bool),
                            export_default: export_default.map(Decision::as_bool),
                            md5_password,
                            originated_next_hop_v4: originated_next_hop_v4.unwrap_or_default(),
                            originated_next_hop_v6: originated_next_hop_v6.unwrap_or_default(),
                            advertisement_interval,
                            max_prefixes_v4,
                            max_prefixes_v6,
                            max_prefixes_restart,
                            hold_time: settings.hold_time,
                            connect_retry_time: settings.connect_retry_time,
                            stale_route_time: settings.stale_route_time,
                            role: settings.role,
                            confederation_member: settings.confederation_member,
                            blackhole_authorized_prefixes: settings.blackhole_authorized_prefixes,
                            ebgp_multihop: settings.ebgp_multihop,
                            ttl_security_hops: settings.ttl_security_hops,
                            import_default_v6: settings.import_default_v6.map(Decision::as_bool),
                            next_hop_self: settings.next_hop_self,
                            shutdown_message: settings.shutdown_message,
                            idle_hold_time: settings.idle_hold_time,
                            max_idle_hold_time: settings.max_idle_hold_time,
                            automatic_retry_limit: settings.automatic_retry_limit,
                            send_rate_limit: settings.send_rate_limit,
                        })
                        .await?;
                    outln!("Peer {ip} added.");
                    for warning in &added.warnings {
                        eprintln!("warning: {warning}");
                    }
                    eprintln!("{SAVED_UNLESS_STATIC}");
                }
                PeerCommands::Remove { peer } => {
                    let ip: IpAddr = peer.parse().map_err(|_| {
                        ironbgp_client::error::ClientError::Rpc(tonic::Status::invalid_argument(
                            format!("'{peer}' is not a valid IP address"),
                        ))
                    })?;
                    client.remove_peer(ip).await?;
                    outln!("Peer {ip} removed.");
                    eprintln!("{SAVED_UNLESS_STATIC}");
                }
            }
        }

        Commands::Route { command } => {
            let mut client = connect(addr)?;
            match command {
                RouteCommands::List { peer } => {
                    let peer_filter = peer
                        .as_deref()
                        .map(|s| {
                            s.parse::<IpAddr>().map_err(|_| {
                                ironbgp_client::error::ClientError::Rpc(
                                    tonic::Status::invalid_argument(format!(
                                        "'{s}' is not a valid IP address"
                                    )),
                                )
                            })
                        })
                        .transpose()?;
                    let routes = client.list_routes(peer_filter).await?;
                    output::print_route_table(&routes);
                }
                RouteCommands::Best { prefix } => match client.get_best_route(&prefix).await? {
                    Some(route) => output::print_route_detail(&route),
                    None => outln!("No route for {prefix}."),
                },
                RouteCommands::Candidates { prefix } => {
                    let routes = client.list_candidates(&prefix).await?;
                    output::print_route_table(&routes);
                }
                RouteCommands::Originate {
                    prefix,
                    next_hop,
                    origin,
                    communities,
                    local_pref,
                    med,
                    exact_next_hop,
                } => {
                    let communities = communities
                        .iter()
                        .map(|s| parse_community(s))
                        .collect::<Result<Vec<u32>, _>>()?;
                    let params = OriginateRouteParams {
                        prefix,
                        next_hop,
                        origin: match origin {
                            OriginArg::Igp => ironbgp_client::types::Origin::Igp,
                            OriginArg::Egp => ironbgp_client::types::Origin::Egp,
                            OriginArg::Incomplete => ironbgp_client::types::Origin::Incomplete,
                        },
                        communities,
                        large_communities: vec![],
                        extended_communities: vec![],
                        local_pref,
                        med,
                        next_hop_requirement: if exact_next_hop {
                            NextHopRequirement::Exact
                        } else {
                            NextHopRequirement::ExportPolicy
                        },
                    };
                    let requested = params.next_hop.clone();
                    let advertised = client.originate_route(params).await?;
                    output::print_originated(&requested, &advertised);
                    eprintln!("{EPHEMERAL}");
                }
                RouteCommands::Withdraw { prefix } => {
                    client.withdraw_originated_route(&prefix).await?;
                    eprintln!("{EPHEMERAL}");
                }
                RouteCommands::Limits => {
                    let limits = client.origination_limits().await?;
                    output::print_origination_limits(&limits);
                    eprintln!("daemon instance: {}", limits.daemon_instance_id);
                }
                RouteCommands::ListOriginated => {
                    let originated = client.originated_routes().await?;
                    output::print_originated_routes(&originated.routes);
                    if let Some(id) = originated.daemon_instance_id {
                        eprintln!("daemon instance: {id}");
                    }
                }
            }
        }

        Commands::Policy { command } => {
            let mut client = connect(addr)?;
            match command {
                PolicyCommands::SetImport { peer, decision } => {
                    client.set_import_default(&peer, decision.as_bool()).await?;
                    eprintln!("{SAVED}");
                }
                PolicyCommands::SetExport { peer, decision } => {
                    client.set_export_default(&peer, decision.as_bool()).await?;
                    eprintln!("{SAVED}");
                }
                PolicyCommands::List => {
                    let policies = client.list_stored_policies().await?;
                    output::print_stored_policies(&policies);
                }
                PolicyCommands::Clear { peer, direction } => {
                    let ip: IpAddr = peer.parse().map_err(|_| {
                        ironbgp_client::error::ClientError::Rpc(tonic::Status::invalid_argument(
                            format!("'{peer}' is not a valid IP address"),
                        ))
                    })?;
                    let direction = match direction {
                        DirectionArg::Import => PolicyDirection::Import,
                        DirectionArg::Export => PolicyDirection::Export,
                    };
                    client.clear_stored_policy(ip, direction).await?;
                }
            }
        }

        Commands::Rpki { command } => {
            let mut client = connect(addr)?;
            match command {
                RpkiCommands::Status => {
                    let status = client.get_rpki_status().await?;
                    output::print_rpki_status(&status);
                }
                RpkiCommands::Validate { prefix, origin_as } => {
                    let validity = client.validate_roa(&prefix, origin_as).await?;
                    output::print_roa_validity(&prefix, origin_as, validity);
                }
            }
        }

        // Handled in `run()` before `run_with` is called; unreachable here.
        Commands::Watch { .. } => {}
    }

    Ok(())
}

/// Parse a community string in `AS:value` notation into a packed `u32`.
fn parse_community(s: &str) -> Result<u32, CliError> {
    let (as_part, val_part) = s.split_once(':').ok_or_else(|| {
        CliError::from(ironbgp_client::error::ClientError::Rpc(
            tonic::Status::invalid_argument(format!(
                "'{s}' is not a valid community — expected AS:value notation"
            )),
        ))
    })?;
    let asn: u32 = as_part.parse().map_err(|_| {
        CliError::from(ironbgp_client::error::ClientError::Rpc(
            tonic::Status::invalid_argument(format!("'{as_part}' is not a valid AS number")),
        ))
    })?;
    let val: u32 = val_part.parse().map_err(|_| {
        CliError::from(ironbgp_client::error::ClientError::Rpc(
            tonic::Status::invalid_argument(format!("'{val_part}' is not a valid community value")),
        ))
    })?;
    if asn > 0xFFFF || val > 0xFFFF {
        return Err(CliError::from(ironbgp_client::error::ClientError::Rpc(
            tonic::Status::invalid_argument(format!(
                "'{s}' — AS and value must both fit in 16 bits (0–65535)"
            )),
        )));
    }
    Ok((asn << 16) | val)
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use super::*;
    use client_trait::tests::MockDaemonClient;
    use ironbgp_client::types::{
        AsSegment, AsSegmentType, Origin, PeerState, PeerType, Route, SessionState,
    };

    // ── parse_community ───────────────────────────────────────────────────────

    #[test]
    fn parse_community_valid() {
        assert_eq!(
            parse_community("65000:666").unwrap(),
            (65000_u32 << 16) | 0x29A
        );
    }

    #[test]
    fn parse_community_zero_values() {
        assert_eq!(parse_community("0:0").unwrap(), 0);
    }

    #[test]
    fn parse_community_max_values() {
        assert_eq!(parse_community("65535:65535").unwrap(), 0xFFFF_FFFF);
    }

    #[test]
    fn parse_community_missing_colon() {
        assert!(parse_community("65000").is_err());
    }

    #[test]
    fn parse_community_non_numeric() {
        assert!(parse_community("abc:def").is_err());
    }

    #[test]
    fn parse_community_overflow() {
        assert!(parse_community("65536:0").is_err());
        assert!(parse_community("0:65536").is_err());
    }

    #[test]
    fn parse_community_bad_value() {
        assert!(parse_community("65000:abc").is_err());
    }

    // ── Fixtures ──────────────────────────────────────────────────────────────

    fn make_peer() -> PeerState {
        PeerState {
            address: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            remote_as: 65001,
            local_as: 65002,
            session_state: SessionState::Established,
            peer_type: Some(PeerType::External),
            hold_time: 90,
            uptime_seconds: 3661,
            prefixes_received: 5,
            prefixes_accepted: 4,
            prefixes_advertised: 3,
            eor_ipv4_received: false,
            eor_ipv6_received: false,
            peer_gr_restart_time: 0,
            configured_role: None,
            negotiated_role: None,
            opened_without_capabilities: false,
            send_rate_limit: None,
            originated_next_hop_v6: ironbgp_client::types::OriginatedNextHop::default(),
            originated_next_hop_v4: ironbgp_client::types::OriginatedNextHop::default(),
        }
    }

    fn make_route() -> Route {
        Route {
            prefix: "192.0.2.0/24".parse().unwrap(),
            peer_address: Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))),
            peer_type: PeerType::External,
            next_hop: Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))),
            as_path: vec![AsSegment {
                kind: AsSegmentType::Sequence,
                asns: vec![65001],
            }],
            origin: Origin::Igp,
            local_pref: None,
            med: None,
            communities: vec![],
            large_communities: vec![],
            extended_communities: vec![],
            atomic_aggregate: false,
            aggregator: None,
            next_hop_required: false,
            advertised_next_hops: Vec::new(),
        }
    }

    /// Helper: build `Cli` from a string slice and call `run_with` with a mock.
    ///
    /// The dashboard is stubbed as a no-op so that `Commands::Dashboard` can be
    /// tested without opening a real terminal.
    async fn run_cmd(args: &[&str], mock: MockDaemonClient) -> Result<(), CliError> {
        let cli = Cli::parse_from(args);
        run_with(cli, |_addr| Ok(mock), |_addr| async { Ok(()) }).await
    }

    // ── peer list ─────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn peer_list_empty() {
        run_cmd(&["ironbgp", "peer", "list"], MockDaemonClient::new())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn peer_list_with_peers() {
        let mut mock = MockDaemonClient::new();
        mock.peers = vec![make_peer()];
        run_cmd(&["ironbgp", "peer", "list"], mock).await.unwrap();
    }

    #[tokio::test]
    async fn peer_list_propagates_error() {
        let mut mock = MockDaemonClient::new();
        mock.force_error = Some(ironbgp_client::error::ClientError::Rpc(
            tonic::Status::unavailable("no daemon"),
        ));
        assert!(run_cmd(&["ironbgp", "peer", "list"], mock).await.is_err());
    }

    // ── peer get ──────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn peer_get_found() {
        let mut mock = MockDaemonClient::new();
        mock.peers = vec![make_peer()];
        run_cmd(&["ironbgp", "peer", "get", "10.0.0.1"], mock)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn peer_get_not_found() {
        // Empty mock: get_peer returns NOT_FOUND.
        let err = run_cmd(
            &["ironbgp", "peer", "get", "10.0.0.1"],
            MockDaemonClient::new(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("peer not found"));
    }

    #[tokio::test]
    async fn peer_get_invalid_address() {
        // IP parsing error is caught before the gRPC call.
        let err = run_cmd(
            &["ironbgp", "peer", "get", "not-an-ip"],
            MockDaemonClient::new(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not a valid IP address"));
    }

    // ── peer add / remove ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn peer_add_minimal() {
        run_cmd(
            &["ironbgp", "peer", "add", "10.0.0.3", "--remote-as", "65003"],
            MockDaemonClient::new(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn peer_add_with_explicit_policy() {
        run_cmd(
            &[
                "ironbgp",
                "peer",
                "add",
                "10.0.0.3",
                "--remote-as",
                "65003",
                "--import-default",
                "accept",
                "--export-default",
                "reject",
            ],
            MockDaemonClient::new(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn peer_add_with_all_flags() {
        run_cmd(
            &[
                "ironbgp",
                "peer",
                "add",
                "10.0.0.3",
                "--remote-as",
                "65003",
                "--port",
                "1179",
                "--import-default",
                "accept",
                "--export-default",
                "accept",
                "--md5-password",
                "secret",
            ],
            MockDaemonClient::new(),
        )
        .await
        .unwrap();
    }

    /// The mock ignores where it is told to connect, which is how `peer add
    /// --address <PEER>` once passed these tests while dialling the peer.
    #[tokio::test]
    async fn peer_add_and_remove_connect_to_the_daemon_not_the_peer() {
        for args in [
            vec!["ironbgp", "peer", "add", "10.0.0.3", "--remote-as", "65003"],
            vec!["ironbgp", "peer", "remove", "10.0.0.3"],
            vec![
                "ironbgp",
                "--address",
                "http://192.0.2.200:50051",
                "peer",
                "add",
                "10.0.0.3",
                "--remote-as",
                "65003",
            ],
            vec![
                "ironbgp",
                "peer",
                "remove",
                "10.0.0.3",
                "--address",
                "http://192.0.2.200:50051",
            ],
        ] {
            let expected = if args.contains(&"--address") {
                "http://192.0.2.200:50051"
            } else {
                "http://127.0.0.1:50051"
            };
            let mut dialled = None;
            run_with(
                Cli::parse_from(&args),
                |addr| {
                    dialled = Some(addr.to_owned());
                    Ok(MockDaemonClient::new())
                },
                |_addr| async { Ok(()) },
            )
            .await
            .unwrap();
            assert_eq!(dialled.as_deref(), Some(expected), "{args:?}");
        }
    }

    #[tokio::test]
    async fn peer_add_invalid_address() {
        let err = run_cmd(
            &[
                "ironbgp",
                "peer",
                "add",
                "not-an-ip",
                "--remote-as",
                "65003",
            ],
            MockDaemonClient::new(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not a valid IP address"));
    }

    #[tokio::test]
    async fn peer_add_propagates_error() {
        let mut mock = MockDaemonClient::new();
        mock.force_error = Some(ironbgp_client::error::ClientError::Rpc(
            tonic::Status::unavailable("no daemon"),
        ));
        let err = run_cmd(
            &["ironbgp", "peer", "add", "10.0.0.3", "--remote-as", "65003"],
            mock,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("no daemon"));
    }

    #[tokio::test]
    async fn peer_remove_ok() {
        run_cmd(
            &["ironbgp", "peer", "remove", "10.0.0.3"],
            MockDaemonClient::new(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn peer_remove_invalid_address() {
        let err = run_cmd(
            &["ironbgp", "peer", "remove", "not-an-ip"],
            MockDaemonClient::new(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not a valid IP address"));
    }

    #[tokio::test]
    async fn peer_remove_propagates_error() {
        let mut mock = MockDaemonClient::new();
        mock.force_error = Some(ironbgp_client::error::ClientError::Rpc(
            tonic::Status::not_found("peer not found"),
        ));
        let err = run_cmd(&["ironbgp", "peer", "remove", "10.0.0.3"], mock)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("peer not found"));
    }

    // ── route list ────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn route_list_empty() {
        run_cmd(&["ironbgp", "route", "list"], MockDaemonClient::new())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn route_list_with_routes() {
        let mut mock = MockDaemonClient::new();
        mock.routes = vec![make_route()];
        run_cmd(&["ironbgp", "route", "list"], mock).await.unwrap();
    }

    #[tokio::test]
    async fn route_list_propagates_error() {
        let mut mock = MockDaemonClient::new();
        mock.force_error = Some(ironbgp_client::error::ClientError::Rpc(
            tonic::Status::unavailable("no daemon"),
        ));
        assert!(run_cmd(&["ironbgp", "route", "list"], mock).await.is_err());
    }

    #[tokio::test]
    async fn route_list_peer_filter() {
        let mut mock = MockDaemonClient::new();
        mock.routes = vec![make_route()];
        run_cmd(&["ironbgp", "route", "list", "--peer", "10.0.0.1"], mock)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn route_list_invalid_peer_filter() {
        let err = run_cmd(
            &["ironbgp", "route", "list", "--peer", "bad"],
            MockDaemonClient::new(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not a valid IP address"));
    }

    // ── route best ────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn route_best_found() {
        let mut mock = MockDaemonClient::new();
        mock.best_route = Some(make_route());
        run_cmd(&["ironbgp", "route", "best", "192.0.2.0/24"], mock)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn route_best_not_found() {
        // `best_route` is None — should print "No route for …" and exit Ok.
        run_cmd(
            &["ironbgp", "route", "best", "192.0.2.0/24"],
            MockDaemonClient::new(),
        )
        .await
        .unwrap();
    }

    // ── route candidates ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn route_candidates_empty() {
        run_cmd(
            &["ironbgp", "route", "candidates", "192.0.2.0/24"],
            MockDaemonClient::new(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn route_candidates_with_results() {
        let mut mock = MockDaemonClient::new();
        mock.candidates = vec![make_route()];
        run_cmd(&["ironbgp", "route", "candidates", "192.0.2.0/24"], mock)
            .await
            .unwrap();
    }

    // ── route originate ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn route_originate_basic() {
        run_cmd(
            &[
                "ironbgp",
                "route",
                "originate",
                "192.0.2.0/24",
                "--next-hop",
                "10.0.0.1",
            ],
            MockDaemonClient::new(),
        )
        .await
        .unwrap();
    }

    /// `--exact-next-hop` (cli.rs: "have the command fail, originating
    /// nothing, when an established peer would be sent another next hop")
    /// asks the daemon for `NEXT_HOP_REQUIREMENT_EXACT`; without it the
    /// request uses normal export policy. Dropping the flag would silently
    /// let the daemon advertise a rewritten next hop.
    #[tokio::test]
    async fn route_originate_exact_next_hop_asks_for_exact() {
        for (extra, expected) in [
            (None, NextHopRequirement::ExportPolicy),
            (Some("--exact-next-hop"), NextHopRequirement::Exact),
        ] {
            let mock = MockDaemonClient::new();
            let calls = std::sync::Arc::clone(&mock.originate_calls);
            let mut args = vec![
                "ironbgp",
                "route",
                "originate",
                "192.0.2.0/24",
                "--next-hop",
                "10.0.0.1",
            ];
            args.extend(extra);
            run_cmd(&args, mock).await.unwrap();
            let calls = calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].next_hop_requirement, expected, "{extra:?}");
        }
    }

    #[tokio::test]
    async fn route_originate_egp_origin() {
        run_cmd(
            &[
                "ironbgp",
                "route",
                "originate",
                "192.0.2.0/24",
                "--next-hop",
                "10.0.0.1",
                "--origin",
                "egp",
            ],
            MockDaemonClient::new(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn route_originate_incomplete_origin() {
        run_cmd(
            &[
                "ironbgp",
                "route",
                "originate",
                "192.0.2.0/24",
                "--next-hop",
                "10.0.0.1",
                "--origin",
                "incomplete",
            ],
            MockDaemonClient::new(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn watch_command_no_ops_in_run_with() {
        // Commands::Watch is handled before run_with in run(); passing it directly
        // to run_with hits the no-op arm and returns Ok.
        let cli = Cli::parse_from(["ironbgp", "watch", "peers"]);
        run_with(
            cli,
            |_addr| Ok(MockDaemonClient::new()),
            |_addr| async { Ok(()) },
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn route_originate_with_community() {
        run_cmd(
            &[
                "ironbgp",
                "route",
                "originate",
                "192.0.2.0/24",
                "--next-hop",
                "10.0.0.1",
                "--community",
                "65000:666",
            ],
            MockDaemonClient::new(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn route_originate_invalid_community() {
        let err = run_cmd(
            &[
                "ironbgp",
                "route",
                "originate",
                "192.0.2.0/24",
                "--next-hop",
                "10.0.0.1",
                "--community",
                "notvalid",
            ],
            MockDaemonClient::new(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not a valid community"));
    }

    #[tokio::test]
    async fn route_originate_propagates_error() {
        let mut mock = MockDaemonClient::new();
        mock.force_error = Some(ironbgp_client::error::ClientError::Rpc(
            tonic::Status::invalid_argument("bad prefix"),
        ));
        assert!(
            run_cmd(
                &[
                    "ironbgp",
                    "route",
                    "originate",
                    "bad/prefix",
                    "--next-hop",
                    "10.0.0.1"
                ],
                mock,
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn route_originate_batch_propagates_error() {
        // originate_routes (batch) is not exposed as a CLI command but its mock
        // method must be reachable; exercise it via the trait directly.
        let mut mock = MockDaemonClient::new();
        mock.force_error = Some(ironbgp_client::error::ClientError::Rpc(
            tonic::Status::unavailable("no daemon"),
        ));
        let err = mock.originate_routes(vec![]).await.unwrap_err();
        assert!(matches!(err, ironbgp_client::error::ClientError::Rpc(_)));
    }

    // ── route withdraw ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn route_withdraw_basic() {
        run_cmd(
            &["ironbgp", "route", "withdraw", "192.0.2.0/24"],
            MockDaemonClient::new(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn route_withdraw_propagates_error() {
        let mut mock = MockDaemonClient::new();
        mock.force_error = Some(ironbgp_client::error::ClientError::Rpc(
            tonic::Status::unavailable("no daemon"),
        ));
        assert!(
            run_cmd(&["ironbgp", "route", "withdraw", "192.0.2.0/24"], mock)
                .await
                .is_err()
        );
    }

    // ── route limits ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn route_limits_succeeds_and_propagates_an_error() {
        let args = ["ironbgp", "route", "limits"];
        run_cmd(&args, MockDaemonClient::new()).await.unwrap();
        let mut mock = MockDaemonClient::new();
        mock.force_error = Some(ironbgp_client::error::ClientError::Unsupported("limits"));
        assert!(run_cmd(&args, mock).await.is_err());
    }

    // ── route list-originated ─────────────────────────────────────────────────

    #[tokio::test]
    async fn route_list_originated_empty() {
        run_cmd(
            &["ironbgp", "route", "list-originated"],
            MockDaemonClient::new(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn route_originate_batch_success() {
        let outcome = MockDaemonClient::new()
            .originate_routes(vec![])
            .await
            .unwrap();
        assert_eq!(outcome.count, 0);
    }

    #[tokio::test]
    async fn route_withdraw_batch_success() {
        let count = MockDaemonClient::new()
            .withdraw_originated_routes(vec!["192.0.2.0/24".to_owned()])
            .await
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn route_withdraw_batch_propagates_error() {
        let mut mock = MockDaemonClient::new();
        mock.force_error = Some(ironbgp_client::error::ClientError::Rpc(
            tonic::Status::unavailable("no daemon"),
        ));
        let err = mock.withdraw_originated_routes(vec![]).await.unwrap_err();
        assert!(matches!(err, ironbgp_client::error::ClientError::Rpc(_)));
    }

    #[tokio::test]
    async fn route_list_originated_propagates_error() {
        let mut mock = MockDaemonClient::new();
        mock.force_error = Some(ironbgp_client::error::ClientError::Rpc(
            tonic::Status::unavailable("no daemon"),
        ));
        assert!(
            run_cmd(&["ironbgp", "route", "list-originated"], mock)
                .await
                .is_err()
        );
    }

    // ── policy list / clear ───────────────────────────────────────────────────

    #[tokio::test]
    async fn policy_list_and_clear() {
        for args in [
            &["ironbgp", "policy", "list"][..],
            &["ironbgp", "policy", "clear", "10.0.0.1", "export"],
            &["ironbgp", "policy", "clear", "10.0.0.1", "import"],
        ] {
            run_cmd(args, MockDaemonClient::new()).await.unwrap();
        }
        let bad = ["ironbgp", "policy", "clear", "not-an-address", "import"];
        assert!(run_cmd(&bad, MockDaemonClient::new()).await.is_err());
    }

    // ── policy set-import ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn policy_set_import_accept() {
        let mock = MockDaemonClient::new();
        run_cmd(
            &["ironbgp", "policy", "set-import", "10.0.0.1", "accept"],
            mock,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn policy_set_import_reject() {
        run_cmd(
            &["ironbgp", "policy", "set-import", "10.0.0.1", "reject"],
            MockDaemonClient::new(),
        )
        .await
        .unwrap();
    }

    // ── policy set-export ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn policy_set_export_accept() {
        run_cmd(
            &["ironbgp", "policy", "set-export", "10.0.0.1", "accept"],
            MockDaemonClient::new(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn policy_set_export_reject() {
        run_cmd(
            &["ironbgp", "policy", "set-export", "10.0.0.1", "reject"],
            MockDaemonClient::new(),
        )
        .await
        .unwrap();
    }

    // ── dashboard dispatch ────────────────────────────────────────────────────

    /// Verify that `Commands::Dashboard` is routed to `run_dashboard_fn`.
    /// The `connect` closure is never invoked for the dashboard command.
    /// The stub `run_dashboard_fn` returns `Ok(())` — no real terminal is opened.
    #[tokio::test]
    async fn dashboard_command_dispatches() {
        run_cmd(&["ironbgp", "dashboard"], MockDaemonClient::new())
            .await
            .unwrap();
    }

    // ── MockDaemonClient error paths ──────────────────────────────────────────
    //
    // Each test covers the `return Err(e)` path inside the relevant mock method
    // when `force_error` is set.  Together with `peer_list_propagates_error` and
    // `refresh_sets_last_error_on_peer_failure` (which cover `list_peers` and
    // `list_routes`), these tests exhaust all six error branches in the mock.

    #[tokio::test]
    async fn peer_get_propagates_error() {
        let mut mock = MockDaemonClient::new();
        mock.force_error = Some(ironbgp_client::error::ClientError::Rpc(
            tonic::Status::unavailable("no daemon"),
        ));
        assert!(
            run_cmd(&["ironbgp", "peer", "get", "10.0.0.1"], mock)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn route_best_propagates_error() {
        let mut mock = MockDaemonClient::new();
        mock.force_error = Some(ironbgp_client::error::ClientError::Rpc(
            tonic::Status::unavailable("no daemon"),
        ));
        assert!(
            run_cmd(&["ironbgp", "route", "best", "192.0.2.0/24"], mock)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn route_candidates_propagates_error() {
        let mut mock = MockDaemonClient::new();
        mock.force_error = Some(ironbgp_client::error::ClientError::Rpc(
            tonic::Status::unavailable("no daemon"),
        ));
        assert!(
            run_cmd(&["ironbgp", "route", "candidates", "192.0.2.0/24"], mock)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn policy_set_import_propagates_error() {
        let mut mock = MockDaemonClient::new();
        mock.force_error = Some(ironbgp_client::error::ClientError::Rpc(
            tonic::Status::unavailable("no daemon"),
        ));
        assert!(
            run_cmd(
                &["ironbgp", "policy", "set-import", "10.0.0.1", "accept"],
                mock
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn policy_set_export_propagates_error() {
        let mut mock = MockDaemonClient::new();
        mock.force_error = Some(ironbgp_client::error::ClientError::Rpc(
            tonic::Status::unavailable("no daemon"),
        ));
        assert!(
            run_cmd(
                &["ironbgp", "policy", "set-export", "10.0.0.1", "reject"],
                mock
            )
            .await
            .is_err()
        );
    }

    // ── rpki ─────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn rpki_status_ok() {
        run_cmd(&["ironbgp", "rpki", "status"], MockDaemonClient::new())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn rpki_status_propagates_error() {
        let mut mock = MockDaemonClient::new();
        mock.force_error = Some(ironbgp_client::error::ClientError::Rpc(
            tonic::Status::unavailable("no daemon"),
        ));
        assert!(run_cmd(&["ironbgp", "rpki", "status"], mock).await.is_err());
    }

    #[tokio::test]
    async fn rpki_validate_ok() {
        run_cmd(
            &["ironbgp", "rpki", "validate", "192.0.2.0/24", "65001"],
            MockDaemonClient::new(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn rpki_validate_propagates_error() {
        let mut mock = MockDaemonClient::new();
        mock.force_error = Some(ironbgp_client::error::ClientError::Rpc(
            tonic::Status::unavailable("no daemon"),
        ));
        assert!(
            run_cmd(
                &["ironbgp", "rpki", "validate", "192.0.2.0/24", "65001"],
                mock
            )
            .await
            .is_err()
        );
    }

    /// Exercises the `ClientError::Convert` arm of `MockDaemonClient::check_error`.
    /// This path maps `Convert(c)` → `Rpc(internal(c.to_string()))` before returning
    /// the error to the caller.
    #[tokio::test]
    async fn convert_error_variant_propagates() {
        use ironbgp_client::error::ConvertError;
        let mut mock = MockDaemonClient::new();
        mock.force_error = Some(ironbgp_client::error::ClientError::Convert(
            ConvertError::InvalidAddress("not-an-ip".to_owned()),
        ));
        let err = run_cmd(&["ironbgp", "peer", "list"], mock)
            .await
            .unwrap_err();
        // Convert is re-wrapped as an Rpc(internal) by check_error, so the
        // original message should appear in the Display output.
        assert!(
            err.to_string().contains("not-an-ip"),
            "convert error message must propagate: {err}"
        );
    }
}
