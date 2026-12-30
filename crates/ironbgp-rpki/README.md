# ironbgp-rpki

RPKI Route Origin Validation (ROV) support for the ironbgp ecosystem: an RTR
(RPKI-to-Router Protocol) client that connects to an external RPKI validator and
maintains a live ROA validity cache.

---

## The problem this solves, in plain English

BGP — the protocol that decides how traffic finds its way across the internet — runs
almost entirely on trust. When a network announces "I originate 192.0.2.0/24," every
other network on the internet mostly just believes it. There's no built-in mechanism in
BGP itself to check whether that announcement is legitimate.

This is exploitable. If someone else — by mistake or on purpose — announces a prefix
they don't actually own, some fraction of the internet's traffic for that prefix can
get misdirected to them instead of the real owner. This is called a **BGP hijack**, and
it happens regularly: sometimes as a simple typo in a router config, sometimes as a
deliberate attack (traffic interception, denial of service, spam origination). A famous
example: in 2008, a Pakistani ISP trying to block YouTube domestically accidentally
leaked that block globally, taking YouTube offline worldwide for about two hours.

**RPKI (Resource Public Key Infrastructure)** is the internet's answer to this. The
legitimate owner of a prefix (e.g., an ISP or company) can publish a cryptographically
signed statement called a **ROA (Route Origin Authorization)**:

> "AS 65001 is authorized to originate 192.0.2.0/24, for prefixes up to /24."

**Route Origin Validation (ROV)** is the process of checking every route a router
receives against the full set of published ROAs, and classifying it:

| Verdict | Meaning |
|---|---|
| **Valid** | A ROA authorizes this exact origin AS for this prefix (or the ROA covers a broader range up to its stated max length). This is the route working as intended. |
| **Invalid** | A ROA exists covering this prefix, but it names a *different* origin AS, or the announced prefix is more specific than the ROA allows. This is almost certainly a hijack or a misconfiguration — most operators are configured to reject these outright. |
| **NotFound** | No ROA exists for this prefix at all. RPKI adoption isn't universal yet, so this is still the majority case for the internet-wide routing table — it means "unverifiable," not "bad." Most operators accept these by default. |

Once a router knows a route is `Invalid`, it can simply refuse to use it or propagate
it — closing off a large class of real-world routing incidents.

## Why this crate doesn't do RPKI cryptography itself

