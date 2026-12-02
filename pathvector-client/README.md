# pathvector-client

Typed async Rust client for the `pathvectord` gRPC management API.

Use this crate to embed BGP operational data into your own Rust application — query
peers and routes, stream live changes, originate routes, or change policy at runtime,
all without shelling out to the `pathvector` CLI.

---

## What does this crate do?

`pathvectord` exposes three gRPC services (Peer, RIB, Policy, Origination, Watch). This
crate wraps those services in a typed, async Rust API so you never have to write Protobuf
or gRPC boilerplate. It also provides:

- **`DaemonClient` trait** — the abstract interface. Write code against the trait; inject
  a real client in production and a `MockDaemonClient` in tests.
- **`PathvectorClient`** — the concrete gRPC implementation.
- **`types` module** — decoded response types (`PeerState`, `Route`, `RouteEvent`, etc.)
  that are plain Rust structs with no Protobuf imports.

---

## Quick start

```rust,no_run
use pathvector_client::{DaemonClient, PathvectorClient};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut client = PathvectorClient::connect("http://127.0.0.1:50051")?;

    // List all BGP peers
    for peer in client.list_peers().await? {
        println!("{} — {:?}", peer.address, peer.session_state);
    }

    // Get all best routes
    for route in client.list_routes(None).await? {
        println!("{} via {}", route.prefix, route.next_hop);
    }

    Ok(())
}
```

### Mutual TLS

