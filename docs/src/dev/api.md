# The management API

> **You'll need to know:** [controller](../glossary.md#controller),
> [origination](../glossary.md#origination), [Loc-RIB](../glossary.md#loc-rib);
> a running daemon ([Starting the daemon](daemon.md)).

**In short.** Everything you can do to a running ironbgpd goes through one
gRPC API, defined in
[`proto/ironbgp/v1/management.proto`](https://github.com/dbrucknr/ironbgp/blob/main/proto/ironbgp/v1/management.proto).
The `ironbgp` CLI, the TUI dashboard and the Rust client
(`ironbgp-client`) all use it; so does a controller. The
[API reference](../gen/api.md) is generated from that file each time the book
is built, so it always matches.

| Service | For |
|---|---|
| `PeerService` | listing, adding, removing and resetting peers; the replay hold |
| `RibService` | reading the Loc-RIB: best route, all routes, candidates, a live stream |
| `PolicyService` | changing a peer's import or export default at run time |
| `OriginationService` | originating and withdrawing routes, singly or in batches |
| `RpkiService` | RTR session status and ROA validation |
| `DaemonService` | which optional features this daemon has |

## Security first

By default the API listens on `127.0.0.1:50051` without authentication: any
local process can change routing. For anything else use mutual TLS, which also
gives read-only and read-write client roles:
[Securing the management API](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#securing-the-management-api).

## Worked example: block one address and undo it

The CLI and `grpcurl` forms of the same steps. From a checkout, `ironbgp`
is `cargo run -q -p ironbgp --`. `grpcurl` needs the schema, because
reflection is off:

```sh
ironbgp_grpc() { grpcurl -plaintext -import-path proto -proto ironbgp/v1/management.proto "$@"; }
```

**1. Originate the route.** `198.51.100.7/32`, next hop `192.0.2.254`, tagged
with community `64496:666`.

```sh
ironbgp route originate 198.51.100.7/32 --next-hop 192.0.2.254 --community 64496:666
```

```sh
ironbgp_grpc -d '{"prefix": "198.51.100.7/32", "next_hop": "192.0.2.254", "communities": [4226810522]}' \
  127.0.0.1:50051 ironbgp.v1.OriginationService/OriginateRoute
```

On the wire a standard community is one 32-bit number: the high 16 bits are the
first half, so `64496:666` is 64496 × 65536 + 666 = 4226810522
([OriginateRouteRequest](../gen/api.md#originaterouterequest)). The response
says the route is `EPHEMERAL` (lost at a restart) and, per established peer,
which next hop that peer is sent. Towards an eBGP peer that is by default the
session's own address, not `192.0.2.254`
([ADR-018](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-018--originated-routes-ebgp-next-hop-rewriting-stays-the-default-preservation-is-explicit));
add `--exact-next-hop` (`"next_hop_requirement": "NEXT_HOP_REQUIREMENT_EXACT"`)
to fail instead of sending anything else.

**2. Check it is the best route.**

```sh
ironbgp route best 198.51.100.7/32
```

```sh
ironbgp_grpc -d '{"prefix": "198.51.100.7/32"}' 127.0.0.1:50051 ironbgp.v1.RibService/GetBestRoute
```

Originated routes show the peer `local`. A learned route for the same prefix
can win best-path selection instead; `route candidates` shows both.

**3. Watch changes as they happen** (in another terminal):

```sh
ironbgp watch routes
```

```sh
ironbgp_grpc 127.0.0.1:50051 ironbgp.v1.RibService/WatchRoutes
```

The stream sends the current table, an `END_INITIAL` marker, then each change. Its
first event carries the `daemon_instance_id` (the CLI prints it on standard error):
another ID after a reconnect means that the daemon restarted and lost its originated
routes.
A slow reader is not cut off: it gets each changed prefix (`WatchRoutes`) or peer
(`WatchPeers`) as it is when it reads.

**4. Withdraw it.**

```sh
ironbgp route withdraw 198.51.100.7/32
```

```sh
ironbgp_grpc -d '{"prefix": "198.51.100.7/32"}' \
  127.0.0.1:50051 ironbgp.v1.OriginationService/WithdrawOriginatedRoute
```

Withdrawing a prefix that was not originated does nothing and is not an error.

**At scale**, a controller uses the batch calls `OriginateRoutes` and
`WithdrawOriginatedRoutes` (a batch is refused all or nothing; once accepted it
is applied a few thousand entries at a time, so a block sent meanwhile is not
held up, and an answered batch is applied whole; a cancelled one may be
partly applied) and reads back with the
paged `ListOriginatedRoutes`. A request may be up to 4 MiB encoded; a larger
one is refused with `OUT_OF_RANGE` and nothing is applied. `OriginateRoutes`
answers with the count only, whatever the batch or the number of peers.

**When it cannot wait**, `OriginateUrgentRoutes` and `WithdrawUrgentRoutes` take
the same requests, of at most 1,024 entries. Each peer is sent these changes
ahead of what else it is owed: 3 UPDATEs of them to 1 of the rest.
[The operator guide](../operator-guide.md#the-grpc-api-for-a-controller) says
what to keep to.

```sh
ironbgp_grpc -d '{"routes": [{"prefix": "198.51.100.7/32", "next_hop": "192.0.2.1"}]}' \
  127.0.0.1:50051 ironbgp.v1.OriginationService/OriginateUrgentRoutes
```

**The limit** on originated routes (`max_originated_routes_v4`/`_v6`), how many are
originated and how many places requests in progress hold, for each family:

```sh
ironbgp route limits
```

```sh
ironbgp_grpc 127.0.0.1:50051 ironbgp.v1.OriginationService/GetOriginationLimits
```

A family without `max_routes` in the answer has no limit (`none` in the CLI). An
origination refused for a limit has the status `RESOURCE_EXHAUSTED` and carries the
same numbers in the detail
[OriginationLimitExceeded](../gen/api.md#originationlimitexceeded), so a controller
need not ask again, nor read the message
([ADR-099](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md)).

**Per peer**, `GetExportStatus` reads back what one peer is to hold for up to
1,024 prefixes, and how far the daemon has got with each (ADR-066):

```sh
grpcurl -plaintext -d '{"peer_address":"192.0.2.10","prefixes":["203.0.113.7/32"]}' \
  127.0.0.1:50051 ironbgp.v1.OriginationService/GetExportStatus
```

Each status has two separate parts. *Eligibility* says whether the peer is to
hold the route now, and if not, why: an export policy, an exact next hop the
peer would not be sent, no selected route (an originated route whose next hop
does not resolve is not selected), and so on. *Delivery* says where it is:
`PENDING` (the peer has no session), `QUEUED` (held by MRAI, or waiting for
room in the session, with whether it will be announced or withdrawn), `SENT`,
or `NOT_ADVERTISED`. `SENT` means handed to the session's outgoing queue. BGP
has no acknowledgement of an UPDATE, so whether the router received or
installed the route is checked at the router. The answer's `scope` names the
session and configuration it describes; pass its generations back as
`expect_session_generation` and `expect_config_generation` to have a later
call fail, rather than describe a session that has since reset. After a daemon restart it replays its routes;
see [Reconciling originated routes](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md#reconciling-originated-routes).

## More

- Every CLI command: [Running the daemon and CLI](../commands/daemon-cli.md#ironbgp-cli).
- More `grpcurl` examples and per-field notes:
  [gRPC management API](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#grpc-management-api).
- From Rust: [ironbgp-client](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-client/README.md).
