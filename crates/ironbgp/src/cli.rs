//! Clap CLI struct definitions.
//!
//! All subcommand argument types live here so that `main.rs` stays focused on
//! dispatch logic and `output.rs` stays focused on formatting.

use std::{ffi::OsStr, path::PathBuf};

use clap::builder::TypedValueParser;
use clap::error::ErrorKind;
use clap::{Parser, Subcommand, ValueEnum};
use ironbgp_client::types::{BgpRole, Md5Password, OriginatedNextHop};

/// BGP origin attribute for an originated route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Default)]
pub enum OriginArg {
    /// Interior Gateway Protocol (most common; use for static/originated routes).
    #[default]
    Igp,
    /// Exterior Gateway Protocol.
    Egp,
    /// Origin cannot be determined.
    Incomplete,
}

/// CLI management tool for the ironbgp BGP daemon.
///
/// Connects to a running `ironbgpd` over its gRPC management API and
/// provides subcommands to inspect peers, query the Loc-RIB, adjust routing
/// policy at runtime, and display a live-updating dashboard.
#[derive(Debug, Parser)]
#[command(name = "ironbgp", version, about, long_about = None)]
pub struct Cli {
    /// Daemon gRPC endpoint URI.
    ///
    /// Overrides the `IRONBGP_ADDRESS` environment variable.
    /// Defaults to `http://127.0.0.1:50051`.
    #[arg(
        long,
        global = true,
        env = "IRONBGP_ADDRESS",
        default_value = "http://127.0.0.1:50051",
        value_name = "URL",
        value_parser = parse_daemon_url
    )]
    pub address: String,

    /// CA certificate (PEM) that signed the daemon's certificate.
    ///
    /// With `--tls-cert` and `--tls-key`, connects with mutual TLS, for a
    /// daemon with `[daemon.management.tls]`; `--address` must then be an
    /// `https://` URL.
    #[arg(long, global = true, env = "IRONBGP_TLS_CA", value_name = "FILE")]
    pub tls_ca: Option<PathBuf>,

    /// Client certificate (PEM).
    #[arg(long, global = true, env = "IRONBGP_TLS_CERT", value_name = "FILE")]
    pub tls_cert: Option<PathBuf>,

    /// Private key (PEM) for `--tls-cert`.
    #[arg(long, global = true, env = "IRONBGP_TLS_KEY", value_name = "FILE")]
    pub tls_key: Option<PathBuf>,

    /// Name to expect in the daemon's certificate, if not the host in
    /// `--address`.
    #[arg(
        long,
        global = true,
        env = "IRONBGP_TLS_SERVER_NAME",
        value_name = "NAME"
    )]
    pub tls_server_name: Option<String>,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Inspect BGP peer sessions.
    Peer {
        #[command(subcommand)]
        command: PeerCommands,
    },

    /// Query the Loc-RIB.
    Route {
        #[command(subcommand)]
        command: RouteCommands,
    },

    /// Manage routing policies at runtime (soft reconfiguration).
    Policy {
        #[command(subcommand)]
        command: PolicyCommands,
    },

    /// Subscribe to live BGP events (streams to stdout; press Ctrl-C to stop).
    Watch {
        #[command(subcommand)]
        command: WatchCommands,
    },

    /// Inspect RPKI Route Origin Validation state (read-only in this release).
    Rpki {
        #[command(subcommand)]
        command: RpkiCommands,
    },

    /// Live-updating TUI dashboard showing peers and routes (press q to quit).
    Dashboard,
}

// ── rpki subcommands ──────────────────────────────────────────────────────────

#[derive(Debug, Subcommand)]
pub enum RpkiCommands {
    /// Show RTR session status and ROA cache statistics.
    Status,

    /// Validate a single prefix + origin AS pair against the current ROA cache.
    Validate {
        /// Prefix in CIDR notation, e.g. "192.0.2.0/24".
        #[arg(value_name = "PREFIX")]
        prefix: String,

        /// Origin AS number to validate.
        #[arg(value_name = "ASN")]
        origin_as: u32,
    },
}

// ── peer subcommands ──────────────────────────────────────────────────────────

#[derive(Debug, Subcommand)]
pub enum PeerCommands {
    /// List all configured BGP peers.
    List,

    /// Show detailed state for a single peer.
    Get {
        /// Peer IPv4 or IPv6 address.
        #[arg(value_name = "ADDRESS")]
        peer: String,
    },

