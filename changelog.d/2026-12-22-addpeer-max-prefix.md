## 2026-12-22 (ironbgpd, ironbgp-client, ironbgp: AddPeer sets the maximum-prefix limits — issue #170)

A peer added with `AddPeer` had no maximum-prefix limit and no way to get one: the
handler wrote `max_prefixes_v4`, `max_prefixes_v6` and `max_prefixes_restart` as unset
whatever the caller wanted. This also hit config-file peers: the documented way to clear
a prefix-limit hold-down by removing and re-adding the peer left it unlimited until the
next daemon restart.

- **`AddPeer`** carries `optional uint32 max_prefixes_v4 = 10`, `max_prefixes_v6 = 11`
  and `max_prefixes_restart = 12`, with the config keys' meaning and checks: one prefix
  over a family's limit closes the session with Cease / Maximum Number of Prefixes
  Reached (RFC 4271 §6.7, RFC 4486 §4); the restart wait starts it again after that many
  seconds, and unset or `0` keeps it down until `StartPeer`. A limit of `0`, or a restart
  wait with no limit, is accepted with the config file's warning in the log. A restart
  wait over 65535 is refused with `INVALID_ARGUMENT` and nothing is added. Requests that
  omit the fields are unchanged: no limit. How the limit acts is unchanged.
- **Nothing comes from the config file.** `AddPeer` for an address the file names gives
  the peer the request's limits, or none, until the daemon restarts and reads the file.
  The documentation of `max_prefixes_restart`, the operator guide and the limits chapter
  say so.
- **Saved with the peer** in `dynamic_peers.toml` (keys the format already had), so a
  dynamic peer keeps its limits across a restart.
- **`GetFeatures`** lists `FEATURE_PEER_MAX_PREFIXES = 7`. `ironbgp-client` sends a
  request that sets any of the three only to a daemon that lists it, and otherwise
  returns `ClientError::Unsupported` with nothing sent, since an older daemon would add
  the peer with no limit. `AddPeerParams` has the three fields (a breaking change,
  within the unreleased 0.3.0). `ironbgp peer add` has `--max-prefixes-v4`,
  `--max-prefixes-v6` and `--max-prefixes-restart`.

Tests: the handler passes each limit through on its own and refuses a restart wait past
16 bits with nothing sent (`grpc::tests`); `daemon::addpeer_max_prefix_tests` goes from
the RPC through the real command processor and event loop: a peer at its IPv4 or IPv6
limit keeps its session, the next prefix sends the Cease, the restart wait is scheduled
from the request, the limits are saved, and a peer added without limits is not limited
by the same UPDATEs. Writing the limits as unset again (the code before the fix) fails
all but that control; swapping the families or adding a default limit fails them too.
`ironbgp-client`'s feature-negotiation tests cover each setting.