A daemon listening beyond loopback normally requires a client certificate (see
[Securing the management API](../pathvectord/README.md#securing-the-management-api)):

```rust,no_run
use pathvector_client::{ClientTls, PathvectorClient};

# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let runtime = tokio::runtime::Runtime::new()?;
# let _guard = runtime.enter();
let tls = ClientTls::from_files("ca.pem", "operator.pem", "operator.key")?;
let client = PathvectorClient::connect_tls("https://192.0.2.10:50051", &tls)?;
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

All methods are `async`. The trait is `Send + 'static` so implementations work across
thread and task boundaries.

```rust,no_run
use std::net::IpAddr;
use pathvector_client::{DaemonClient, types::{PeerState, Route, RouteEvent, PeerEvent}};
use pathvector_client::error::ClientError;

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
| `originate_route(params)` | Inject a route from the daemon into the Loc-RIB |
| `originate_routes(vec)` | Batch origination |
| `withdraw_originated_route(prefix)` | Withdraw a previously originated route |
| `withdraw_originated_routes(vec)` | Batch withdrawal |
| `list_originated_routes()` | All currently originated routes |
| `originated_routes()` | The same, plus `daemon_instance_id`; reads every page |
| `list_stored_policies()` | Saved policy changes and what is in force |
| `clear_stored_policy(peer, direction)` | Delete a saved change |
| `watch_routes(peer)` | Stream live RIB changes (snapshot + deltas) |
| `watch_peers()` | Stream live peer state changes |
| `add_peer(params)` | Add a peer at runtime without restarting the daemon |
| `remove_peer(addr)` | Remove a peer and withdraw all its routes from the Loc-RIB |

---

## Streaming with `watch_routes`

`watch_routes` returns a `BoxStream` of `RouteEvent` values. The stream opens with a
snapshot of the current RIB (`Current` events), then signals `EndInitial`, then streams
`Announced` and `Withdrawn` events as the RIB changes.

```rust,no_run
use futures::StreamExt;
use pathvector_client::{DaemonClient, PathvectorClient, types::RouteEventType};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut client = PathvectorClient::connect("http://127.0.0.1:50051")?;
    let mut stream = client.watch_routes(None).await?;

    while let Some(event) = stream.next().await {
        let event = event?;
        match event.event_type {
            RouteEventType::Current | RouteEventType::Announced => {
                if let Some(route) = event.route {
                    println!("+ {} via {}", route.prefix, route.next_hop);
                }
            }
            RouteEventType::Withdrawn => {
                println!("- {}", event.withdrawn_prefix.unwrap_or_default());
            }
            RouteEventType::EndInitial => {
                println!("--- initial snapshot complete ---");
            }
            _ => {}
        }
    }
    Ok(())
}
```

---

## Originating routes

```rust,no_run
use std::net::Ipv4Addr;
use pathvector_client::{
    DaemonClient, PathvectorClient,
    types::{NextHopRequirement, Origin, OriginateRouteParams},
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut client = PathvectorClient::connect("http://127.0.0.1:50051")?;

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

`originate_routes` returns an `OriginateRoutesOutcome` (the count and, per prefix, the same
list). With `NextHopRequirement::Exact` a refusal is an `FAILED_PRECONDITION` status naming the
peers. Before sending an exact request, or an `AddPeer` with a `Preserve` setting, the client asks
the daemon (`DaemonService.GetFeatures`) whether it implements it: an older daemon would ignore the
field and report success, so the client returns `ClientError::Unsupported` and sends nothing. `AddPeerParams::originated_next_hop_v4` / `_v6` (`OriginatedNextHop`) set what a peer is
sent for an originated route; `PeerState` reports them, and `Route::advertised_next_hops` and
`Route::next_hop_required` are filled by `originated_routes()`. See
[the daemon README](../pathvectord/README.md#services).

**Originated routes do not survive a daemon restart**, and a call that times out may or may not
have taken effect. Keep them right with a loop that compares `originated_routes()` with what you
want, as in
[reconciling originated routes](../pathvectord/PERSISTENCE.md#reconciling-originated-routes).
`daemon_instance_id` is different after every restart.

Policy changes (`set_import_default`, `set_export_default`) are saved by the daemon before they
succeed.

---

## Dynamic peer management

Add or remove peers at runtime without restarting the daemon. All other sessions
remain unaffected.

```rust,no_run
use std::net::{IpAddr, Ipv4Addr};
use pathvector_client::{
    DaemonClient, PathvectorClient,
    types::{AddPeerParams, OriginatedNextHop},
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut client = PathvectorClient::connect("http://127.0.0.1:50051")?;

    // Add an eBGP peer — sessions starts immediately
    client.add_peer(AddPeerParams {
        address:        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 3)),
        remote_as:      65003,
        port:           None,           // defaults to 179
        import_default: Some(true),     // accept all routes from this peer
        export_default: Some(true),     // advertise all best routes to this peer
        md5_password:   None,           // no TCP MD5 (see below)
        // Send this peer originated routes with the next hop they were given.
        originated_next_hop_v4: OriginatedNextHop::Preserve,
        originated_next_hop_v6: OriginatedNextHop::Rewrite,
    }).await?;

    println!("Peer added.");

    // Later: remove the peer — routes are withdrawn from the Loc-RIB first
    client.remove_peer(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 3))).await?;

    println!("Peer removed.");
    Ok(())
}
```

`add_peer` is idempotent — calling it for an existing peer is a no-op. `remove_peer`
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
use pathvector_client::types::{Md5Password, Md5PasswordError};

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
documented in TODO.md.

---

## Testing with `DaemonClient`

Write your application code against `impl DaemonClient`. In tests, inject a
`MockDaemonClient` from `pathvector/src/client_trait.rs` (or write your own) instead of
connecting to a live daemon.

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
    let mut mock = MockDaemonClient::new();
    mock.peers = vec![
        PeerState { address: "10.0.0.1".to_owned(), session_state: SessionState::Established, .. },
        PeerState { address: "10.0.0.2".to_owned(), session_state: SessionState::Idle, .. },
    ];
    let result = show_established_peers(&mut mock).await;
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

`ConnectError` is returned only by `PathvectorClient::connect` and `connect_tls`:
an invalid endpoint URI, or certificates that cannot be read or used — not a
connection failure (the gRPC channel is lazy).

---

## Running tests

```bash
cargo test -p pathvector-client
```

---

## License

MIT
