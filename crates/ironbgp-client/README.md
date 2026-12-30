# ironbgp-client

Typed async Rust client for the `ironbgpd` gRPC management API.

Use this crate to embed BGP operational data into your own Rust application — query
peers and routes, stream live changes, originate routes, or change policy at runtime,
all without shelling out to the `ironbgp` CLI.

```toml
[dependencies]
ironbgp-client = "0.2"
```

Building needs `protoc` (see [Limits and requirements](#limits-and-requirements)).
Changes between versions, and how to upgrade from 0.1, are in
[CHANGELOG.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-client/CHANGELOG.md).

---

## What does this crate do?

`ironbgpd` exposes five gRPC services in `proto/ironbgp/v1/management.proto`:
`PeerService`, `RibService`, `PolicyService`, `OriginationService` and `RpkiService`.
There is no separate watch service: `WatchPeers` and `WatchRoutes` are streaming calls of
the Peer and RIB services. This crate wraps those services in a typed, async Rust API so you never have to write Protobuf
or gRPC boilerplate. It also provides:

- **`DaemonClient` trait** — the abstract interface. Write code against the trait; inject
  a real client in production and your own fake in tests.
- **`IronbgpClient`** — the concrete gRPC implementation.
- **`types` module** — decoded response types (`PeerState`, `Route`, `RouteEvent`, etc.)
  that are plain Rust structs with no Protobuf imports.

---

## Quick start

```rust,no_run
use ironbgp_client::{DaemonClient, IronbgpClient};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut client = IronbgpClient::connect("http://127.0.0.1:50051")?;

    // List all BGP peers
    for peer in client.list_peers().await? {
        println!("{} — {:?}", peer.address, peer.session_state);
    }

    // Get all best routes, a page at a time
    for route in client.list_all_routes(None).await? {
        // `next_hop` is `None` when the route has no NEXT_HOP.
        println!("{} via {:?}", route.prefix, route.next_hop);
    }

    Ok(())
}
```

### Mutual TLS

A daemon listening beyond loopback normally requires a client certificate (see
[Securing the management API](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#securing-the-management-api)):

```rust,no_run
use ironbgp_client::{ClientTls, IronbgpClient};

# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let runtime = tokio::runtime::Runtime::new()?;
# let _guard = runtime.enter();
let tls = ClientTls::from_files("ca.pem", "operator.pem", "operator.key")?;
let client = IronbgpClient::connect_tls("https://192.0.2.10:50051", &tls)?;
# Ok(())
# }
```

`ClientTls::from_pem` takes PEM already in memory, and `with_server_name`
overrides the name expected in the daemon's certificate. The channel is lazy:
a certificate either side rejects shows up as an error from the first RPC, and
a call the daemon does not allow returns `PERMISSION_DENIED`.

The `test-util` feature adds `test_pki`, which generates throwaway
certificates for tests.

---

## `DaemonClient` trait

Every method returns a future that is `Send`, so calls can be spawned on a
multi-threaded Tokio runtime. The trait itself has no supertraits: it does not require
the implementing type to be `Send` or `'static`.

```rust,no_run
use std::net::IpAddr;
use ironbgp_client::{DaemonClient, types::{PeerState, Route, RouteEvent, PeerEvent}};
use ironbgp_client::error::ClientError;

// The trait provides:
async fn list_peers(client: &mut impl DaemonClient) -> Result<Vec<PeerState>, ClientError> {
    client.list_peers().await
}
```

### Available methods

| Method | Description |
|---|---|
| `list_peers()` | All configured peers and their session state |
| `get_peer(addr)` | One peer by IP address; `NOT_FOUND` if not configured |
| `list_routes(peer)` | Best routes in Loc-RIB, optionally filtered by peer IP |
| `list_all_routes(peer)` | Like `list_routes` but follows pagination transparently |
| `get_best_route(prefix)` | Best route for a CIDR prefix, or `None` if absent |
| `list_candidates(prefix)` | All candidate routes for a prefix (all peers, not just best) |
| `set_import_default(peer, accept)` | Change import policy default at runtime |
| `set_export_default(peer, accept)` | Change export policy default at runtime |
| `expect_daemon_instance(instance)` | Send every origination and withdrawal from now on to that daemon process only; see [noticing a restart](#noticing-a-daemon-restart). Sends nothing itself |
| `originate_route(params)` | Inject a route from the daemon into the Loc-RIB |
| `originate_routes(vec)` | Batch origination |
| `withdraw_originated_route(prefix)` | Withdraw a previously originated route |
| `withdraw_originated_routes(vec)` | Batch withdrawal |
| `list_originated_routes()` | All currently originated routes |
| `originated_routes()` | The same, plus `daemon_instance_id`; reads every page into one `Vec` |
| `originated_routes_page(size, token)` | One page of the originated routes; see [`OriginatedPages`](#reading-a-large-originated-table) |
| `origination_limits()` | Each family's limit on originated routes, the routes originated and the places held by requests in progress, with `daemon_instance_id` |
| `get_export_status(peer, prefixes, expect)` | Per-peer export readback (ADR-066) for up to 1,024 prefixes |
| `list_stored_policies()` | Saved policy changes and what is in force |
| `clear_stored_policy(peer, direction)` | Delete a saved change |
| `watch_routes(peer)` | Stream live RIB changes (snapshot + deltas) |
| `watch_peers()` | Stream live peer state changes |
| `add_peer(params)` | Add a peer at runtime without restarting the daemon |
| `remove_peer(addr)` | Remove a peer and withdraw all its routes from the Loc-RIB |
| `soft_reset(addr, afi_safi)` | Send a ROUTE-REFRESH (RFC 2918) for `"ipv4"` or `"ipv6"` |
| `complete_replay(instance)` | Tell a daemon started with `replay_timeout` that every originated route is in |
| `get_rpki_status()` | RTR session status and ROA cache statistics |
| `validate_roa(prefix, origin_as)` | Validate one `(prefix, origin AS)` pair against the live ROA cache |

Peer arguments accept IPv4 and IPv6 addresses (the `&str` ones parse either).

### What a `Route` carries

`Route` is the management API's view of a route, not the whole UPDATE. It has the
prefix, the peer, NEXT_HOP, AS_PATH, ORIGIN, LOCAL_PREF, MED, standard, large and
extended communities, ATOMIC_AGGREGATE and AGGREGATOR. It does not carry
ORIGINATOR_ID, CLUSTER_LIST, OTC or unrecognized attributes, which the daemon keeps.
For an IPv6 next hop sent with a link-local address as well, `next_hop` is the global
address only.

### Prefixes compare by value

`Route::prefix` is a `Prefix`. Parsing one clears the bits past the length (RFC 4271
§4.3: "the value of the trailing bits is irrelevant") and writes an IPv6 address as
RFC 5952 recommends, so each destination has one spelling. Equality, hashing and
ordering use it, and comparing with a string parses the string:

```rust
use ironbgp_client::types::Prefix;

let prefix: Prefix = "10.0.0.1/8".parse()?;
assert_eq!(prefix.as_str(), "10.0.0.0/8");
assert_eq!(prefix, "10.0.0.0/8");
assert_eq!(prefix.network().to_string(), "10.0.0.0");

let v6: Prefix = "2001:0DB8:0:0::/32".parse()?;
assert_eq!(v6, "2001:db8::/32".parse::<Prefix>()?);
assert_eq!(v6.to_string(), "2001:db8::/32");
# Ok::<(), ironbgp_client::types::InvalidPrefix>(())
```

---

## Streaming with `watch_routes`

`watch_routes` returns a `BoxStream` of `RouteEvent` values. The stream opens with a
snapshot of the current best routes (`Current` events), then signals `EndInitial`, then
streams `Announced` and `Withdrawn` events as the Loc-RIB changes. `watch_peers` has
the same shape, with `Changed` and `Removed` after `EndInitial`. Each variant carries its
payload: a `Route`, the withdrawn `Prefix`, or a `PeerState`.

Before the snapshot comes `Instance`, once: the daemon process that serves the stream. Another
ID after a reconnect means that the daemon restarted and lost its originated routes. An older
daemon does not say, and its stream begins with the snapshot.

- **The peer filter applies to the snapshot only.** `watch_routes(Some(peer))` limits the
  `Current` events to routes that peer won (`"local"` selects originated routes); the
  live deltas after `EndInitial` are for every peer. Filter them yourself.
- **Deltas are the latest state, not every change** (ADR-083). A prefix that changed
  several times while you were behind arrives once, as it is now; one that came and went
  is not reported. Per prefix the order holds; between prefixes it is the order they
  were first changed. A prefix changed during the snapshot comes after `EndInitial`.
- **The first error ends the stream.** A view that has missed a change is wrong from
  then on, so nothing follows an error. Discard the view, open a new stream and rebuild it
  from the new snapshot. The error is a `ClientError::Rpc` from the daemon or the
  connection, or a `ClientError::Convert` for a message that breaks the schema's rules
  (a missing or extra payload, a prefix that is not CIDR, an unknown enum value).
- **A slow reader is not cut off.** It catches up with the table as it reads: the daemon
  keeps, per subscriber, which prefixes it owes, never more than twice the table. For
  `watch_peers` it compares the peers with what the subscriber was last sent. A daemon from
  before 2026-12-23 ended `watch_peers` with `DATA_LOSS` for a reader over 1024 signals
  behind, and a route change was a signal.
- **`watch_peers` sends a peer when it changed**: its session, its settings or a prefix
  count. `uptime_seconds` alone is not a change, so count it on from the last event.
- **A stream is not a durable log.** It cannot be resumed: after a reconnect or a daemon
  restart, start again from the new snapshot. `watch_peers` behaves the same way.

```rust,no_run
use futures::StreamExt;
use ironbgp_client::{DaemonClient, IronbgpClient, types::RouteEvent};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut client = IronbgpClient::connect("http://127.0.0.1:50051")?;
    let mut stream = client.watch_routes(None).await?;

    while let Some(event) = stream.next().await {
        match event? {
            RouteEvent::Current(route) | RouteEvent::Announced(route) => {
                println!("+ {} via {:?}", route.prefix, route.next_hop);
            }
            RouteEvent::Withdrawn(prefix) => println!("- {prefix}"),
            RouteEvent::EndInitial => println!("--- initial snapshot complete ---"),
            _ => {}
        }
    }
    Ok(())
}
```

---

## Originating routes

```rust,no_run
use ironbgp_client::{
    DaemonClient, IronbgpClient,
    types::{NextHopRequirement, Origin, OriginateRouteParams},
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut client = IronbgpClient::connect("http://127.0.0.1:50051")?;

    let advertised = client.originate_route(OriginateRouteParams {
        prefix:               "203.0.113.0/24".to_owned(),
        next_hop:             "10.0.0.2".to_owned(),
        origin:               Origin::Igp,
        communities:          vec![],
        large_communities:    vec![],
        extended_communities: vec![],
        local_pref:           None,
        med:                  None,
        // The default. `Exact` fails the call, originating nothing, if an
        // established peer would be sent this route with another next hop.
        // It does not constrain a learned route for the same prefix that
        // wins best-path selection instead.
        next_hop_requirement: NextHopRequirement::ExportPolicy,
    }).await?;

    // The next hop in each peer's Adj-RIB-Out entry for the prefix, as the
    // call returns. Success does not mean a peer was sent `10.0.0.2`: an eBGP
    // peer gets this daemon's own address unless it is set to
    // `OriginatedNextHop::Preserve`.
    for a in advertised {
        println!("{} has next hop {}", a.peer_address, a.next_hop);
    }
    Ok(())
}
```

**Success means the daemon accepted the route locally**, subject to best-path selection and
export policy, not that any peer has received or installed it. The returned list (and
`Route::advertised_next_hops`) is an observation of the daemon's Adj-RIB-Out, not a delivery
receipt: an entry can be a better learned path for the prefix rather than this route, or an
earlier advertisement while a newer one is held back by MRAI or still queued, and a missing peer
can be down, filtered, unresolved, withheld or not yet advertised to. Check acceptance at the
receiving router.

An IPv6 prefix is originated the same way, with an IPv6 `next_hop`, or `""` / `"::"` for the
daemon's own `local_ipv6`; a batch may mix the families. An originated route of either family is
reported with `peer_address: None` and `PeerType::Local` by `get_best_route`, `watch_routes` and
`originated_routes()`.

`originate_routes` returns an `OriginateRoutesOutcome` with the count only: read what each
peer has for each route with `originated_routes()` (`Route::advertised_next_hops`). Its response
is a few bytes whatever the batch or the number of peers, so a batch the daemon accepts is always
answered; one over the daemon's 4 MiB request limit is refused with `OUT_OF_RANGE` and nothing is
originated (split it). With `NextHopRequirement::Exact` a refusal is an `FAILED_PRECONDITION` status naming the
peers. Before sending an exact request, or an `AddPeer` with a `Preserve` setting, the client asks
the daemon (`DaemonService.GetFeatures`) whether it implements it: an older daemon would ignore the
field and report success, so the client returns `ClientError::Unsupported` and sends nothing. `AddPeerParams::originated_next_hop_v4` / `_v6` (`OriginatedNextHop`) set what a peer is
sent for an originated route; `PeerState` reports them, and `Route::advertised_next_hops` and
`Route::next_hop_required` are filled by `originated_routes()`. See
[the daemon README](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#services).
The same check is made for an `AddPeer` that sets `max_prefixes_v4`, `max_prefixes_v6` or
`max_prefixes_restart` (`FEATURE_PEER_MAX_PREFIXES`): an older daemon would add the peer with no
limit at all. It is made for the settings from `hold_time` on in `AddPeerParams` too
(`FEATURE_PEER_SETTINGS`).

**Originated routes do not survive a daemon restart**, and a call that times out may or may not
have taken effect. Keep them right with a loop that compares `originated_routes()` with what you
want, as in
[reconciling originated routes](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md#reconciling-originated-routes).
`daemon_instance_id` is different after every restart.

### Noticing a daemon restart

The connection comes back by itself, so after a restart the next write would succeed on a
process that has none of your other routes. Name the process you mean, and that write is refused
instead:

```rust,no_run
use ironbgp_client::{DaemonClient, IronbgpClient, types::OriginateRouteParams};

/// Originates `routes`; after a daemon restart, `all` of them.
async fn block(
    client: &mut IronbgpClient,
    routes: Vec<OriginateRouteParams>,
    all: impl Fn() -> Vec<OriginateRouteParams>,
) -> Result<(), Box<dyn std::error::Error>> {
    let Err(error) = client.originate_routes(routes).await else {
        return Ok(());
    };
    // Nothing was applied, and this is the process that runs now.
    let Some(instance) = error.wrong_daemon_instance() else {
        return Err(error.into());
    };
    client.expect_daemon_instance(Some(instance.clone()));
    client.originate_routes(all()).await?;
    client.complete_replay(&instance).await?;
    Ok(())
}
```

Set it first from `originated_routes()` or from the `Instance` event of a watch stream. It holds
for the four calls that originate and withdraw, on this client. Each then first asks the daemon
whether it honours the expectation, and returns `ClientError::Unsupported` if it is too old to.

### The limit on originated routes

A daemon can have a limit for each family (`max_originated_routes_v4`/`_v6`). Read it when
your controller starts, and again after a daemon restart. An origination that would pass it is
refused whole, and the error says by how much:

```rust,no_run
use ironbgp_client::{DaemonClient, IronbgpClient, types::OriginateRouteParams};

async fn block(
    client: &mut IronbgpClient,
    routes: Vec<OriginateRouteParams>,
) -> Result<(), Box<dyn std::error::Error>> {
    let limits = client.origination_limits().await?;
    if limits.ipv4.max_routes.is_none() {
        eprintln!("the daemon has no limit on IPv4 routes");
    }
    match client.originate_routes(routes).await {
        Ok(_) => Ok(()),
        Err(error) => {
            // Nothing was applied, and sending it again will not help.
            if let Some(over) = error.origination_limit_exceeded().and_then(|e| e.ipv4) {
                let room = over
                    .max_routes
                    .saturating_sub(over.originated + over.in_progress);
                eprintln!("{} routes do not fit in {room} places", over.would_add);
            }
            Err(error.into())
        }
    }
}
```

`origination_limit_exceeded()` returns `None` for every other error. Use it rather than the code
`RESOURCE_EXHAUSTED`, which the gRPC library can also produce by itself.

### Reading a large originated table

`originated_routes()` gathers every page into one `Vec`. To hold one page at a time
instead, read through `OriginatedPages`. Each page has at most the size you ask for,
and every page must come from the same daemon process: if the daemon restarts
between pages, `next_page` fails with `ABORTED` and the reader ends.

```rust,no_run
use std::{collections::HashSet, num::NonZeroU32};
use ironbgp_client::{OriginatedPages, IronbgpClient, types::Prefix};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut client = IronbgpClient::connect("http://127.0.0.1:50051")?;
    let desired: HashSet<Prefix> = ["203.0.113.0/24".parse()?].into();

    let mut pages = OriginatedPages::new(&mut client, NonZeroU32::new(1000).unwrap());
    let mut unwanted = Vec::new();
    while let Some(routes) = pages.next_page().await? {
        unwanted.extend(routes.into_iter().map(|r| r.prefix).filter(|p| !desired.contains(p)));
    }
    println!("{} unwanted, from {:?}", unwanted.len(), pages.daemon_instance_id());
    Ok(())
}
```

`OriginatedPages` works through any `DaemonClient`, so a fake that answers
`originated_routes_page` drives it in tests.

Policy changes (`set_import_default`, `set_export_default`) are saved by the daemon before they
succeed.

---

## Dynamic peer management

Add or remove peers at runtime without restarting the daemon. All other sessions
remain unaffected.

```rust,no_run
use std::net::{IpAddr, Ipv4Addr};
use ironbgp_client::{
    DaemonClient, IronbgpClient,
    types::{AddPeerParams, OriginatedNextHop},
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut client = IronbgpClient::connect("http://127.0.0.1:50051")?;

    // Add an eBGP peer — sessions starts immediately
    let added = client.add_peer(AddPeerParams {
        import_default: Some(true),     // accept all routes from this peer
        export_default: Some(true),     // advertise all best routes to this peer
        // Send this peer originated routes with the next hop they were given.
        originated_next_hop_v4: OriginatedNextHop::Preserve,
        // RFC 4486 §4: one IPv4 prefix over 1,000 closes the session with a
        // Cease, and it stays down until start_peer (no restart wait given).
        max_prefixes_v4: Some(1_000),
        hold_time:       Some(30),
        // Everything else has its default.
        ..AddPeerParams::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 3)), 65003)
    }).await?;

    println!("Peer added.");
    for warning in &added.warnings {
        println!("warning: {warning}"); // what `ironbgpd check` would say
    }

    // Later: remove the peer — routes are withdrawn from the Loc-RIB first
    client.remove_peer(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 3))).await?;

    println!("Peer removed.");
    Ok(())
}
```

`add_peer` is idempotent — calling it for an existing peer is a no-op. It returns once the
daemon has added and saved the peer, or an error naming why it added nothing. After
`UNAVAILABLE` or a timeout the peer may have been added: call again. A daemon that does not
list `FEATURE_PEER_ADD_CONFIRMED` answers `Ok` first and only logs a failure. `remove_peer`
returns an error with `NOT_FOUND` if the address is not a configured peer.

`import_default` / `export_default`:
- `None` — RFC 8212 default (reject for eBGP, accept for iBGP)
- `Some(true)` — accept all routes / advertise all best routes by default
- `Some(false)` — reject all routes / advertise nothing by default

### TCP MD5 passwords

`md5_password` is an `Option<Md5Password>` (RFC 2385). An `Md5Password` is 1 to
80 bytes of text, checked when it is built, so an empty or over-long password
cannot reach the daemon:

```rust
use ironbgp_client::types::{Md5Password, Md5PasswordError};

let password: Md5Password = "shared-bgp-secret".parse()?;
let params_field = Some(password.clone());

// `Debug` never prints it, so `AddPeerParams` can be logged.
assert_eq!(format!("{params_field:?}"), "Some(Md5Password(<redacted>))");

// Reading it back is explicit.
assert_eq!(password.expose_secret(), "shared-bgp-secret");

assert_eq!(Md5Password::new(""), Err(Md5PasswordError::Empty));
# Ok::<(), Md5PasswordError>(())
```

**Upgrading:** this field was an `Option<String>`. Replace
`Some("secret".to_owned())` with `Some("secret".parse()?)`.

**Serde:** with the `serde` feature, serializing `AddPeerParams` writes the
password **in clear text** so that saved parameters load again. Treat the
output as secret. Deserializing rejects an empty or over-long password without
quoting it.

**What redaction does not cover:** the password still travels to the daemon in
the gRPC request, so use an encrypted or local-only path to the management
API; and it is not zeroed from memory.

### Side effects of `remove_peer`

`remove_peer` is not a lightweight call. Understanding what the daemon does on removal
is important for operators running it in production.

**What the peer is told:** a NOTIFICATION Cease / Peer De-configured (RFC 4486 §4),
inside a Cease / Hard Reset when both speakers set the RFC 8538 "N" bit. The peer's
`shutdown_message` is not sent: RFC 9003 §2 allows a shutdown message only with
Administrative Shutdown or Administrative Reset. It is sent when the daemon stops.

**RIB changes — happen synchronously before `remove_peer` returns:**

1. **Adj-RIB-In cleared** — all routes learned from this peer are removed from the
   per-peer receive table.
2. **Loc-RIB updated** — best-path re-selection runs for every prefix the peer was
   contributing to. Prefixes where this peer held the winning path either fall back
   to another peer's route or disappear from the Loc-RIB entirely.
3. **Adj-RIB-Out cleared** — the outbound table for this peer is discarded (no
   session exists to send WITHDRAWs to).

**Propagation to other peers:**

4. **BGP UPDATEs sent to all remaining established peers** — for every prefix that
   changed best-path (or was withdrawn entirely), every other established peer
   receives a WITHDRAW or a new best-path announcement. A peer with 100k accepted
   routes triggers 100k outbound UPDATE decisions across all remaining sessions.
5. **MRAI applies** — outbound propagation goes through the normal Update-Send
   Process; eBGP MRAI suppression (30-second window) is respected.

**Kernel FIB (Linux only):**

6. **`RTPROT_BGP` routes updated** — kernel routes forwarded via the removed peer's
   next-hops are either replaced immediately (if another peer wins that prefix) or
   deleted. This affects live traffic forwarding with no grace period.

**Event loop contention:**

The full re-propagation loop runs inside `on_terminated`, which holds the daemon's
event loop for the duration. For a peer with a large route table this is a
multi-millisecond stall during which no other BGP events (including KEEPALIVE
processing for other sessions) are handled. This is a known architectural constraint
(#666).

---

## Testing with `DaemonClient`

Write your application code against `impl DaemonClient`. In tests, pass your own
implementation of the trait instead of connecting to a live daemon. The crate does not
export a mock: the [`DaemonClient` rustdoc](https://docs.rs/ironbgp-client/latest/ironbgp_client/trait.DaemonClient.html) has a complete stub
that implements every method, which you can copy and change.

The outline below is **pseudocode**: `FakeClient` stands for such a stub, and `..`
stands for the remaining `PeerState` fields. It is not compiled.

```rust,ignore
// Application code
async fn show_established_peers(client: &mut impl DaemonClient) -> Vec<String> {
    client.list_peers().await
        .unwrap_or_default()
        .into_iter()
        .filter(|p| p.session_state == SessionState::Established)
        .map(|p| p.address.to_string())
        .collect()
}

// Test — no daemon, no network
#[tokio::test]
async fn only_established_peers_are_shown() {
    let mut fake = FakeClient::default();
    fake.peers = vec![
        PeerState { address: "10.0.0.1".parse().unwrap(), session_state: SessionState::Established, .. },
        PeerState { address: "10.0.0.2".parse().unwrap(), session_state: SessionState::Idle, .. },
    ];
    let result = show_established_peers(&mut fake).await;
    assert_eq!(result, ["10.0.0.1"]);
}
```

---

## Error types

All methods return `Result<_, ClientError>`.

| Variant | When |
|---|---|
| `ClientError::Rpc(tonic::Status)` | The daemon returned a gRPC error (NOT_FOUND, INVALID_ARGUMENT, etc.) |
| `ClientError::Convert(ConvertError)` | A proto response could not be decoded into the Rust type |
| `ClientError::Unsupported(what)` | The daemon does not implement what was asked for, so nothing was sent |

`ConnectError` is returned only by `IronbgpClient::connect` and `connect_tls`:
an invalid endpoint URI, or certificates that cannot be read or used — not a
connection failure (the gRPC channel is lazy).

---

## Limits and requirements

- **Building needs `protoc`.** `build.rs` generates the gRPC code with
  `tonic-prost-build`, which runs the Protocol Buffers compiler (`protoc` ≥ 3 on
  `PATH`, or set `PROTOC`).
- **Construct the client inside a Tokio runtime.** `connect` and `connect_tls` do not
  open a connection (the channel is lazy), but they start a background task, and they
  panic if no Tokio runtime is running. `#[tokio::main]` or `Runtime::enter` is enough.
- **A dead connection** is noticed within 50 seconds while a call is open, which a watch
  stream always is: after 30 s without a word from the daemon the client sends an HTTP/2 PING, and
  if that is not answered for 20 s the call fails.
- **Message size.** The daemon takes requests up to 4 MiB encoded; a larger one fails
  with `OUT_OF_RANGE` before the method runs, so nothing is applied. The client accepts
  responses up to gRPC's default 4 MiB, and 8 MiB from the services that list routes (one
  originated route can list as slightly more than the 4 MiB request that made it). A
  response over the client's limit also fails with `OUT_OF_RANGE`, not
  `RESOURCE_EXHAUSTED`: only read-only listings can be that large, so it changes
  nothing. An origination that fails with `RESOURCE_EXHAUSTED` was refused at the daemon's
  `max_originated_routes_v4`/`_v6`, and none of it was applied, if
  `ClientError::origination_limit_exceeded()` says so. A call that fails with
  `ABORTED` was refused because too many of its kind were in progress, because its
  message stopped arriving, or, for `soft_reset`, because the session's command queue is
  full: nothing was applied, so send it again after a pause. Each
  stream event is a separate message.
- **Listings are whole or fail.** `list_routes` and `list_all_routes` are the same call: they
  read the table in pages of at most 5000 routes, which the daemon ends before 3 MiB, and
  return it only if every page arrived. A daemon from before #115 counts routes only; a page
  over the client's limit is then asked for again in smaller ones, and fails with
  `OUT_OF_RANGE` only if one route alone is over it. A daemon that names the same next page
  twice fails the listing with `ConvertError::RepeatedPageToken`. For originated routes,
  `OriginatedPages` gives a page at a time, so the table need not fit in memory.
- **Pages are not a snapshot.** `list_all_routes` reads each page from the table as it is
  then, ordered by address, IPv4 first: a route that changes during the listing may be missed or
  shown in its later state, and a daemon restart between pages is not detected.
  `originated_routes` does detect a restart (it compares `daemon_instance_id` across
  pages and starts again), but changes made while it reads may or may not be included.
- **Serde.** With the `serde` feature, every type in `types` except `ReplayOutcome`
  implements `Serialize` and `Deserialize`.

## Running tests

```bash
cargo test -p ironbgp-client
```

The README's Rust examples are compiled by `cargo test --doc -p ironbgp-client`.

---

## License

MIT