    /// Add a new BGP peer at runtime without restarting the daemon.
    ///
    /// The BGP session starts immediately. Other established sessions are
    /// unaffected. Calling add for an already-configured peer is a no-op.
    ///
    /// Import and export policy default to RFC 8212 behaviour when omitted:
    /// reject-by-default for eBGP peers, accept-by-default for iBGP peers.
    ///
    /// Each option is the setting of a `[[peers]]` entry in the daemon's config
    /// file with the same name, and is checked by the same rules. Nothing is
    /// taken from the file's entry for this address: an option left out has its
    /// default. (`is_rr_client` can only be set in the file.) What `ironbgpd
    /// check` would warn about is printed as a warning, and the peer is added
    /// all the same.
    ///
    /// The peer's address is positional because `--address` already names the
    /// daemon's endpoint on every subcommand.
    Add {
        /// Peer IPv4 or IPv6 address.
        #[arg(value_name = "ADDRESS")]
        peer: String,

        /// Remote AS number. AS 0 and AS 23456 (`AS_TRANS`) are rejected.
        #[arg(long, value_name = "ASN")]
        remote_as: u32,

        /// TCP port to dial (default: 179).
        #[arg(long, value_name = "PORT")]
        port: Option<u16>,

        /// Import-policy default action.
        ///
        /// Omit to use RFC 8212 defaults (reject for eBGP, accept for iBGP).
        #[arg(long, value_name = "accept|reject")]
        import_default: Option<Decision>,

        /// Export-policy default action.
        ///
        /// Omit to use RFC 8212 defaults (reject for eBGP, accept for iBGP).
        #[arg(long, value_name = "accept|reject")]
        export_default: Option<Decision>,

        /// RFC 2385 TCP MD5 authentication password (1–80 bytes).
        ///
        /// An empty value is an error: it would otherwise add the peer
        /// without authentication.
        #[arg(long, value_name = "PASSWORD", value_parser = Md5PasswordParser)]
        md5_password: Option<Md5Password>,

        /// What an IPv4 route this daemon originates carries as `NEXT_HOP` toward
        /// this peer: `rewrite` (default) or `preserve`.
        ///
        /// `rewrite` is RFC 4271 section 5.1.3's conventional behaviour: an
        /// eBGP peer is sent the daemon's own address on the session whatever
        /// next hop the route was originated with. `preserve` sends the next
        /// hop it was originated with, which section 5.1.3 allows toward an
        /// external peer only when that peer shares a subnet with the address:
        /// the daemon does not check that. A peer is never sent its own
        /// address either way.
        #[arg(long, value_name = "rewrite|preserve")]
        originated_next_hop_v4: Option<OriginatedNextHop>,

        /// The same for an IPv6 route this daemon originates.
        #[arg(long, value_name = "rewrite|preserve")]
        originated_next_hop_v6: Option<OriginatedNextHop>,

        /// RFC 4271 section 9.2.1.1 minimum route advertisement interval, in seconds
        /// (0–600): a changed route is sent no sooner than this after the
        /// last announcement of its prefix to this peer. `0` turns it off.
        ///
        /// Omit for the default: none, toward any peer. RFC 4271 suggests 30
        /// toward eBGP.
        #[arg(long, value_name = "SECONDS")]
        advertisement_interval: Option<u16>,

        /// The most IPv4 prefixes the peer may send. One more and the daemon
        /// closes the session with a Cease NOTIFICATION, "Maximum Number of
        /// Prefixes Reached" (RFC 4486 section 4). Omit for no IPv4 limit.
        #[arg(long, value_name = "COUNT")]
        max_prefixes_v4: Option<u32>,

        /// The same for IPv6, checked independently.
        #[arg(long, value_name = "COUNT")]
        max_prefixes_v6: Option<u32>,

        /// Seconds after a prefix limit closes the session at which it is
        /// started again. Omit, or 0, to keep it down until the `StartPeer` RPC.
        #[arg(long, value_name = "SECONDS")]
        max_prefixes_restart: Option<u16>,

        #[command(flatten)]
        settings: PeerSettings,
    },

    /// Remove a BGP peer at runtime without restarting the daemon.
    ///
    /// All routes learned from this peer are withdrawn from the Loc-RIB before
    /// state is cleaned up. Other established sessions are unaffected.
    Remove {
        /// Peer IPv4 or IPv6 address.
        #[arg(value_name = "ADDRESS")]
        peer: String,
    },
}

/// The settings of `peer add` that need a daemon with `FEATURE_PEER_SETTINGS`.
/// An older one would ignore them, so the command then fails and adds nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, clap::Args)]
pub struct PeerSettings {
    /// The Hold Time to propose, in seconds: 0, which turns the hold timer and
    /// our KEEPALIVEs off, or at least 3 (RFC 4271 section 4.2). Omit for the
    /// daemon's own `hold_time`.
    #[arg(long, value_name = "SECONDS")]
    pub hold_time: Option<u16>,

    /// Seconds to wait after a failed dial before the next, at least 1. Omit
    /// for 120.
    #[arg(long, value_name = "SECONDS")]
    pub connect_retry_time: Option<u16>,