Actually validating ROAs requires fetching certificate chains from RPKI repositories
(over rsync or RRDP) and verifying X.509 signatures — a large, security-sensitive scope
with its own complexities (revocation, chain-of-trust validation, handling
misconfigured or slow-to-respond repositories). Every serious BGP implementation
delegates this to a separate, purpose-built program called an **RPKI validator** —
examples include [Routinator](https://github.com/NLnetLabs/routinator) (NLnet Labs),
`rpki-client` (OpenBSD), OctoRPKI (Cloudflare), and Cloudflare's `gortr`. The validator
does the heavy lifting continuously in the background and exposes its results over a
lightweight protocol.

That protocol is **RTR (RPKI-to-Router Protocol)** — the subject of this crate.
`ironbgp-rpki` implements the RTR client side: it connects to a validator over TCP
(RFC 8210, with automatic fallback to the older RFC 6810), stays connected, and keeps
an in-memory cache of every published ROA up to date in real time. Any part of
ironbgp (or your own code, if you use this crate standalone) can then ask "is this
`(prefix, origin AS)` combination `Valid`, `Invalid`, or `NotFound`?" without touching
the network — the answer comes straight out of the local cache. This mirrors exactly
how BIRD, FRR, and GoBGP handle RPKI: the validator does the cryptography, the router
just needs a fast, current cache.

---

## Quick start — using the crate directly

```toml
[dependencies]
ironbgp-rpki = "0.1"
tokio = { version = "1", features = ["full"] }
```

```rust
use std::net::Ipv4Addr;
use ironbgp_rpki::{RtrClient, RtrConfig, RoaValidity};

#[tokio::main]
async fn main() {
    // Connects to a validator listening on 127.0.0.1:3323 (Routinator's
    // default RTR port — see "Try it against a real validator" below).
    // spawn() returns immediately; the actual TCP session and sync run in
    // a background task, so this never blocks your program's startup.
    let (rpki, _join) = RtrClient::spawn(RtrConfig {
        host: "127.0.0.1".to_string(),
        port: 3323,
        ..Default::default()
    });

    // Give the background task a moment to connect and complete its first
    // sync. In real code you'd check `rpki.status().connected` instead of
    // sleeping — see ironbgpd's daemon wiring for the pattern.
    tokio::time::sleep(std::time::Duration::from_secs(5)).await;

    let prefix: Ipv4Addr = "1.0.0.0".parse().unwrap();
    match rpki.validate_v4(prefix, 24, 13335) {
        RoaValidity::Valid => println!("origin AS13335 is authorized for 1.0.0.0/24"),
        RoaValidity::Invalid => println!("this route is invalid — likely a hijack"),
        RoaValidity::NotFound => println!("no ROA published for this prefix"),
    }
}
```

This exact code (plus a couple more example queries) lives in the crate as a runnable
example:

```bash
cargo run -p ironbgp-rpki --example validate_prefix
```

## Try it against a real validator

Everything above works against a real, live RPKI dataset — not synthetic test data.
Here's how to see it for yourself using [Routinator](https://github.com/NLnetLabs/routinator),
NLnet Labs' open-source RPKI validator, via Docker.

**1. Start Routinator.** It ships as a ready-to-run container that fetches and
validates the full RPKI dataset from all five Regional Internet Registries (ARIN,
RIPE, APNIC, LACNIC, AFRINIC):

```bash
docker run -d --name routinator -p 3323:3323 -p 8323:8323 nlnetlabs/routinator:latest
```

`3323` is the RTR port (what this crate connects to). `8323` is a separate HTTP port
Routinator uses for its own status page and metrics — useful for watching progress in
the next step, but not something `ironbgp-rpki` talks to.

**2. Wait for the first sync to complete.** On a fresh container this typically takes
a few minutes — Routinator has to download and cryptographically verify certificate
chains from all five registries. Poll its status page until it reports real numbers
instead of "ongoing":

```bash
curl -s http://localhost:8323/status
```

```text
version: routinator/0.15.2
serial: 0
...
valid-roas: 377985
valid-roas-per-tal: afrinic=11791 apnic=48108 arin=223467 lacnic=34017 ripe=60602
vrps: 978014
```

**3. Run the quick-start example above** (or `ironbgpd` — see its README for the
full daemon walkthrough). Once connected, `ironbgp-rpki` will report a `roa_count`
close to Routinator's `vrps` figure (a small difference is expected and harmless — see
"Why `roa_count` doesn't exactly match Routinator's `vrps`" below).

**4. Verify against a real, well-known ROA.** `1.0.0.0/24`, originated by `AS13335`
(Cloudflare — this is part of the range behind their `1.1.1.1` public DNS resolver), is
a stable, real-world example you can check against at any time:

```rust
// Real ROA — should print "Valid":
rpki.validate_v4("1.0.0.0".parse().unwrap(), 24, 13335);

// Same prefix, wrong origin AS — should print "Invalid":
rpki.validate_v4("1.0.0.0".parse().unwrap(), 24, 99999);

// RFC 5737 TEST-NET-1 — deliberately unallocated, no ROA exists —
// should print "NotFound":
rpki.validate_v4("192.0.2.0".parse().unwrap(), 24, 65001);
```

**5. Clean up:**

```bash
docker stop routinator && docker rm routinator
```

### Why `roa_count` doesn't exactly match Routinator's `vrps`

Don't expect an exact match. `roa_count` counts the distinct
`{prefix, prefix length, max length, origin AS}` records the validator has served.
Routinator's `vrps` figure is counted before it removes duplicates (the same VRP
published by two ROAs) and filtered entries, so it is somewhat larger; its
`final-vrps` figure is counted after them (read from `src/http/status.rs` and
`src/payload/validation.rs`, 2026-12-04). The two are also snapshots taken at slightly
different times.

---

## Status

