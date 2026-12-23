## 2026-12-23 (ironbgp-rpki: report unexpected PDUs, refuse the remaining wrong lengths — issue #229)

A cache that sent a well-formed PDU where it isn't allowed (a query, a Prefix before the
Cache Response, a stray Cache Reset) had its session dropped without being told why. It
now gets Error Report 0, "Corrupt Data", with the PDU: RFC 8210 §12 has no code for the
case, and 0 is the code for what no other code specifies. The validated prefixes stay in
use until their Expire Interval, and the next query asks for the full set instead of
repeating the one that drew the wrong answer.

Three inputs that were accepted are now refused: a Router Key shorter than its layout
(§5.10, code 0), a version 0 Router Key (RFC 6810 has no such type, code 5), and an Error
Report with bytes after its text (§5.11: the session is dropped and nothing is sent, also
for code 2, which otherwise keeps the session).

After an Error Report the client now reads and discards input until the cache closes, for
at most 1 s. It used to close with input unread, which resets the connection and can
destroy the report. The Retry Interval still counts from the failure.

Tests send raw bytes at each point of a session, for versions 0 and 1, and parse the reply
without the crate's codec. One checks that a cache which misbehaves on every connection is
retried once per Retry Interval and costs no data before Expire.