    /// The longest, in seconds, that a route kept by Graceful Restart may stay
    /// stale (RFC 8538 section 4.1). 0 turns this timer off. Omit for 180.
    #[arg(long, value_name = "SECONDS")]
    pub stale_route_time: Option<u16>,

    /// The daemon's BGP Role on this session: what the daemon's side is to the
    /// peer (RFC 9234), so `customer` for a peer that is a transit provider.
    /// eBGP only. Omit for no role and no route-leak prevention.
    #[arg(long, value_name = "provider|rs|rs_client|customer|peer")]
    pub role: Option<BgpRole>,

    /// The peer is in another Member-AS of the daemon's confederation (RFC
    /// 5065). Needs `confederation_id` in the daemon's config file.
    #[arg(long)]
    pub confederation_member: bool,

    /// Prefixes, in CIDR notation, that the peer may blackhole, and anything
    /// they cover (RFC 7999 section 3.3). Separate them with commas or repeat
    /// the option. Omit to ignore announcements tagged BLACKHOLE.
    #[arg(long, value_name = "PREFIX", value_delimiter = ',')]
    pub blackhole_authorized_prefixes: Vec<String>,

    /// The IP TTL to send with, for an eBGP peer up to that many hops away, 1
    /// to 255. Omit for 1: directly connected.
    #[arg(
        long,
        value_name = "TTL",
        value_parser = clap::value_parser!(u8).range(1..),
        conflicts_with = "ttl_security_hops"
    )]
    pub ebgp_multihop: Option<u8>,

    /// GTSM (RFC 5082): send with TTL 255 and drop what arrives from the peer
    /// with a TTL below 256 minus this, 1 (directly connected) to 254. The peer
    /// needs it too.
    #[arg(
        long,
        value_name = "HOPS",
        value_parser = clap::value_parser!(u8).range(1..=254)
    )]
    pub ttl_security_hops: Option<u8>,

    /// Import-policy default action for IPv6 routes. Omit for the same as
    /// --import-default.
    #[arg(long, value_name = "accept|reject")]
    pub import_default_v6: Option<Decision>,

    /// Send this iBGP peer the daemon's own address as the next hop.
    #[arg(long)]
    pub next_hop_self: bool,

    /// The reason sent when the daemon stops (RFC 9003), at most 128 bytes.
    /// Omit for the daemon's own `shutdown_message`; "" sends none.
    #[arg(long, value_name = "TEXT")]
    pub shutdown_message: Option<String>,

    /// Seconds before a session that ended starts again by itself, at least 1.
    /// Omit for 1.
    #[arg(long, value_name = "SECONDS")]
    pub idle_hold_time: Option<u16>,

    /// The longest that wait may grow to while the session keeps failing. Omit
    /// for 60.
    #[arg(long, value_name = "SECONDS")]
    pub max_idle_hold_time: Option<u16>,

    /// How many times in a row to start the session again for a peer that keeps
    /// refusing it, or keeps passing its prefix limit (RFC 4486 section 4). 0
    /// for no bound. Omit for 10.
    #[arg(long, value_name = "COUNT")]
    pub automatic_retry_limit: Option<u16>,

    /// The most prefixes a second to send this peer in bulk (full tables and
    /// ordinary changes); single and urgent changes never wait for it. At least
    /// 1. Omit for no limit.
    #[arg(long, value_name = "PREFIXES")]
    pub send_rate_limit: Option<u32>,
}

/// Parses the global `--address`: the daemon's endpoint, a URL with a scheme.
///
/// Without a scheme the endpoint can never be reached, and the failure
/// surfaces as an opaque `transport error` on the first RPC. A bare IP address
/// is the likely mistake: a peer's address given to `--address` (which every
/// subcommand accepts, `peer add` included) instead of as the peer.
fn parse_daemon_url(value: &str) -> Result<String, String> {
    if value.contains("://") {
        return Ok(value.to_owned());
    }
    let hint = if value.parse::<std::net::IpAddr>().is_ok() {
        format!(
            "; to name a peer, give its address as an argument, e.g. \
             `ironbgp peer add {value} --remote-as <ASN>`"
        )
    } else {
        String::new()
    };
    Err(format!(
        "--address is the daemon's endpoint URL, e.g. http://127.0.0.1:50051{hint}"
    ))
}

/// Parses `--md5-password` without ever echoing it. clap's own error for a
/// value that fails to parse quotes the value (`invalid value '…' for …`), so
/// the error is built here, from the reason alone.
#[derive(Debug, Clone, Copy)]
pub struct Md5PasswordParser;