**RTR client, ROA cache, and policy-layer filtering: implemented and hardened.**
`ironbgpd` rejects `Invalid` routes by default (`Valid`/`NotFound` are accepted) via
a `RoaValidityCondition` in [`ironbgp-policy`](../ironbgp-policy) wired into every
peer's import policy — see [RFC.md](RFC.md) for the detailed requirement-by-requirement
status.

**Phase 1** shipped RTR session management, the ROA validity cache, and a read-only way
to inspect it (`ironbgp rpki status`/`validate`), deliberately without touching route
acceptance. **Phase 2** added the policy integration: `ironbgpd`'s
`[daemon.rpki].reject_invalid` (required: RFC 8481 §5) controls whether `Invalid` routes are
actually rejected, or whether RPKI runs in monitoring-only mode. See
`crates/ironbgpd/README.md`'s "Local RPKI interop with Routinator" section for a full
walkthrough, including how to verify a hijacked/misoriginated route actually gets
rejected.

---

## How the cache works

Internally, `ironbgp-rpki` uses [`routemap`](https://crates.io/crates/routemap) (a
treebitmap-based longest-prefix-match table) as the storage engine, composed to answer
RFC 6811 §2's "any covering ROA" semantics — not just the single longest match a routing
table would care about. See `src/table.rs` for the algorithm.

---

## Session behaviour: consistency, expiry, and what validation returns

**What a reader of the cache can rely on.** Records learned during a transfer are
*staged* — a private snapshot for a full (Reset Query) load, a change list for an
incremental (Serial Query) one — and become visible only when a validated End of Data
arrives. At that moment the VRPs, the resume serial, `status()` and the `subscribe()`
notification change *together*. A transfer that fails (connection loss, malformed PDU,
protocol violation) leaves the previous generation and its notifications untouched. The
reconnect normally resumes from that generation's serial; the table below lists the
failures after which it asks for everything instead. See `src/cache.rs`.
Cost, measured on an M2 Max: staging a 500 000-VRP load takes 51 ms and installing it is a
pointer swap under the table locks (≈ 0.3 µs; the replaced 500 000-VRP tables are freed afterwards, outside the locks, in ≈ 20 ms); applying a 20 000-record delta holds the
locks for ≈ 1.9 ms. The price is memory — old and new tables coexist during a full load.

**What the client does about a protocol violation** (all decided in the pure
`src/protocol.rs`, tested without sockets):

| Situation | Reaction |
|---|---|
| Cache Reset in reply to a Serial Query (RFC 8210 §8.3) | forget the serial, send a Reset Query on the same connection; keep serving the old VRPs until the replacement load completes |
| Session ID differs from the remembered / Cache Response session (§5.1) | Error Report 0 "Corrupt Data", **flush every VRP**, notify subscribers, reconnect with a Reset Query |
| Announcement identical to a record already held (§5.6, "SHOULD"; §12 code 7) | Error Report 7 "Duplicate Announcement Received" carrying the PDU, drop the session; nothing of that transfer is published, the completed generation is kept, and the next query is a Reset Query |
| Withdrawal of a record that is not held (§12 code 6) | Error Report 6 "Withdrawal of Unknown Record", otherwise as above |
| Withdrawal, in a Reset Query response, of a record that response announced (§5.5: announcements only) | Error Report 0 "Corrupt Data", otherwise as above |
| PDU at a protocol version other than the negotiated one (§7) | Error Report 8 "Unexpected Protocol Version", drop the session; data and serial are left alone |
| v0 answer to a v1 resume (§5.1: separate sessions) | no continuation; reconnect at once and resynchronise from scratch at v0 |
| Serial Notify during version negotiation | ignored, whatever its version (§7) |
| Prefix PDU with Prefix Length or Max Length past the family, or Max Length below Prefix Length (§§5.1, 5.6, 5.7) | Error Report 0 "Corrupt Data" carrying the PDU, drop the session; nothing of that transfer is published, the completed generation is kept, and the next query is a Reset Query |
| Wrong Length: under 8 bytes, over 64 KiB, or wrong for the PDU type | Error Report 0 "Corrupt Data", drop the session; VRPs kept, next query is a Reset Query |
| Unknown PDU type (§12) | Error Report 5 "Unsupported PDU Type", drop the session; VRPs kept, next query is a Reset Query |
| Unrecognized protocol version during version negotiation (§7) | Error Report 4 "Unsupported Protocol Version", drop the session; data and serial are left alone |
| Unrecognized protocol version after negotiation, or a malformed PDU of the other version (§7) | Error Report 8, drop the session; data and serial are left alone |
| Serial Notify of an unrecognized version during negotiation (§7) | ignored, the session continues |
| Known PDU type where it is not allowed: a query from the cache, a payload PDU outside an answer, a stray Cache Reset or Cache Response (§12 names no code for it) | Error Report 0 "Corrupt Data" carrying the PDU, drop the session; VRPs kept, next query is a Reset Query |
| Router Key in a version 0 session (RFC 6810 has no such type) | as an unknown PDU type |
| Any broken Error Report (bad lengths, bytes after its text, bad UTF-8, unknown version) | **no** Error Report (§5.11), drop the session; data and serial are left alone |
| An answer that would stage more than `max_answer_records` records (default 2 000 000) before its End of Data | Error Report 1 "Internal Error" with no PDU copied (§12, §5.11), drop the session; nothing of that answer is published, the completed data and serial are left alone and still expire when their own End of Data said, and the next query resumes from that serial |

