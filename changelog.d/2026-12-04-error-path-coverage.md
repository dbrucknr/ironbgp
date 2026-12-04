## 2026-12-04 (tests: error paths in the session, management API, UPDATE handling, BMP decoder and CLI)

No behaviour changes; these tests check failure handling the earlier suite
never reached. Each states the RFC clause or contract its expectation comes
from, and a deliberate break of the code under test makes it fail.

**pathvector-session.** A collision candidate that sends a NOTIFICATION or
closes before its OPEN, sends something other than an OPEN (FSM Error, RFC
6608 §4), or sends a bad marker (RFC 4271 §6.1) is closed while the existing
connection stays up. A further connection while one is staged is closed
silently. A failed ROUTE-REFRESH or UPDATE write ends the session uncleanly.
Teardown closes a staged Graceful Restart candidate without a NOTIFICATION.
Two MP_UNREACH_NLRI attributes in one UPDATE, sent over TCP to an
Established session, get a Malformed Attribute List NOTIFICATION and end the
session (RFC 7606 §3(g)).
For the TCP MD5 listener: refusal messages, a best-effort deferred key the
host cannot enforce, and a queued connection from an unchanged peer kept
across a socket replacement.

**pathvectord.** For the management API: AddPeer refuses a port above 65535
and passes an explicit REJECT default through. AddPeer, RemovePeer and
CompleteReplay fail instead of answering OK when the daemon's command channel
has closed or the reply is dropped. SoftReset is refused when there is no
session task, and fails when the session is not taking commands. StartPeer is
refused for a peer being removed, and a busy session leaves a hold-down in
place. A policy change that cannot be saved fails and is not applied. An
EXACT IPv6 origination whose next hop is the peer's own address, with no
local IPv6 address to send instead, is refused (RFC 4271 §5.1.3, ADR-018).

For UPDATE handling: an MP_UNREACH_NLRI for IPv4 multicast leaves the IPv4
unicast route (RFC 4760 §4). An AS_CONFED segment from an external peer
withdraws its IPv6 route (RFC 5065 §5, RFC 7606 §3(e)).

**pathvector-bmp.** A Peer Up whose OPENs are not OPENs, cannot be read, or
have a BGP length under 19 is refused, and so is a Route Monitoring message
with no UPDATE. A Peer Down with unreadable reason-6 TLVs or an unassigned
reason is still a Peer Down. A gauge of the wrong width is not read.
Undefined mirroring codes are kept as sent.

**pathvector-client and the CLI.** `DaemonClient::originated_routes` reads
every page of one daemon process. `pv route originate --exact-next-hop` asks
for `NEXT_HOP_REQUIREMENT_EXACT`.