impl TypedValueParser for Md5PasswordParser {
    type Value = Md5Password;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        _arg: Option<&clap::Arg>,
        value: &OsStr,
    ) -> Result<Md5Password, clap::Error> {
        let reject = |kind, why: &dyn std::fmt::Display| {
            clap::Error::raw(kind, format!("invalid --md5-password: {why}\n")).with_cmd(cmd)
        };
        let text = value
            .to_str()
            .ok_or_else(|| reject(ErrorKind::InvalidUtf8, &"not valid UTF-8"))?;
        Md5Password::new(text).map_err(|e| reject(ErrorKind::ValueValidation, &e))
    }
}

// ── route subcommands ─────────────────────────────────────────────────────────

#[derive(Debug, Subcommand)]
pub enum RouteCommands {
    /// List all best routes in the Loc-RIB.
    List {
        /// Only show routes whose best-path winner is this peer.
        #[arg(long, value_name = "ADDRESS")]
        peer: Option<String>,
    },

    /// Show the best route for a CIDR prefix.
    Best {
        /// Prefix in CIDR notation, e.g. 10.0.0.0/8.
        prefix: String,
    },

    /// List all candidate routes for a CIDR prefix.
    Candidates {
        /// Prefix in CIDR notation, e.g. 10.0.0.0/8.
        prefix: String,
    },

    /// Inject a locally originated route into the Loc-RIB.
    ///
    /// Idempotent: re-originating the same prefix replaces the existing route.
    /// Export policy still applies; the route is advertised to all eligible peers.
    ///
    /// By default an eBGP peer is sent the daemon's own address, not
    /// --next-hop (RFC 4271 section 5.1.3), and a peer that is sent something
    /// else is listed in the output. A peer can be set to keep --next-hop with
    /// `peer add --originated-next-hop-v4 preserve` (v6 likewise); pass
    /// --exact-next-hop to have the command fail, originating nothing, when an
    /// established peer would be sent a different one.
    Originate {
        /// Prefix in CIDR notation, e.g. 192.0.2.0/24 or 198.51.100.1/32.
        prefix: String,

        /// Next-hop IP address, of the prefix's family. For an IPv6 prefix,
        /// `::` means the daemon itself (its `local_ipv6`).
        #[arg(long, value_name = "IP")]
        next_hop: String,

        /// BGP origin attribute (default: igp).
        #[arg(long, value_enum, default_value_t = OriginArg::Igp)]
        origin: OriginArg,

        /// Standard community values in AS:value notation, e.g. 65000:666.
        /// May be repeated.
        #[arg(long = "community", value_name = "AS:VALUE")]
        communities: Vec<String>,

        /// Local preference (iBGP only).
        #[arg(long, value_name = "N")]
        local_pref: Option<u32>,

        /// Multi-exit discriminator.
        #[arg(long, value_name = "N")]
        med: Option<u32>,

        /// Fail, originating nothing, unless every established peer that
        /// export policy lets receive the route is sent exactly --next-hop.
        #[arg(long)]
        exact_next_hop: bool,
    },

    /// Withdraw a locally originated route from the Loc-RIB.
    ///
    /// No-op if the prefix was not previously originated.
    Withdraw {
        /// Prefix in CIDR notation, e.g. 192.0.2.0/24.
        prefix: String,
    },

    /// List all locally originated routes.
    ListOriginated,

    /// Show the limit on originated routes, and what counts toward it, for
    /// each address family.
    Limits,
}

// ── watch subcommands ─────────────────────────────────────────────────────────

#[derive(Debug, Subcommand)]
pub enum WatchCommands {
    /// Stream live Loc-RIB changes to stdout.
    ///
    /// Delivers a snapshot of current best routes (CURRENT events), an
    /// `END_INITIAL` sentinel, then live ANNOUNCED/WITHDRAWN deltas until
    /// Ctrl-C or the daemon closes the stream.
    Routes {
        /// Filter the initial snapshot to routes from this peer address.
        /// Use "local" to see only locally originated routes.
        #[arg(long, value_name = "ADDRESS")]
        peer: Option<String>,
    },

    /// Stream live peer session changes to stdout.
    ///
    /// Delivers a snapshot of current peer states (CURRENT events), an
    /// `END_INITIAL` sentinel, then live CHANGED events until Ctrl-C or the
    /// daemon closes the stream.
    Peers,
}

// ── policy subcommands ────────────────────────────────────────────────────────

#[derive(Debug, Subcommand)]
pub enum PolicyCommands {
    /// Replace the import-policy default for a peer (soft reconfiguration).
    ///
    /// Re-evaluates the peer's Adj-RIB-In against the new policy and propagates
    /// any Loc-RIB changes to all established peers — no session reset required.
    /// The daemon saves the change: it applies across restarts.
    SetImport {
        /// Peer IPv4 or IPv6 address.
        #[arg(value_name = "ADDRESS")]
        peer: String,
        /// New default action.
        decision: Decision,
    },