**Delivering an Error Report.** A connection closed with unread input is reset, and the
reset can destroy the report on its way to a cache that is still sending. So after an
Error Report the client ends its own direction and discards what still arrives until the
cache closes, for at most 1 s. The session already counts as failed by then, and the
Retry Interval is already running.

**Which records are accepted.** A Prefix PDU decodes straight into a `Vrp<A>`
(`src/vrp.rs`), whose only constructor requires `prefix_len <= max_len <=` the family
width, and the table accepts nothing else. Address bits beyond the Prefix Length are
cleared: RFC 6811 §2 gives them no meaning, so `192.0.2.99/24` and `192.0.2.0/24` are the
same record, for withdrawal too. (The version 2 draft, 8210bis, would reject such bits;
this client speaks versions 0 and 1, whose RFCs do not.) Reserved Flags bits and reserved
octets are ignored.

A cache that serves even one forbidden record therefore cannot update this router: the
last completed generation stays in use until it expires (below). `status().last_error`
names the violated bound.

**What counts as the same record, and where.** A record is
`{prefix, prefix length, max length, origin AS}`. A Reset Query response is checked
against itself: it replaces the whole set, so re-announcing everything held before is
normal. A Serial Query response is checked against the installed set as changed by the
response so far, so "withdraw then announce again" is fine. Staged records are dropped
with a transfer that does not complete, and the next Serial Query names the last
*completed* serial, so a cache replaying the same changes is never mistaken for a
duplicate. An update whose base data expired while it was in flight is not checked; it
is discarded and replaced by a full load.

A cache that persistently serves a duplicate therefore cannot update this router: the
last completed generation is used until it expires, and `status().last_error` names the
record. Routinator and StayRTR remove duplicates before serving (source read
2026-12-04). Router Keys are not stored, so codes 6 and 7 are never raised for them.
See `DECISIONS.md` ADR-028.

**Reading the stream.** PDUs are delimited by their Length field, never by how TCP
happened to deliver them. `src/frame.rs` is a pure incremental decoder (bytes in, PDUs
out; at most one 64 KiB PDU plus one 16 KiB read buffered) and `src/transport.rs` the
only socket code around it. Because partial PDUs live in the connection rather than in a
read future, the refresh timer can interrupt an idle read at any byte without losing
anything.

**Expiry (RFC 8210 §6).** From the End of Data of the last *completed* sync, the data may
be kept for the cache's advertised Expire Interval (v1) or `RtrConfig::expire_interval`
(v0). When it elapses the client discards every VRP and the resume state, so **all
validation results become `NotFound`** (route origin validation fails open), `status()`
shows `expired == true` with an explanatory `last_error`, and subscribers are notified so
policy is re-evaluated. A monotonic timer enforces this independently of the session:
being connected, receiving bytes or Serial Notifies, a stalled query, repeated "No Data
Available" answers and reconnect back-off do not extend it — only a completed sync does.
Retaining data across a short outage is deliberate (that is what the interval is for);
retaining it past the interval is not allowed.

