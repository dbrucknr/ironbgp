## The client rejects responses that break the schema (#117)

`pathvector-client` used to accept watch events with a missing or extra
payload, any string as a prefix, an `UNSPECIFIED` ROA state as `NotFound` and
an unknown peer type as no peer type. Each is now a `ClientError::Convert`, as
is a `RouteResponse` whose `found` disagrees with its `route`, and a watch
stream ends after its first error.

Breaking changes to `pathvector-client`:

- `RouteEvent` and `PeerEvent` are enums whose variants carry their payloads.
  `RouteEventType` and `PeerEventType` are gone.
- `Route::prefix`, `OriginatedPrefix::prefix` and the withdrawn prefix are the
  checked `Prefix` type, which reads as a `str`.
- `ConvertError` has new variants and is now `#[non_exhaustive]`.

The daemon already sent what the schema describes. The `.proto` comments now
also say that `PeerEvent.peer` is present for `REMOVED`, when
`Route.peer_type` and `PeerState.session_state` are `UNSPECIFIED`, and that
`UNSPECIFIED` is never a ROA validation result.