    /// Replace the export-policy default for a peer (soft reconfiguration).
    ///
    /// Re-evaluates the Loc-RIB for this peer against the new policy; the peer
    /// receives UPDATEs for newly accepted prefixes and WITHDRAWs for rejected
    /// ones — no session reset required.
    /// The daemon saves the change: it applies across restarts.
    SetExport {
        /// Peer IPv4 or IPv6 address.
        #[arg(value_name = "ADDRESS")]
        peer: String,
        /// New default action.
        decision: Decision,
    },

    /// List the saved policy changes. `set-import` and `set-export` are saved
    /// by the daemon and override its config file across restarts.
    List,

    /// Delete a saved policy change and return the peer to its definition.
    Clear {
        /// Peer IPv4 or IPv6 address.
        #[arg(value_name = "ADDRESS")]
        peer: String,
        /// Which saved change to delete.
        direction: DirectionArg,
    },
}

/// Which default policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DirectionArg {
    Import,
    Export,
}

/// Policy default action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Decision {
    /// Accept routes by default.
    Accept,
    /// Reject routes by default (RFC 8212 behaviour for eBGP).
    Reject,
}

impl Decision {
    /// Returns `true` for [`Decision::Accept`], `false` for [`Decision::Reject`].
    pub fn as_bool(self) -> bool {
        self == Self::Accept
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_debug_assert() {
        Cli::command().debug_assert();
    }

    #[test]
    fn decision_as_bool() {
        assert!(Decision::Accept.as_bool());
        assert!(!Decision::Reject.as_bool());
    }

    #[test]
    fn default_address() {
        let cli = Cli::parse_from(["ironbgp", "peer", "list"]);
        assert_eq!(cli.address, "http://127.0.0.1:50051");
    }

    #[test]
    fn address_flag_override() {
        let cli = Cli::parse_from([
            "ironbgp",
            "--address",
            "http://10.0.0.1:9090",
            "peer",
            "list",
        ]);
        assert_eq!(cli.address, "http://10.0.0.1:9090");
    }

    #[test]
    fn peer_add_minimal_parses() {
        let cli = Cli::parse_from(["ironbgp", "peer", "add", "10.0.0.3", "--remote-as", "65003"]);
        if let Commands::Peer {
            command:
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
                },
        } = cli.command
        {
            assert_eq!(peer, "10.0.0.3");
            assert_eq!(remote_as, 65003);
            assert!(port.is_none());
            assert!(
                originated_next_hop_v4.is_none() && originated_next_hop_v6.is_none(),
                "omitted means the daemon's default, which is rewrite"
            );
            assert!(
                import_default.is_none(),
                "omitted import_default must be None (RFC 8212)"
            );
            assert!(
                export_default.is_none(),
                "omitted export_default must be None (RFC 8212)"
            );
            assert!(md5_password.is_none());
            assert!(
                advertisement_interval.is_none(),
                "omitted means the daemon's default"
            );
            assert_eq!(
                (max_prefixes_v4, max_prefixes_v6, max_prefixes_restart),
                (None, None, None),
                "omitted means no limit"
            );
            assert_eq!(settings, PeerSettings::default());
        } else {
            panic!("expected peer add");
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)] // one line per option, twice
    fn peer_add_all_flags_parses() {
        let cli = Cli::parse_from([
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
            "reject",
            "--md5-password",
            "s3cr3t",
            "--originated-next-hop-v4",
            "preserve",
            "--originated-next-hop-v6",
            "rewrite",
            "--advertisement-interval",
            "0",
            "--max-prefixes-v4",
            "1000",
            "--max-prefixes-v6",
            "200",
            "--max-prefixes-restart",
            "300",
            "--hold-time",
            "0",
            "--connect-retry-time",
            "5",
            "--stale-route-time",
            "0",
            "--role",
            "rs_client",
            "--confederation-member",
            "--blackhole-authorized-prefixes",
            "192.0.2.0/24,2001:db8::/32",
            "--blackhole-authorized-prefixes",
            "198.51.100.0/24",
            "--ebgp-multihop",
            "255",
            "--import-default-v6",
            "reject",
            "--next-hop-self",
            "--shutdown-message",
            "",
            "--idle-hold-time",
            "2",
            "--max-idle-hold-time",
            "90",
            "--automatic-retry-limit",
            "0",
        ]);
        if let Commands::Peer {
            command:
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
                },
        } = cli.command
        {
            assert_eq!(originated_next_hop_v4, Some(OriginatedNextHop::Preserve));
            assert_eq!(originated_next_hop_v6, Some(OriginatedNextHop::Rewrite));
            assert_eq!(advertisement_interval, Some(0));
            assert_eq!(max_prefixes_v4, Some(1000));
            assert_eq!(max_prefixes_v6, Some(200));
            assert_eq!(max_prefixes_restart, Some(300));
            assert_eq!(
                settings,
                PeerSettings {
                    hold_time: Some(0),
                    connect_retry_time: Some(5),
                    stale_route_time: Some(0),
                    role: Some(BgpRole::RsClient),
                    confederation_member: true,
                    blackhole_authorized_prefixes: vec![
                        "192.0.2.0/24".into(),
                        "2001:db8::/32".into(),
                        "198.51.100.0/24".into(),
                    ],
                    ebgp_multihop: Some(255),
                    ttl_security_hops: None,
                    import_default_v6: Some(Decision::Reject),
                    next_hop_self: true,
                    shutdown_message: Some(String::new()),
                    idle_hold_time: Some(2),
                    max_idle_hold_time: Some(90),
                    automatic_retry_limit: Some(0),
                    send_rate_limit: None,
                }
            );
            assert_eq!(peer, "10.0.0.3");
            assert_eq!(remote_as, 65003);
            assert_eq!(port, Some(1179));
            assert_eq!(import_default, Some(Decision::Accept));
            assert_eq!(export_default, Some(Decision::Reject));
            assert_eq!(
                md5_password.as_ref().map(Md5Password::expose_secret),
                Some("s3cr3t")
            );
        } else {
            panic!("expected peer add");
        }
    }

    /// `--md5-password ""` must not parse: an empty key would reach the daemon
    /// as proto3's unset string and add the peer without TCP MD5.
    #[test]
    fn peer_add_rejects_empty_md5_password() {
        let err = Cli::try_parse_from([
            "ironbgp",
            "peer",
            "add",
            "10.0.0.3",
            "--remote-as",
            "65003",
            "--md5-password",
            "",
        ])
        .expect_err("empty --md5-password must be rejected");
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
    }

    fn peer_add_with_password(password: &str) -> Result<Cli, clap::Error> {
        Cli::try_parse_from([
            "ironbgp",
            "peer",
            "add",
            "10.0.0.3",
            "--remote-as",
            "65003",
            "--md5-password",
            password,
        ])
    }

    /// 80 bytes parses; 81 is refused, and neither the rendered error nor its
    /// `Debug` form quotes the value (clap's default error would).
    #[test]
    fn peer_add_over_long_md5_password_is_not_echoed() {
        assert!(peer_add_with_password(&"é".repeat(40)).is_ok());

        let secret = format!("hunter2-secret{}", "x".repeat(67));
        let err = peer_add_with_password(&secret).expect_err("81 bytes");
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
        let shown = err.to_string();
        assert!(shown.contains("--md5-password"), "{shown}");
        assert!(shown.contains("81 bytes"), "{shown}");
        for out in [shown, format!("{err:?}"), format!("{:?}", err.render())] {
            assert!(!out.contains("hunter2"), "leaked: {out}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn peer_add_non_utf8_md5_password_is_not_echoed() {
        use std::os::unix::ffi::OsStringExt;

        let mut args: Vec<std::ffi::OsString> = [
            "ironbgp",
            "peer",
            "add",
            "10.0.0.3",
            "--remote-as",
            "65003",
            "--md5-password",
        ]
        .map(Into::into)
        .into();
        args.push(std::ffi::OsString::from_vec(b"hunter2\xff".to_vec()));
        let err = Cli::try_parse_from(args).expect_err("not UTF-8");
        assert_eq!(err.kind(), clap::error::ErrorKind::InvalidUtf8);
        assert!(!err.to_string().contains("hunter2"), "{err}");
    }

    /// The parsed command line can be logged.
    #[test]
    fn parsed_cli_debug_redacts_the_md5_password() {
        let cli = peer_add_with_password("hunter2-secret").unwrap();
        for out in [format!("{cli:?}"), format!("{cli:#?}")] {
            assert!(!out.contains("hunter2"), "leaked: {out}");
        }
    }

    #[test]
    fn peer_remove_parses() {
        let cli = Cli::parse_from(["ironbgp", "peer", "remove", "10.0.0.3"]);
        if let Commands::Peer {
            command: PeerCommands::Remove { peer },
        } = cli.command
        {
            assert_eq!(peer, "10.0.0.3");
        } else {
            panic!("expected peer remove");
        }
    }

    // ── the peer's address is not the daemon's (issue #316) ──────────────────
    //
    // `--address` is global: every subcommand accepts it, and it names the
    // daemon's endpoint. A subcommand argument with the same id used to
    // replace it, so `peer add --address <PEER>` dialled the peer's IP as the
    // daemon and failed with `transport error`.

    const DAEMON: &str = "http://192.0.2.200:50051";

    /// The daemon endpoint and the peer address a command line parsed to.
    fn endpoint_and_peer(args: &[&str]) -> (String, String) {
        let cli = Cli::try_parse_from(args).unwrap();
        let peer = match cli.command {
            Commands::Peer {
                command: PeerCommands::Add { peer, .. } | PeerCommands::Remove { peer },
            } => peer,
            other => panic!("expected peer add or remove, got {other:?}"),
        };
        (cli.address, peer)
    }

    #[test]
    fn peer_add_keeps_the_daemon_endpoint_separate_from_the_peer() {
        for (args, daemon) in [
            // Without a global --address: the default endpoint.
            (
                vec!["ironbgp", "peer", "add", "10.0.0.3", "--remote-as", "65003"],
                "http://127.0.0.1:50051",
            ),
            // Before the subcommand, where the README puts it.
            (
                vec![
                    "ironbgp",
                    "--address",
                    DAEMON,
                    "peer",
                    "add",
                    "10.0.0.3",
                    "--remote-as",
                    "65003",
                ],
                DAEMON,
            ),
            // After it: a global argument is accepted anywhere.
            (
                vec![
                    "ironbgp",
                    "peer",
                    "add",
                    "10.0.0.3",
                    "--remote-as",
                    "65003",
                    "--address",
                    DAEMON,
                ],
                DAEMON,
            ),
        ] {
            assert_eq!(
                endpoint_and_peer(&args),
                (daemon.to_owned(), "10.0.0.3".to_owned()),
                "{args:?}"
            );
        }
    }

    #[test]
    fn peer_remove_keeps_the_daemon_endpoint_separate_from_the_peer() {
        for (args, daemon) in [
            (
                vec!["ironbgp", "peer", "remove", "10.0.0.9"],
                "http://127.0.0.1:50051",
            ),
            (
                vec!["ironbgp", "--address", DAEMON, "peer", "remove", "10.0.0.9"],
                DAEMON,
            ),
            (
                vec!["ironbgp", "peer", "remove", "10.0.0.9", "--address", DAEMON],
                DAEMON,
            ),
        ] {
            assert_eq!(
                endpoint_and_peer(&args),
                (daemon.to_owned(), "10.0.0.9".to_owned()),
                "{args:?}"
            );
        }
    }

    /// The spelling the README used to document. `--address` is the daemon's
    /// endpoint, so a bare IP address there is refused, with what to write.
    #[test]
    fn the_old_peer_add_spelling_is_refused_with_what_to_use() {
        let err = Cli::try_parse_from([
            "ironbgp",
            "peer",
            "add",
            "--address",
            "10.0.0.3",
            "--remote-as",
            "65003",
        ])
        .expect_err("a bare IP is not an endpoint");
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
        let shown = err.to_string();
        assert!(shown.contains("daemon's endpoint URL"), "{shown}");
        assert!(shown.contains("peer add 10.0.0.3 --remote-as"), "{shown}");

        // Before the subcommand it is the same value for the same option; the
        // peer is still missing, which clap reports first.
        let err = Cli::try_parse_from([
            "ironbgp",
            "--address",
            "10.0.0.3",
            "peer",
            "add",
            "--remote-as",
            "65003",
        ])
        .expect_err("no peer was named");
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }

    /// Any endpoint without a scheme fails at the first RPC with an opaque
    /// `transport error`: it is refused at parse time instead.
    #[test]
    fn a_daemon_endpoint_needs_a_scheme() {
        for bad in [
            "127.0.0.1:50051",
            "localhost:50051",
            "[::1]:50051",
            "daemon",
        ] {
            let err =
                Cli::try_parse_from(["ironbgp", "--address", bad, "peer", "list"]).expect_err(bad);
            assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation, "{bad}");
        }
        for good in [
            "http://127.0.0.1:50051",
            "https://[::1]:50051",
            "http://daemon:1",
        ] {
            let cli =
                Cli::try_parse_from(["ironbgp", "--address", good, "peer", "list"]).expect(good);
            assert_eq!(cli.address, good);
        }
    }

    /// No subcommand may declare an argument with the id of a global one: clap
    /// would let it replace the global value (here, the daemon's endpoint) for
    /// that subcommand. `Command::debug_assert` does not catch it.
    #[test]
    fn no_subcommand_argument_shadows_a_global_argument() {
        fn walk(cmd: &clap::Command, globals: &[String], path: &str, clashes: &mut Vec<String>) {
            for arg in cmd.get_arguments() {
                let id = arg.get_id().as_str();
                if !arg.is_global_set() && globals.iter().any(|g| g == id) {
                    clashes.push(format!("{path} `{id}`"));
                }
            }
            for sub in cmd.get_subcommands() {
                walk(sub, globals, &format!("{path} {}", sub.get_name()), clashes);
            }
        }

        let root = Cli::command();
        let globals: Vec<String> = root
            .get_arguments()
            .filter(|a| a.is_global_set())
            .map(|a| a.get_id().to_string())
            .collect();
        assert!(globals.contains(&"address".to_owned()), "{globals:?}");
        let mut clashes = Vec::new();
        for sub in root.get_subcommands() {
            walk(sub, &globals, sub.get_name(), &mut clashes);
        }
        assert!(clashes.is_empty(), "shadow a global argument: {clashes:?}");
    }

    #[test]
    fn route_originate_defaults() {
        let cli = Cli::parse_from([
            "ironbgp",
            "route",
            "originate",
            "192.0.2.0/24",
            "--next-hop",
            "10.0.0.1",
        ]);
        if let Commands::Route {
            command:
                RouteCommands::Originate {
                    origin,
                    communities,
                    local_pref,
                    med,
                    exact_next_hop,
                    ..
                },
        } = cli.command
        {
            assert_eq!(origin, OriginArg::Igp);
            assert!(communities.is_empty());
            assert!(local_pref.is_none());
            assert!(med.is_none());
            assert!(!exact_next_hop, "the default is normal export policy");
        } else {
            panic!("expected Originate");
        }
    }

    #[test]
    fn route_originate_all_flags() {
        let cli = Cli::parse_from([
            "ironbgp",
            "route",
            "originate",
            "198.51.100.1/32",
            "--next-hop",
            "10.0.0.1",
            "--origin",
            "incomplete",
            "--community",
            "65000:666",
            "--local-pref",
            "200",
            "--med",
            "50",
            "--exact-next-hop",
        ]);
        if let Commands::Route {
            command:
                RouteCommands::Originate {
                    prefix,
                    next_hop,
                    origin,
                    communities,
                    local_pref,
                    med,
                    exact_next_hop,
                },
        } = cli.command
        {
            assert!(exact_next_hop);
            assert_eq!(prefix, "198.51.100.1/32");
            assert_eq!(next_hop, "10.0.0.1");
            assert_eq!(origin, OriginArg::Incomplete);
            assert_eq!(communities, vec!["65000:666"]);
            assert_eq!(local_pref, Some(200));
            assert_eq!(med, Some(50));
        } else {
            panic!("expected Originate");
        }
    }

    #[test]
    fn route_withdraw_parses() {
        let cli = Cli::parse_from(["ironbgp", "route", "withdraw", "192.0.2.0/24"]);
        assert!(matches!(
            cli.command,
            Commands::Route {
                command: RouteCommands::Withdraw { .. }
            }
        ));
    }

    #[test]
    fn route_list_originated_parses() {
        let cli = Cli::parse_from(["ironbgp", "route", "list-originated"]);
        assert!(matches!(
            cli.command,
            Commands::Route {
                command: RouteCommands::ListOriginated
            }
        ));
    }

    #[test]
    fn route_limits_parses() {
        let cli = Cli::parse_from(["ironbgp", "route", "limits"]);
        assert!(matches!(
            cli.command,
            Commands::Route {
                command: RouteCommands::Limits
            }
        ));
    }

    #[test]
    fn watch_routes_no_filter() {
        let cli = Cli::parse_from(["ironbgp", "watch", "routes"]);
        if let Commands::Watch {
            command: WatchCommands::Routes { peer },
        } = cli.command
        {
            assert!(peer.is_none());
        } else {
            panic!("expected Watch Routes");
        }
    }

    #[test]
    fn watch_routes_with_peer_filter() {
        let cli = Cli::parse_from(["ironbgp", "watch", "routes", "--peer", "10.0.0.1"]);
        if let Commands::Watch {
            command: WatchCommands::Routes { peer },
        } = cli.command
        {
            assert_eq!(peer.as_deref(), Some("10.0.0.1"));
        } else {
            panic!("expected Watch Routes --peer");
        }
    }

    #[test]
    fn watch_peers_parses() {
        let cli = Cli::parse_from(["ironbgp", "watch", "peers"]);
        assert!(matches!(
            cli.command,
            Commands::Watch {
                command: WatchCommands::Peers
            }
        ));
    }

    #[test]
    fn peer_add_rejects_an_unknown_originated_next_hop() {
        let err = Cli::try_parse_from([
            "ironbgp",
            "peer",
            "add",
            "10.0.0.3",
            "--remote-as",
            "65003",
            "--originated-next-hop-v4",
            "keep",
        ])
        .expect_err("only rewrite and preserve exist");
        assert!(err.to_string().contains("keep"), "{err}");
    }
}