**Timer ranges.** Advertised intervals are clamped to RFC 8210 §6 (Refresh 1 s – 1 day,
Retry 1 s – 2 h, Expire 10 min – 2 days). `RtrConfig::validate()` checks the configured
values against the same ranges, the two timeouts below against 1 s – 1 day, and the
"Expire larger than Refresh and Retry" rule. `RtrClient::spawn` does not reject a bad
config: it holds each value to its range and warns, so callers taking operator input should
call `validate()`.

**Which intervals are in force.** The configured ones until a version 1 cache completes a
sync, then the cache's, across reconnects, until the next completed sync. A version 0 sync
carries none and restores the configured ones. So after a lost connection the client waits
the cache's Retry Interval. The exception is a cache that now answers at a lower version:
it is reconnected to at once (§6).

**A cache that stops answering.** RFC 8210 sets no response timeout; these are this
client's. A connection attempt has `connect_timeout` (30 s). A query has `response_timeout`
(60 s) without progress, where progress is a complete PDU of the answer: a load that keeps
arriving is never cut off, and Serial Notify does not count. Nothing is timed while the
session is idle between queries. On a timeout the client drops the connection without an
Error Report, keeps its data and serial, retries after the Retry Interval, and
`status().last_error` says what stalled. See `DECISIONS.md` ADR-029.

**A connection that dies while idle.** TCP keep-alive (RFC 8210 §9, a SHOULD) is on: the
kernel probes after 60 s of silence, every 10 s, and ends the connection after 6
unanswered probes, about two minutes in all. The operating system's own times are not
used, because Linux waits two hours before the first probe. The client then treats it as
any lost connection: data and serial kept, retry after the Retry Interval. If keep-alive
cannot be set, it logs a warning and carries on.

**A cache that never finishes an answer.** The deadlines above bound silence, not size. The
records one answer stages are bounded by `RtrConfig::max_answer_records`: the distinct
records of a full load, or the distinct records an update mentions, so a record repeated in
an update counts once. The default, 2 000 000, is about 1.9 times the 1 045 005 unique VRPs
the global RPKI held on 2026-12-09 (console.rpki-client.org). A staged record costs about
220 bytes in a full load and 70 in an update, so the default bounds an answer in flight at
about 450 MB (resident-memory growth over 1 000 000 distinct /24 records, release build,
x86_64 Linux, glibc; `staged_memory_report` in `src/table.rs`). A full load also keeps the
previous table until it commits. The record past the bound refuses the answer, as
in the table above, and `status().last_error` names the bound. A cache whose honest answer is
larger cannot update this router until the bound is raised. Before that, an answer that
reaches three quarters of the bound (1 500 000 at the default) logs one WARN giving the room
left, and `status().largest_answer_records`, set against `status().max_answer_records`, says
how close any answer has come. See `DECISIONS.md` ADR-077.

**Scope.** Protocol versions 0 and 1 only (version 2 is an Internet-Draft), over plain
TCP only, to a single cache: no TCP-AO, SSH or TLS transport and no failover between
caches (RFC 8210 §10). Plain TCP has no authentication, so RFC 8210 §9 requires the
cache and the router to be "on the same trusted and controlled network"; that is the
operator's job. The default port is 3323 (Routinator's), not the IANA `rpki-rtr`
port 323. BGPsec Router Keys are decoded and discarded; ASPA is not supported.

---

## RFC target

| RFC | Title | Status |
|---|---|---|
| [RFC 8210](https://www.rfc-editor.org/rfc/rfc8210) | The RPKI-to-Router Protocol, Version 1 | See [RFC.md](RFC.md) |
| [RFC 6810](https://www.rfc-editor.org/rfc/rfc6810) | The RPKI-to-Router Protocol (Version 0) | See [RFC.md](RFC.md) |
| [RFC 6811](https://www.rfc-editor.org/rfc/rfc6811) | BGP Prefix Origin Validation | See [RFC.md](RFC.md) |

---

## License

MIT
