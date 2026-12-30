# Changelog for `ironbgp-client`

This file covers the published crate only. The repository's `CHANGELOG.md`
records every change to the daemon and its tools.

## 0.3.0 (unreleased)

### Breaking changes

- **`AddPeerParams` has a new public field, `advertisement_interval:
  Option<u16>`** (issue #512, ADR-091). A struct literal must add it;
  `advertisement_interval: None` keeps the daemon's default (none toward any
  peer from ironbgpd's ADR-091; a fixed 30 s toward eBGP before it). With `serde`, the field defaults to `None` when absent.
- **`AddPeerParams` has three more public fields, `max_prefixes_v4: Option<u32>`,
  `max_prefixes_v6: Option<u32>` and `max_prefixes_restart: Option<u16>`** (issue #170). A
  struct literal must add them; `None` for all three adds the peer with no prefix limit, as
  before. With `serde`, each defaults to `None` when absent.
- **`AddPeerParams` has every other peer setting of the config file but `is_rr_client`**
  (issue #170, ADR-117): `hold_time`, `connect_retry_time`, `stale_route_time`, `role`,
  `confederation_member`, `blackhole_authorized_prefixes`, `ebgp_multihop`, `ttl_security_hops`,
  `import_default_v6`, `next_hop_self`, `shutdown_message`, `idle_hold_time`,
  `max_idle_hold_time` and `automatic_retry_limit`. End a struct literal with
  `..AddPeerParams::new(address, remote_as)`, which gives each its default.
- **`AddPeerParams` and `PeerState` have a new public field, `send_rate_limit: Option<u32>`**
  (issue #789, ADR-123). A struct literal must add it; `None` is no limit. With `serde`, it
  defaults to `None` when absent.
- **`add_peer` returns `AddPeerOutcome`**, not `()`: its `warnings` are what `ironbgpd check`
  would warn about in the peer. Implementations of `DaemonClient` must return one.

- **`DaemonClient` has two new required methods**, `origination_limits` (issue #656) and
  `expect_daemon_instance` (issue #644). Every implementation of the trait, including test fakes,
  must add them.
- **The first event of a watch stream is now `RouteEvent::Instance` or `PeerEvent::Instance`**
  (issue #644), from a daemon recent enough to name its process. The enums were already
  non-exhaustive.
- **A call on a dead connection fails within 50 seconds**, where a watch stream could stay
  silent for good: the client sends HTTP/2 PINGs while a call is open.

### Added

- `expect_daemon_instance()`: originations and withdrawals from then on are for one daemon process
  only, and one that has restarted refuses them. `ClientError::Unsupported` from a daemon that does
  not report `FEATURE_EXPECT_DAEMON_INSTANCE`.
- `ClientError::wrong_daemon_instance()`: whether a call was refused because the daemon
  restarted, and the process that runs now. Also for `complete_replay()`.
- `origination_limits()`: each family's limit on originated routes, the routes originated and the
  places held by requests in progress, as of one instant, with the `daemon_instance_id`
  (`OriginationLimits`, `OriginationLimit`). `ClientError::Unsupported` from a daemon that does
  not report `FEATURE_ORIGINATION_LIMITS`.
- `ClientError::origination_limit_exceeded()`: whether an origination was refused for such a limit,
  and the numbers it was judged by (`OriginationLimitExceeded`, `ExceededOriginationLimit`).
- `AddPeerParams::advertisement_interval`: the peer's
  MinRouteAdvertisementInterval in seconds (RFC 4271 §9.2.1.1), 0 to 600.
  `add_peer` sends it only to a daemon that reports the feature
  (`FEATURE_PEER_ADVERTISEMENT_INTERVAL` in `GetFeatures`), and otherwise
  returns `ClientError::Unsupported` with nothing sent.
- `AddPeerParams::max_prefixes_v4` / `_v6` / `_restart`: the peer's maximum-prefix limits per
  family, and the wait before its session starts again after one closes it (RFC 4486 §4), as the
  daemon's config keys of the same names. `add_peer` sends them only to a daemon that reports
  `FEATURE_PEER_MAX_PREFIXES`, and otherwise returns `ClientError::Unsupported` with nothing
  sent: an older daemon would add the peer with no limit.
- `AddPeerParams::send_rate_limit`: the most prefixes a second the peer is sent in bulk.
  `add_peer` sends it only to a daemon that reports `FEATURE_PEER_SEND_RATE_LIMIT`, and otherwise
  returns `ClientError::Unsupported` with nothing sent. `PeerState::send_rate_limit` is the
  peer's limit, if it has one.
- `AddPeerParams::new(address, remote_as)`, `BgpRole` and `AddPeerOutcome`. The settings added with
  them are sent only to a daemon that reports `FEATURE_PEER_SETTINGS`.

### Upgrading from 0.2

End every `AddPeerParams` literal with `..AddPeerParams::new(address, remote_as)`, and add
`origination_limits` and `expect_daemon_instance` to every implementation of `DaemonClient`. Code that expects the first
event of a watch stream to be `Current` or `EndInitial` must let `Instance` pass.

## 0.2.0

Breaking release. The checked breaking changes are those `cargo semver-checks`
reports against 0.1.0, plus the type and behavior changes below it does not
detect.

### Breaking changes

- **The crate and its client type carry the project's name** (ADR-081): depend
  on `ironbgp-client`, import `ironbgp_client`, and use `IronbgpClient`.
- **`DaemonClient` has new required methods**: `originated_routes`,
  `originated_routes_page`, `complete_replay` (ADR-062), `get_export_status`
  (ADR-066), `list_stored_policies`, `clear_stored_policy`, `start_peer`,
  `get_rpki_status` and `validate_roa`. Every implementation of the trait,
  including test fakes, must add them.
- **Origination results.** `originate_route` returns the
  `Vec<AdvertisedNextHop>` the daemon reports, not `()`. `originate_routes`
  returns `OriginateRoutesOutcome { count }`, not `u32`: the response is a
  count only, so an accepted batch is always answered (ADR-061). Read what each
  peer has with `originated_routes()` (`Route::advertised_next_hops`).
- **Watch events are enums.** `RouteEvent` is `Current(Route)`,
  `Announced(Route)`, `Withdrawn(Prefix)` or `EndInitial`; `PeerEvent` is
  `Current(PeerState)`, `Changed(PeerState)`, `Removed(PeerState)` or
  `EndInitial`. `RouteEventType` and `PeerEventType` are gone. A watch stream
  now ends after its first error.
- **`Route::prefix` is a `Prefix`**, not a `String`. A `Prefix` is checked
  CIDR text and reads as a `str`.
- **A `Prefix` has one spelling per destination** (DECISIONS.md ADR-070).
  Parsing clears the bits past the length (RFC 4271 §4.3: "the value of the
  trailing bits is irrelevant") and writes an IPv6 address as RFC 5952 §4
  recommends. `"10.0.0.1/8"` parses to `"10.0.0.0/8"`, and `"2001:DB8::/32"`
  to `"2001:db8::/32"`. Equality, hashing and ordering compare that canonical
  text; comparing a `Prefix` with a string parses the string. Ordering is by
  text, not numeric.
- **`Prefix::address()` is deprecated** in favour of `Prefix::network()`. Both
  return the network address with the host bits cleared.
- **New public fields** on structs built with literals:
  `PeerState::{configured_role, negotiated_role, originated_next_hop_v4,
  originated_next_hop_v6}`, `Route::{advertised_next_hops, next_hop_required}`,
  `OriginateRouteParams::next_hop_requirement` and
  `AddPeerParams::{originated_next_hop_v4, originated_next_hop_v6}`.
- **`AddPeerParams::md5_password` is `Option<Md5Password>`**, not
  `Option<String>`. `Md5Password` checks the length (1 to 80 bytes) when it is
  built and never prints the secret in `Debug`. It comes from the new
  `ironbgp-credentials` crate and is re-exported from `types`.
- **Error enums.** `ConnectError::Tls` and `ClientError::Unsupported` are new
  variants. `ConvertError` is `#[non_exhaustive]` and has new variants:
  `InvalidPrefix`, `MissingField`, `UnexpectedField` and `RoutePeerMismatch`.
  The client now rejects responses that break the schema's rules.
- **Serde.** With the `serde` feature, the changed types serialize in their
  new shapes. The feature also enables `ironbgp-credentials/serde`.

### Added

- `IronbgpClient::connect_tls` and `ClientTls`, for a daemon that requires
  mutual TLS.
- `OriginatedPages`, which reads the originated routes one page at a time from
  one daemon process, with at most a page of routes in memory, through any
  `DaemonClient`. `originated_routes()` and `list_originated_routes()` remain
  and still return every route.
- `DaemonClient::get_export_status` (previously only an inherent method of
  `IronbgpClient`), so a fake can answer it.
- `Prefix::network()`, and the `Prefix`, `InvalidPrefix`, `DaemonInstanceId`,
  `OriginatedRoutes`, `OriginatedRoutesPage`, `ReplayOutcome`, export readback,
  RPKI and stored-policy types.
- The `test-util` feature: throwaway certificates (`test_pki`) and a test
  server (`test_server`) for testing code that uses mutual TLS. Not for
  production use.

### Upgrading from 0.1

1. Change the dependency to `ironbgp-client = "0.2"`.
2. In each `DaemonClient` implementation, add the new methods. A fake can
   return `Err(ClientError::Unsupported("…"))` from those it does not need.
3. Replace `originate_routes(…).await?` used as a `u32` with `.count`, and
   handle (or ignore) the `Vec<AdvertisedNextHop>` from `originate_route`.
4. Rewrite watch handling as a `match` on the `RouteEvent` and `PeerEvent`
   variants instead of `event_type` and the optional payload fields.
5. Where code compared `route.prefix` with a `String`, compare with the
   `Prefix` or a `&str` (both compare by value), or use `route.prefix.as_str()`.
   Do not rely on a prefix keeping its host bits or its IPv6 spelling.
6. Replace `prefix.address()` with `prefix.network()`.
7. Fill the new fields in struct literals. The next-hop settings and
   `next_hop_requirement` take `Default::default()`. The new `Route` and
   `PeerState` fields matter only where you build those, usually test data.
8. Build `md5_password` with `Some("secret".parse()?)` or
   `Md5Password::new(…)`.
9. Add a wildcard arm to any `match` on `ConvertError`, and arms for
   `ConnectError::Tls` and `ClientError::Unsupported`.

## 0.1.0

First release.
