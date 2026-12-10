## 2026-12-10 (pathvectord, pathvector-session: session lines on by default, logging conventions — issue #258)

The daemon now logs each session coming up and going down, and every NOTIFICATION sent or
received, with no `RUST_LOG` set. Before, its default (WARN, ADR-078) logged neither a
session established nor one ended by the peer's Cease, and an OPEN refused before
Established (Bad Peer AS, an unsupported capability) left no line above DEBUG.

- `session established` (INFO) and `session down` (WARN, or INFO when the daemon was asked
  to stop the session) on the target `pathvectord::session`, with `peer`, `peer_as`,
  `reason`, the NOTIFICATION's `error_code`, `error_subcode` and its names
  (`notification=Cease/Administrative Shutdown`, from RFC 4271 §4.5, RFC 4486 §3 and the
  IANA registries), and what became of the peer's routes. `session down` replaces the two
  `session terminated` lines.
- `NOTIFICATION received` (WARN) and `NOTIFICATION sent` (WARN, INFO for an administrative
  Cease), in every session state, and on a collision candidate's connection
  (`connection="collision_candidate"`).
- Every line from a session's task is in a span `session{peer, peer_as}`.
- The default filter is `warn,pathvectord::session=info`. `RUST_LOG` still replaces it.
- No INFO line is written per route, per UPDATE or per management call: the per-UPDATE
  summary and the origination calls' lines are DEBUG, so `RUST_LOG=info` is safe at any
  table size.

Conventions (levels, field names, filter recipes) are in the book's new Logging page and
ADR-079. Tests capture the log and check each line's level and fields, the span, every
NOTIFICATION name against the registries, and the filter; each has a negative control.
