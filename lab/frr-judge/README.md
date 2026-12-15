# frr-judge: every route, judged at the router

The other labs judge by counts (`xrd/measure.py`) or by whether a block stops
traffic (`frr-block`). A count hides a missing route offset by an extra one,
a route with the wrong community, or one left behind after a flip. This lab
judges ironbgpd route by route, in normal operation first: under low
pressure, under load, and in edge cases, of which a daemon restart is one
(#287).

```text
runner (host) --gRPC--> speaker: ironbgpd, AS 64496
                          | eth1 198.51.100.2/24, 2001:db8:100::2/64
                          |   one eBGP session, IPv4 and IPv6 unicast
                          | eth1 198.51.100.1/24, 2001:db8:100::1/64
                        router: FRR 10.7.1, AS 64497
                          capture: tcpdump of eth1, in the router's namespace
```

## How it judges

Three records, from three places, none of them ironbgpd's own view:

| Record | Who writes it | What it is |
|---|---|---|
| `ledger.jsonl` | the driver, the runner's controller | every requested announce, withdraw and export-policy change, with its attributes and the host time just before the RPC that carried it |
| `router/final-*.json` | FRR | its Loc-RIB (`show bgp <afi> unicast detail json`) and what its import policy refused (`filtered-routes`) |
| `captures/session.pcap` | tcpdump on the router's link | the session itself, decoded after the run by tshark 4.6 (an independent BGP decoder) |

**Messages longer than 4,096 octets.** Once both ends advertise the
Extended Message capability, RFC 8654 §4 lets a speaker send UPDATEs of up
to 65,535 octets, and ironbgpd packs large withdrawals that way. tshark 4.6
does not decode them ("Length is invalid"). The runner takes each one's
bytes from tshark, splits it into UPDATEs of at most 4,096 octets that say
the same (withdrawals first, every announcement with the same attributes;
`wire::split_update`, which reads only RFC 4271 §4.3 and RFC 4760 framing),
and has tshark decode those, at the original message's time and place. A
message over 4,096 octets to a router whose OPEN did not advertise the
capability fails `harness.capture`, as does one with a second
MP_REACH_NLRI or MP_UNREACH_NLRI (RFC 7606 §3(g) makes it malformed, and
splitting it would hide that). `captures/summary.json` counts them
(`oversized_messages`).

**Messages tshark loses.** tshark 4.6 can drop a message whose first
octets end a segment it marked "window full": it shows the rest only as an
empty "Continuation" (seen in a large load run). So the
runner counts octets: the messages tshark decoded must account for every
payload octet each side sent (`wire::undecoded`). Where they don't, the
runner frames that side's messages itself, from the captured segments put
in place by sequence number and split by each message's own length
(`wire::delivered`, which gives each message the frame after which a
receiver holds all of it). In each frame where tshark read a different
number of octets (`wire::short_frames`), tshark decodes the framed
messages again, one per packet, and they replace what it read there
(`wire::replace_frames`). Octets still unaccounted for fail
`harness.capture`. `captures/summary.json` lists the frames replaced
(`recovered_frames`). `ironbgp-lab decode-capture --dir <run>/captures`
decodes a saved capture again offline.

**Expected state** is the ledger folded, last request wins (RFC 4271
§9.2.1.1: "the last route selected SHALL be advertised"). The route the
router must hold for a requested one is derived from RFC 4271 in
`tools/ironbgp-lab/src/judge/model.rs`: AS_PATH exactly `64496` (§5.1.2), the
speaker's own address as next hop (§5.1.3; for IPv6 its global
`local_ipv6`, RFC 2545 §3), no LOCAL_PREF (§5.1.5: "MUST NOT include this
attribute in UPDATE messages it sends to external peers"), and the
communities and large communities asked for. MED is expected absent:
ironbgpd strips every MED toward eBGP peers by design, which #530 questions;
`--med-to-ebgp` expects the RFC-permitted behaviour instead.

While the export policy toward the router rejects, every prefix's expected
state is absent; the policy-change scenarios judge that from the ledger,
which records each `SetExportDefault`.

**Verdicts**, each judged separately for IPv4 and IPv6 (`<f>` below):

| Verdict | Fails when |
|---|---|
| `judge.rib.set.<f>` | the router's table from the speaker is not exactly the expected set minus refused routes: a route missing, an extra one, or one held but not selected |
| `judge.rib.attrs.<f>` | a route the router holds differs from the expected route (origin, AS_PATH, next hop, MED, communities, large communities) |
| `judge.wire.set.<f>` | the routes the last session ended with on the wire (its UPDATEs folded) are not exactly the expected set (refused routes included: the speaker must still send them) |
| `judge.wire.attrs.<f>` | a route as last sent differs from the expected one, including LOCAL_PREF or an unknown attribute on the wire |
| `judge.last_intent.<f>` | a prefix requested more than once does not end, on the wire and in the router, in its last requested state |
| `judge.latency.<f>` | a request not replaced within its limit is not on the wire within that limit, measured from its ledger time to the first UPDATE that puts the prefix in the requested state; p50, p99 and max are reported. The limit is `--latency-limit` (60 s) for an announcement and `--withdraw-limit` (10 s) for a withdrawal. A session reset takes the router's routes away, so it stands in for a withdrawal, timed at the connection's first FIN or RST in the capture (or the next session's start), and only within the withdrawal limit: a withdrawal lost before a later reset fails. Each withdrawal a reset stood in for is counted and listed (`withdrawals_delivered_by_reset` in `judge.json`) |
| `judge.churn.<f>` | in any session, an UPDATE repeats what the router already holds (RFC 4271 §9.2: "SHOULD NOT advertise ... the same BGP route as was previously advertised"; a ROUTE-REFRESH from the router allows each prefix of its family one unchanged copy, used up once), moves a prefix to a state nobody asked for or back past one already delivered (a withdraw and re-announce nobody asked for), or a prefix changes more often than it was asked to, plus one resynchronisation per session |
| `judge.refusal.<f>` | (`low`, `refusal`) the routes FRR's policy refused are not exactly those the ledger put in the refused ranges, or none were sent there |
| `judge.partition` | (`partition-short`, `partition-long`) a BGP message was captured on the link while the lab had it cut (the cut did not hold), no request was made while it was cut (the cut tested nothing), or a cut was never restored. While the link is cut nothing can cross it, so `judge.latency` does not count the time from the cut to the first BGP message the link carries after the restore, in either direction (TCP resumes at its next retransmission, which can come well after the restore). `judge.json` lists each cut, how long it lasted and when traffic resumed |
| `judge.sessions` | the number of BGP sessions on the wire (connections in which the speaker sent an UPDATE) is not 1 plus the resets the scenario made, or the last one closed (a FIN or RST in the capture) before the capture stopped: no scenario closes the session it ends in, so that is a session lost that nobody asked for |

Harness assertions fail the run too: the deploy, the session, the API, the
driver's RPCs (`harness.driver`), reading the router (`harness.router_read`),
the capture (`harness.capture`: tcpdump reports no drops, no byte of
the session is missing from the capture in either direction, between the
segments captured or before what the other side acknowledged
(`wire::uncaptured`), and every BGP message decodes and every payload
octet belongs to one (`wire::undecoded`); tshark reassembles
segments out of order, since a segment dropped by a cut link crosses only
after later ones), how many times ironbgpd started
(`harness.speaker_starts`: a start the scenario did not cause is a crash),
the evidence and the teardown. A verdict that never ran is a failure, never a
pass (`tools/ironbgp-lab/src/verdict.rs`).

**The latency limit is a correctness bound, not a performance figure.** It
is generous on purpose: it leaves room for a speaker configured with
`advertisement_interval = 30` (RFC 4271 §10's suggested MRAI), which holds
a re-advertisement of a recently advertised prefix for up to 30 s (by
default there is none, ADR-091; before #512 it was a fixed 30 s released on
a 15 s tick, up to some 45 s), and the lab runs on a machine doing other work. Withdrawals get a tighter bound,
10 s: ironbgpd sends them without the MRAI hold (its design; RFC 4271
§9.2.1.1 would allow one), and the bound is what keeps a session reset from
hiding a withdrawal that was never sent. `--withdraw-limit` equal to the
latency limit judges by the RFC alone. The p50/p99/max figures a run
prints describe that run on that machine; they are not claims about
ironbgpd's speed. Performance needs a quiet machine and a release build.

`harness.settle` is only a wait: the runner reads the router once its counts
and table match the ledger, or once the latency limit after the last request
has passed, whichever is first, plus 3 s. Everything is judged from what is
read after it.

## Scenarios

Every scenario drives both families, interleaved, except `v4-only` and
`v6-only`, which leave one family empty and check that it stays empty.

| Scenario | What the controller and the lab do |
|---|---|
| `low` | single changes `--gap` (1 s) apart: announcements of /32, /24, /28 and /64, /48, /56 routes, attribute changes, the same route again, withdrawals, a withdrawal of a prefix never announced, a re-announcement, and routes the router refuses |
| `v4-only`, `v6-only` | `low` with one family empty |
| `refusal` | routes in the router's refused ranges (198.18.255.0/24, 2001:db8:ff00::/40), changed and withdrawn beside accepted ones |
| `overlap` | covering and more specific prefixes (/16, /24, /25, /32 at one address, and IPv6 alike), changed and withdrawn independently |
| `flips` | one prefix per family flipped seven times 0, 1, 10 and 100 ms apart, ending in a random state; one flipped across the MRAI window (changes 5 to 11 s apart) |
| `batch-boundary` | one RPC of 16,401 IPv4 and 4,113 IPv6 routes, across ironbgpd's 16-entry apply runs and its 16,384-entry journal writes, then at once the prefixes on either side of each boundary changed; a prefix changed in the last entry of one RPC and the first of the next |
| `reconnect` | the controller sends a large originate batch, and later a withdraw batch, watches the daemon's originated table on a second connection, and drops the call as soon as the table moves; it reconnects, records how many routes the daemon holds, and sends the batch again, as the API asks. A batch the daemon had applied none or all of when the call was dropped fails the run (`harness.driver`): the cut must land mid-batch |
| `policy-reject` | a table, then the export policy turns to reject; changes while it rejects; the router must end empty |
| `policy-accept` | as `policy-reject`, then accept again and more changes; the router must end with exactly the routes the ledger wants |
| `flap` | a table, one withdrawal per family followed by a wait past the withdrawal limit, then steady churn while the router resets the session (`clear bgp`); expects two sessions |
| `restart` | a table and churn; ironbgpd stopped with SIGTERM, then with SIGKILL, and started again by the speaker's entrypoint; the controller replays (originated routes are ephemeral); expects three sessions and three starts |
| `duplicates` | 40 routes per family announced, then the same announcements again in one call and five of them singly; half withdrawn, then the same withdrawals again in one call and singly; ten prefixes never announced withdrawn twice; a change, then the changed routes again. Only the first of each may reach the router (`judge.churn`) |
| `cuts` | the controller's call cut before a batch (the table sent in two batches, the connection dropped between them) and after one (once the daemon's originated table holds the whole batch, the call is dropped before its answer is read, the connection closed, and the batch sent again on a new one), for an announce batch and a withdraw batch. The call goes through a proxy in the runner that hands the daemon's answer on a second late, so the cut, seen on a direct connection, comes before the answer; without it the answer won every time and nothing was cut. A cut that did not find the whole batch applied, or came after the answer, fails the run (`harness.driver`). Each family's new prefixes start at the end of its own table. `reconnect` is the cut mid-batch |
| `controller-restart` | a table and changes; the controller's connection is dropped and a new controller reconciles: it reads `ListOriginatedRoutes` (which must be the table the old one asked for, or the run fails, `harness.driver`), sends every route it wants again, unchanged, and withdraws every prefix the old one withdrew, all already absent; then more changes. None of the reconciliation may reach the router (`judge.churn`) |
| `router-restart` | a table and churn; the router's BGP process restarts (bgpd killed with SIGKILL, watchfrr starts it again; at XRd, `process restart bgp`); churn while it is down and after; expects two sessions |
| `partition-short` | a table, then the link between speaker and router cut (`tc` netem dropping every packet leaving either end) for a sixth of the hold time the session negotiated (read from the router), with two rounds of changes inside the cut and one after. The session must survive (`judge.sessions`: one) and every change arrive once the link is back. A sixth: the router last heard the speaker at most a keepalive interval (a third of the hold time) before the cut, and TCP resumes no later than the cut's length again after the restore, so it hears nothing for at most two thirds of the hold time. FRR only |
| `partition-long` | the same, with the cut lasting the hold time plus 15 s: both hold timers expire inside it, and a new session must bring the router to the controller's table; expects two sessions. FRR only |
| `load` | `--routes` IPv4 /32s (default 20,000; up to 3,956,893 from 100.64.0.0/10, which leaves room for the bursts' new prefixes; larger sizes are refused before anything is deployed) and a quarter as many IPv6 /64s, `--batch` (2,000) per RPC; three bursts of churn on 2% of the table (a third withdrawn, a third changed, a third new); a `--soak` (30 s) of single changes at `--soak-rate` (20/s) |

`--routes 2900000` is accepted; at that size the runner and FRR's JSON need
several GB of memory and the run takes a long time. The sizes tried so far are
recorded in the PR that added the lab.

## Running it

Requirements as for the other labs (`../README.md`, "Running it"): Linux,
Docker, containerlab, Rust. Nothing else: tshark runs from the lab's pinned
netshoot image.

```sh
just lab-judge                              # the low-pressure scenario
just lab-judge --scenario all               # every scenario, one deployment each
just lab-judge --scenario load --routes 200000
just lab-judge --scenario flips,restart --latency-limit 90
just lab-judge-controls                     # baseline, then each negative control
```

Each run writes `$IRONBGP_LAB_OUT/<name>` (default
`$TMPDIR/ironbgp-lab/<name>`) and prints each assertion, then `PASS` or
`FAIL` and the failures. The exit status is 0 only if every scenario passed.

## Reading a result

- `results.json`: every assertion with its outcome and evidence; `failures`
  lists what failed, by verdict name.
- `judge.json`: each verdict's detail: counts, the first ten missing or extra
  prefixes, attribute differences field by field, late requests with their
  delay, duplicate and unrequested UPDATEs with their times, and the latency
  percentiles.
- `ledger.jsonl`, `driver-rpcs.json` (every RPC and how long it took),
  `driver-mutations.json` (what a negative control changed; empty otherwise).
- `router/`, `captures/session.pcap` (open it in Wireshark),
  `captures/summary.json`, `logs/`.

To see one prefix's history on the wire:

```sh
tshark -r captures/session.pcap -Y 'bgp.nlri_prefix == 198.18.0.1 || bgp.withdrawn_prefix == 198.18.0.1'
```

## Negative controls

`just lab-judge-controls` runs the `low` scenario five times, then `flap`
twice, `policy-reject` once, `controller-restart` once and, against FRR,
`partition-short` three times. Each baseline must pass; each control must fail the named verdict in **both** families, and
that verdict must have run, and nothing but judge verdicts may fail
(`control_case`): a control whose router read or capture failed would fail
its verdict for that reason alone, so it does not count.

| Control | Defect | Must fail |
|---|---|---|
| `drop` (`--mutant drop:3`) | the driver records every announcement of every 3rd prefix per family and never sends it | `judge.rib.set.ipv4`, `judge.rib.set.ipv6` |
| `community` (`--mutant community:3`) | every announcement of every 3rd prefix per family is sent with an extra community 64496:13 | `judge.rib.attrs.*` |
| `delay` (`--mutant delay:4`) | every request for every 4th prefix per family is sent the latency limit plus 5 s after its recorded time | `judge.latency.*` |
| `duplicate` (`--mutant duplicate-updates:2`) | ironbgpd built with the `lab-mutants` feature sends every 2nd UPDATE twice | `judge.churn.*` |
| `flap-baseline` | none, under `flap` | nothing |
| `withdrawal-lost-before-reset` (`--mutant drop-withdrawals:2`, under `flap`) | the `lab-mutants` ironbgpd sends a KEEPALIVE in place of its first two withdrawal-only UPDATEs: the withdrawals that `flap` makes more than the withdrawal limit before its reset | `judge.latency.*`, while `judge.rib.set.*`, `judge.wire.set.*` and `judge.last_intent.*` pass: the reset hid the loss from every end state |
| `reconcile-resent` (`--mutant duplicate-updates:2`, under `controller-restart`) | the `lab-mutants` ironbgpd sends every 2nd UPDATE twice, as a daemon that turned the new controller's resent table into UPDATEs would | `judge.churn.*` |
| `partition-short-baseline` | none, under `partition-short` | nothing |
| `partition-noop` (`--mutant partition-noop:1`, under `partition-short`) | the lab records the cut but leaves the link up | `judge.partition` |
| `partition-overrun` (`--mutant partition-overrun:1`, under `partition-short`) | the cut lasts the hold time plus 15 s, so the session the scenario expects to survive is lost | `judge.sessions` |
| `session-lost-after-empty` (`--mutant lost-session:1`, under `policy-reject`) | once the export policy has emptied the router's table, the lab shuts the session down at the router (`neighbor shutdown`), which the scenario does not declare | `judge.sessions`, while the set and latency verdicts pass: an empty table looks the same with or without a session |

The first three are in the driver: it records what the scenario asked for
and sends something else, which is what a daemon losing, altering or holding
a route looks like from the router. A duplicate or a lost UPDATE cannot be made
through the API, so those controls are in ironbgpd itself, behind a Cargo feature
(`lab-mutants`, `crates/ironbgp-session/src/lab_mutant.rs`) that no default,
e2e or published build enables, switched on by `IRONBGP_LAB_MUTANT` in this
topology; the daemon logs `LAB MUTANT ACTIVE` at start when it is on. The
verdict logic also has unit tests with a defect per verdict
(`tools/ironbgp-lab/src/judge/checks.rs`).

## Forwarding

ironbgpd does not own forwarding in this lab: the speaker runs with
`fib_install = false` (`../common/speaker/ironbgpd.toml`), as the
origination-only deployment does, so there is no kernel table of its own to
compare with what it advertised. The router runs `bgp no-rib`, so FRR does
not install the routes in its kernel either; the judge reads BGP's own table.
Forwarding is judged by traffic in `frr-block`.

## Files

| Path | What |
|---|---|
| `topology.clab.yml` | the topology; every value can be overridden from the environment |
| `router/frr.conf` | FRR: accept all from the speaker except the refused ranges, `soft-reconfiguration inbound`, `bgp no-rib` |
| `speaker/entrypoint.sh` | addresses eth1, runs ironbgpd and starts it again when it exits, logging each start |
| `capture.sh` | tcpdump of eth1 with a 64 MiB buffer; SIGTERM stops it cleanly so it reports its drops |
| `tools/ironbgp-lab/src/judge/` | model (ledger and expected routes), wire (tshark), rib (FRR), checks (the verdicts), driver, scenarios, run |

Not in CI, like the other labs. The XRd version of this judge (XRd's BMP
stream, RFC 7854 and RFC 9069 Loc-RIB, plus RIB and CEF counts) is
[`../xrd-judge`](../xrd-judge/README.md).
