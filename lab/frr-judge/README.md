# frr-judge: every route, judged at the router

The other labs judge by counts (`xrd/measure.py`) or by whether a block stops
traffic (`frr-block`). A count hides a missing route offset by an extra one,
a route with the wrong community, or one left behind after a flip. This lab
judges ironbgpd route by route, in normal operation first: under low
pressure, under load, and in edge cases, of which a daemon restart is one
(#287).

```text
runner (host) --gRPC--> speaker: ironbgpd, AS 64496, in netns's namespace
                          | eth1 198.51.100.2/24, 2001:db8:100::2/64
                          |   one eBGP session, IPv4 and IPv6 unicast
                          | eth1 198.51.100.1/24, 2001:db8:100::1/64
                        router: FRR 10.7.1, AS 64497
                          capture: tcpdump of eth1, in the router's namespace
```

The speaker's network namespace (its eth1 and management address) belongs
to a node of its own, `netns`, which does nothing else; the speaker's
container joins it. Its state directory, `/var/lib/ironbgpd`, where the
restart marker is kept, is `speaker-state/` in the run directory on the
lab's host. Both outlive the speaker's container, which `host-loss`
destroys and creates again.

## How it judges

Records from three places, none of them ironbgpd's own view:

| Record | Who writes it | What it is |
|---|---|---|
| `ledger.jsonl` | the driver, the runner's controller | every requested announce, withdraw and export-policy change, with its attributes and the host time just before the RPC that carried it, and when that RPC was answered (`answered`) |
| `router/final-*.json` | FRR | its Loc-RIB (`show bgp <afi> unicast detail json`) and what its import policy refused (`filtered-routes`) |
| `router/outage-<n>-*.json`, `outage-reads.json` | FRR | with Graceful Restart: the same two tables, read while the session was down, and when each read began |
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
decodes a saved capture again offline. `ironbgp-lab rejudge --dir <run>
--work <new dir>` judges a recorded run again with the current build's
verdicts and prints each beside the recorded one, so that a change to a
verdict can be shown on the captures it was made for. It reads only the
run directory; what that does not hold it names, such as the reads during an
outage of a run recorded before they were saved (#614). It exits 0 only when
every verdict is unchanged.

**Expected state** is the ledger folded, last request wins (RFC 4271
§9.2.1.1: "the last route selected SHALL be advertised"). The route the
router must hold for a requested one is derived from RFC 4271 in
`tools/ironbgp-lab/src/judge/model.rs`: AS_PATH exactly `64496` (§5.1.2), the
speaker's own address as next hop (§5.1.3; for IPv6 its global
`local_ipv6`, RFC 2545 §3), no LOCAL_PREF (§5.1.5: "MUST NOT include this
attribute in UPDATE messages it sends to external peers"), and the
MED, communities and large communities asked for. (§5.1.4 bars only a MED
"received from a neighboring AS", and the speaker originates every route here.
Before #530 ironbgpd sent no MED to an eBGP peer, so `rejudge` on a run recorded
with an older build reports the missing MEDs.)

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
| `judge.latency.wire.<f>` | a request not replaced within its limit is not carried out within that limit by an UPDATE from the speaker captured on the wire, measured from its ledger time to the first UPDATE that puts the prefix in the requested state; p50, p99 and max are reported, from those UPDATEs only. The limit is `--latency-limit` (60 s) for an announcement and `--withdraw-limit` (10 s) for a withdrawal. The time is the capture's, on the router's side of the link: it is not when the router processed the UPDATE, which the lab does not observe. A withdrawal that nothing but a session's end satisfied within the limit is judged by `judge.latency.session_end` instead, and counted here as `satisfied_by_session_end`; one that a later session's end, past the limit, hides from every end state fails here |
| `judge.latency.session_end.<f>` | a withdrawal was satisfied only because its session ended, which takes the router's routes from that session away, and the end cannot stand in for it: the scenario does not end sessions on purpose (only `flap`, `restart`, `speaker-outage`, `host-loss`, `corrected-peer`, `partition-long` and `router-restart` do; in every other scenario, `partition-short` included, the session must survive), the end is dated only by the session's last message, or the router's table, read at the end of the run on a later session, does not show the route absent while the withdrawal is still in force (a later request replaced it, or the router still holds it). A session's end is dated by the connection's first FIN or RST in the capture, the next session's start, or a negotiated Hold Time after the speaker's last message on it (RFC 4271 §4.2, §6.5), whichever is first (`session_ends` in `judge.json` gives each bound and which decided); a time decided by the Hold Time is inferred from the router's Hold Timer, not observed (`time_inferred_from_hold_time`). This verdict shows the route left the router; it never shows that ironbgpd sent a withdrawal (#606) |
| `judge.timers` | the speaker's own timers, as far as the capture shows them: on a session, outside link cuts, the speaker sent nothing for as long as the negotiated Hold Time (its KeepaliveTimer let the router's Hold Timer run out; RFC 4271 §4.4: KEEPALIVEs are exchanged "often enough not to cause the Hold Timer to expire"); or the router sent nothing for the Hold Time on a working link and the speaker still sent something other than a NOTIFICATION after its own Hold Timer ran out (§6.5: "the NOTIFICATION message with the Hold Timer Expired Error Code is sent and the BGP connection is closed"). No scenario leaves the router silent on a working link, and a Hold Timer expiry inside a link cut cannot be judged (what crosses after the restore may be retransmitted), so the speaker's own Hold Timer is unproven in every current run; `judge.json` says so (`speaker_hold_timer`) and lists the expiries it could not judge |
| `judge.wire.coverage.<f>` | an UPDATE left an address without any covering route at the router although the controller's table covered it from when the route the router held there was made up to that UPDATE (ADR-101's promise; the session's UPDATEs folded in order, by address range). The table is taken from the ledger alone: a prefix is in it from the answer to the request that put it there until the next request that takes it out, so a withdrawal asked for before its replacement was answered may go first. The order of two announcements or two withdrawals (an exemption inside a block) and attributes held by `advertisement_interval` are not promised, and never leave an address uncovered. A daemon start or a new session starts from empty; routes kept stale across sessions are not modelled. In `replace` it also fails when no withdrawal was asked for while its replacement was still on its way (no backlog, nothing tested). `judge.json` names the first gaps, their addresses and the requests involved (`tools/ironbgp-lab/src/judge/coverage.rs`) |
| `judge.churn.<f>` | in any session, an UPDATE repeats what the router already holds (RFC 4271 §9.2: "SHOULD NOT advertise ... the same BGP route as was previously advertised"; a ROUTE-REFRESH from the router allows each prefix of its family one unchanged copy, used up once), moves a prefix to a state nobody asked for or back past one already delivered (a withdraw and re-announce nobody asked for), or a prefix changes more often than it was asked to, plus one resynchronisation per session. With `--graceful-restart`, a session starts with what the router holds stale from the one before (RFC 4724 §4.2: retained across the end, gone at an OPEN with F clear, after the Restart Time, or at the family's End-of-RIB; kept through a second end only with the "N" bit, RFC 8538 §4.1), so an UPDATE for such a prefix before that End-of-RIB, a withdrawal included, changes it and is no duplicate (ADR-103). Not modelled: the router's own stale timer (360 s), longer than any run |
| `judge.refusal.<f>` | (`low`, `refusal`) the routes FRR's policy refused are not exactly those the ledger put in the refused ranges, or none were sent there |
| `judge.partition` | (`partition-short`, `partition-long`) a BGP message was captured on the link while the lab had it cut (the cut did not hold), no request was made while it was cut (the cut tested nothing), or a cut was never restored. While the link is cut nothing can cross it, so the latency and timer verdicts do not count the time from the cut to the first BGP message the link carries after the restore, in either direction (TCP resumes at its next retransmission, which can come well after the restore). `judge.json` lists each cut, how long it lasted and when traffic resumed |
| `judge.sessions` | the number of BGP sessions on the wire (connections in which the speaker sent an UPDATE) is not 1 plus the resets the scenario made, or the last one closed (a FIN or RST in the capture) before the capture stopped, or the router heard nothing from the speaker on it for as long as its Hold Time, so that the router's Hold Timer ended it though the capture shows no close (RFC 4271 §6.5; a cut does not excuse this): no scenario ends the session it ends in, so that is a session lost that nobody asked for |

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
| `replace` | blocks (IPv4 /24s, IPv6 /48s) delivered; a `--routes` batch and, while the session still sends it, each block replaced make before break (the new routes answered before the old one's withdrawal is asked for): into halves, into 256 pieces, into halves then quarters, and into halves by single calls (ADR-082's lane); then the batch withdrawn and, while that goes out, all of it replaced back (#673) |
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
| `partition-short` | a table and two routes per family whose lifetime ends inside the cut (the controller withdraws them then: an expiry inside the outage), then the link between speaker and router cut (`tc` netem dropping every packet leaving either end) for a sixth of the hold time the session negotiated (read from the router), with two rounds of changes inside the cut and one after. The session must survive (`judge.sessions`: one) and every change arrive once the link is back. A sixth: the router last heard the speaker at most a keepalive interval (a third of the hold time) before the cut, and TCP resumes no later than the cut's length again after the restore, so it hears nothing for at most two thirds of the hold time. At XRd only BGP is cut (TCP port 179, at both ends' egress), since the session shares the management network with the API and BMP (lab/xrd-judge/README.md) |
| `partition-long` | the same, with the cut lasting the hold time plus 15 s: both hold timers expire inside it, and a new session must bring the router to the controller's table; expects two sessions |
| `speaker-outage` | a table, two routes per family with a lifetime of 8 s; ironbgpd killed (SIGKILL) 3 s later. While it is down (the new process holds its sessions for the replay, or has not been sent it yet) the controller withdraws two routes per family, the lifetime ends (the controller withdraws those two), and one new route per family is wanted; the new process is sent the resulting table (and, with `--graceful-restart`, `CompleteReplay`). The changes made after it leave the four withdrawn prefixes alone, so that the table read at the end shows whether the router dropped them. Expects two sessions and two starts |
| `host-loss` | as `speaker-outage`, but the speaker's host is lost rather than its process: its side of the link silenced, its container destroyed, for the hold time plus 15 s, then a new container (see "Host loss" below); expects two sessions and two starts, in two containers |
| `corrected-peer` | a table; then the router's OPEN claims the wrong AS (64511, `local-as` on the neighbour), so the speaker refuses it, and the router is passive, so only the speaker dials; changes while it is refused; after 30 s the router is corrected and nothing is done to ironbgpd; the session must come back by the speaker's own retry, and the router hold exactly the desired set (see "A corrected peer" below); expects two sessions |
| `load` | `--routes` IPv4 /32s (default 20,000; up to 3,956,893 from 100.64.0.0/10, which leaves room for the bursts' new prefixes; larger sizes are refused before anything is deployed) and a quarter as many IPv6 /64s, `--batch` (2,000) per RPC; three bursts of churn on 2% of the table (a third withdrawn, a third changed, a third new); a `--soak` (30 s) of single changes at `--soak-rate` (20/s) |

`--routes 2900000` is accepted; at that size the runner and FRR's JSON need
several GB of memory and the run takes a long time. The sizes tried so far are
recorded in the PR that added the lab.

## Graceful Restart (`--graceful-restart`)

The pilot runs Graceful Restart (RFC 4724), so every failure case is judged
with it on too (#283). `--graceful-restart` adds the pilot's settings to the
speaker's `[daemon]` section (`judge::run::GR_SPEAKER`) and turns Graceful
Restart on at the router (`bgp graceful-restart`, a Restart Time of 120 s,
a stale-path time of 360 s: FRR's and XR's defaults, written out):

```toml
graceful_restart_time        = 120
replay_timeout               = 60
shutdown_mode                = "retain"
forwarding_state_after_crash = "replay"
restart_marker               = "/var/lib/ironbgpd/restart-marker"
```

`fib_install = false` is already in the common file. The marker lives in the
speaker's state directory, `speaker-state/` in the run directory, which
outlives every restart of ironbgpd in a run and the container itself. Both files are written to `config/` in the run directory.

The controller behaves as the pilot's does: with `replay_timeout` the daemon
holds its sessions until the controller says its replay is complete
(ADR-019), so it calls `CompleteReplay` at the first start (with nothing to
replay) and after each replay to a new process, before any session. A
`CompleteReplay` that does not answer `Released` fails the run
(`harness.driver`), except in `slow-replay`, where it must answer `TIMED_OUT`.

Three restarts each change one of those settings, so they run only with
`--graceful-restart`: `--scenario restarts` runs `withdraw-stop`
(`shutdown_mode = "withdraw"`), `retain-no-f` (`restart` without
`forwarding_state_after_crash`) and `slow-replay` (SIGKILL, then a replay paced
over `replay_timeout` and 30 s more). `all` leaves them out.

`outage-reconcile` also needs `--graceful-restart`, and a large table: it is
`speaker-outage` with a controller that reconciles. As soon as the router
reports the new session Established, while the initial update is still being
sent, it asks again, one `WithdrawOriginatedRoute` each, for the four removals
per family it decided during the outage (prefixes the new process never held),
and `judge.gr.reconciled` judges them. `speaker-outage` keeps the controller
that only replays: those removals are marked in the ledger as never told to
the daemon (`op: untold`), and ADR-103 expects them at the next session's
End-of-RIB, which must come within `--latency-limit` of that session's start;
`judge.latency.wire` judges them so (`left_to_end_of_rib` in `judge.json`,
outside the percentiles), not against `--withdraw-limit`. One the controller
replaces before that End-of-RIB need not appear. `restarts` does not run
`outage-reconcile`: at the default size the initial update ends before the
controller reacts, and the verdict fails as showing nothing.

**Large tables.** The restart scenarios (`restart`, `speaker-outage`,
`host-loss` and the three above) use at most 2,000 or 5,000 routes per
family. `--restart-routes N` gives them a table of N IPv4 routes instead (up
to 4,194,304), and IPv6 `--routes-v6` or a quarter as many. Before each stop
the scenario waits until ironbgpd reports the whole table sent
(`GetExportStatus`: no wanted prefix still owed, End-of-RIB sent, the
session's queue empty), within `--latency-limit`. The time the judge spends
reading the router while the session is down is not counted against the
speaker. At FRR, 500,000 IPv4 and 125,000 IPv6 routes took about 7 minutes a
scenario (`--batch 10000`).

- **`--withdraw-limit` stays at its default.** A withdrawal asked for while a
  new session sends its first table takes effect only at End-of-RIB, after
  the whole table: 17 to 19 s in `restart` with 625,000 routes at FRR (debug
  build), so `judge.latency.wire` fails. That is ironbgpd's delay
  ([#703](https://github.com/dbrucknr/ironbgp/issues/703)): its fix is an
  explicit withdrawal before End-of-RIB, not a larger limit.
- **`--replay-timeout`** (default 60, below the Restart Time of 120) is a
  setting of the speaker: the replay to a new process must finish within it,
  or the restart becomes a `slow-replay`.

### What the router must do

Clauses re-read from <https://www.rfc-editor.org/rfc/rfc4724.txt> and
<https://www.rfc-editor.org/rfc/rfc8538.txt> on 2026-12-15. RFC 4724 is
updated only by RFC 8538. Both ends advertise the "N" bit at FRR (RFC 8538
§2); XR does not.

| Scenario | How the session ends | The router meanwhile | The next session |
|---|---|---|---|
| `partition-short` | It does not: the hold timers do not expire | nothing changes | none: the changes arrive on the same session, with no OPEN and no End-of-RIB |
| `partition-long` | Both hold timers expire inside the cut | With "N" exchanged (FRR), RFC 8538 §4: "When a BGP speaker resets its session due to a HOLDTIME expiry ... [it] MUST follow the rules for the Receiving Speaker", so it **keeps every route, stale** (RFC 4724 §4.2). Without "N" (XRd), RFC 4724 §4: "the normal BGP procedures MUST be followed when the TCP session terminates due to the sending or receiving of a BGP NOTIFICATION message": it **removes them** | The speaker's OPEN has R = 0 (it has not restarted, §4.2: R "MUST NOT be set unless the Receiving Speaker has restarted") and F = 1 (RFC 8538 §4: "Once the session is re-established, both BGP speakers SHOULD set their Forwarding State bit to 1"; ADR-073). The table again, then End-of-RIB, which removes what is still stale: the routes withdrawn or expired in the cut (§4.2) |
| `router-restart` | The router's BGP process restarts | It is the Restarting Speaker and kept no table from the speaker | R = 0, F = 1; the whole table, then End-of-RIB (§4.2: "The Receiving Speaker MUST send the End-of-RIB marker once it completes the initial update") |
| `host-loss` | The speaker's host goes silent: the router's Hold Timer expires (it sends a NOTIFICATION to nobody) | As `partition-long`: with "N" exchanged (FRR) it **keeps every route, stale** (RFC 8538 §4); without (XR) it **removes them** | As `speaker-outage`: R = 1, because the restart marker is on storage that outlived the host; F = 1; the replay, then End-of-RIB |
| `restart`, `speaker-outage` | ironbgpd stops: SIGTERM with `retain` (a Cease that is not a Hard Reset where "N" was exchanged, no NOTIFICATION otherwise; ADR-026) or SIGKILL | **Keeps every route, stale**: §4.2, "it MUST retain the routes received from the peer ... and MUST mark them as stale" (RFC 8538 §4 for the Cease). The Restart Time (120 s) bounds this while the session is down | The new process's OPEN has R = 1 (§4.1: "the Restarting Speaker MUST set the "Restart State" bit"; the restart marker, #531) and F = 1 (`CompleteReplay` came before any session, ADR-073's amendment). The replay replaces the stale routes; End-of-RIB comes only after `CompleteReplay` (ADR-062) and removes what is still stale (§4.2): the routes withdrawn, or past their expiry, while the speaker was down |
| `withdraw-stop` | SIGTERM with `withdraw`: a Hard Reset carrying a Cease where "N" was exchanged, a Cease otherwise (ADR-026) | RFC 8538 §3.2: "Whenever a BGP speaker receives a Hard Reset, the speaker MUST terminate the BGP session following the standard procedures in [RFC4271]"; RFC 4724 §4 without "N". It **removes every route** at the stop | R = 1; F = 0, since nothing allows it ("Unless allowed via configuration", §4.1); the replay, then End-of-RIB after `CompleteReplay` |
| `retain-no-f` | As `restart` | **Keeps every route, stale**, as for `restart` | R = 1, F = 0 (§4.1), so it "MUST immediately remove all the stale routes" at that OPEN (§4.2), and the replay installs them again; End-of-RIB after `CompleteReplay` |
| `slow-replay` | SIGKILL | **Keeps every route, stale** | The replay timeout starts the session part way through the replay: R = 1, F = 0 (ADR-073's amendment), so the stale routes go at the OPEN (§4.2) and the rest of the replay follows. The late `CompleteReplay` answers `TIMED_OUT`; End-of-RIB comes only after it (ADR-062) |
| `controller-restart`, `cuts`, `reconnect`, `duplicates` | It does not | nothing changes | none |

So after every outage the router must hold exactly the controller's table,
and nothing stale: a stale route left behind is one RFC 8538 §4.1's stale
timer (360 s here) would remove, too late.

### Verdicts

Besides those above, which hold unchanged, with one change to
`judge.latency.session_end`: a session's end stands in for a withdrawal only
where the router removes the routes then. Where it keeps them, stale, what
removes a withdrawn route is the next session's End-of-RIB for its family,
or that session's OPEN if its Forwarding State bit for the family is clear
(§4.2: the router "MUST immediately remove all the stale routes"), so
whichever comes first stands in instead, within the same withdrawal limit
and on the same conditions (`by` in `judge.json` counts what removed each).

| Verdict | Fails when |
|---|---|
| `judge.gr.open` | an OPEN of the speaker lacks the capability, has a Restart Time other than 120, no "N" bit, families other than exactly IPv4 and IPv6 unicast, or R or F other than the table above derives (R set exactly on the OPENs a restarted process sends before its first session; F set on a re-established session, and on a process's first session when a `CompleteReplay` of that process answered `Released` before it and the scenario keeps `forwarding_state_after_crash`, clear otherwise); or an OPEN of the router lacks the capability (the lab then tests nothing) |
| `judge.gr.eor.<f>` | a session has no End-of-RIB for the family from the speaker, or one sent before its process's `CompleteReplay` (ADR-062), or before every route of the table the session started with (RFC 4724 §4.1: "Once the initial update is complete ... the End-of-RIB marker MUST be sent") |
| `judge.gr.reconciled.<f>` | (`outage-reconcile` only) a removal the controller decided during the outage and asked for again once the new session was up, before the family's End-of-RIB, did not reach the wire before that End-of-RIB within `--withdraw-limit` (ADR-103: "One that withdraws such prefixes again during its replay has them withdrawn before End-of-RIB"); or none was asked for before End-of-RIB, so the run shows nothing (the table is too small: the initial update ended before the controller reacted) |
| `judge.gr.retained.<f>` | (FRR: `restart`, `speaker-outage`, `partition-long`, `host-loss` and the three `restarts`) the router's table, read while the session was down, is not exactly what the last session left on the wire, every route marked stale, where the table above says it keeps them, or holds anything from the speaker where it says it removes them; or the final table still has a stale route |

`XRd`'s table is its BMP stream, read at the end, so `judge.gr.retained`
runs at FRR only; at `XRd` the other verdicts hold.

### Negative controls

`just lab-judge-controls --graceful-restart` runs these instead of the
controls above. Each must fail the verdict named, in both families where
it is per family, and nothing but judge verdicts:

| Control | Defect | Must fail |
|---|---|---|
| `gr-baseline` | none, under `speaker-outage` | nothing |
| `gr-force-r` | the speaker with `restarting = true`: R on a first start, which §4.2 forbids | `judge.gr.open` |
| `gr-no-crash-f` | the speaker without `forwarding_state_after_crash`: F = 0 after the crash though the replay was complete | `judge.gr.open` |
| `no-complete-replay` | the controller never calls `CompleteReplay` after the restart: the replay timeout starts the session, with F = 0 (ADR-073's amendment), so the router drops the stale routes when it opens, and no End-of-RIB is ever sent (ADR-062) | `judge.gr.eor.*` (and `judge.gr.open` passes: F = 0 is what the RFC asks for there) |
| `gr-withdraw-stop` (FRR, under `restart`) | the speaker stops with `shutdown_mode = "withdraw"`, so the router drops what it must keep | `judge.gr.retained.*` |
| `slow-replay-baseline`, `retain-no-f-baseline`, `withdraw-stop-baseline` | none | nothing |
| `slow-replay-no-complete` (`no-complete-replay`, under `slow-replay`) | the controller never makes the late `CompleteReplay` call, so no End-of-RIB is sent (ADR-062) | `judge.gr.eor.*` |
| `gr-unexpected-f` (under `retain-no-f`) | the speaker with `forwarding_state_after_crash = "replay"`, which the scenario leaves out: F = 1 on a restarted process's first session | `judge.gr.open` |
| `gr-retain-stop` (FRR, under `withdraw-stop`) | the speaker stops with `retain`, so the router keeps what it must remove | `judge.gr.retained.*` |
| `host-loss-baseline` | none, under `host-loss` | nothing |
| `host-loss-fresh-state` (`--mutant host-loss-fresh-state:1`, under `host-loss`) | the new container gets a new, empty state directory: the restart marker kept on storage that does not outlive the host. The new process cannot tell that it restarted, so its OPEN has R = 0 | `judge.gr.open` |
| `host-loss-noisy` (`--mutant host-loss-noisy:1`, under `host-loss`) | the container is destroyed without silencing its side first, so the dying process's FIN or RST reaches the router: a process kill, not a host loss | `judge.host_loss` |

`speaker-outage` is also the case #283 asks for with Graceful Restart off:
without it the router removes everything when the speaker goes, and the
replay must bring back exactly the new table. A partition's `expiring`
routes are the same case inside a cut.

## Host loss (`host-loss`)

Killing ironbgpd (`speaker-outage`) leaves its kernel behind: the kernel
closes the process's connection, with a FIN or a RST, and the router learns
of the restart at once. A lost host closes nothing. `host-loss` takes the
host away instead (#283):

1. A table, and two routes per family with a lifetime of 20 s.
2. The speaker's side of the link is silenced (`tc` in the `netns` node:
   netem dropping everything leaving eth1; at XRd, BGP alone, as for the
   partitions), then its container is destroyed (`docker rm -f`), and what
   is left of its TCP connections in the namespace is aborted while nothing
   can leave (`ss -K`). The router's side is untouched: it keeps sending,
   to a host that has gone, until its Hold Timer expires.
3. While the host is down the controller withdraws two routes per family,
   the two lifetimes end, and a new route per family is wanted: it keeps
   its own desired set, independent of the daemon.
4. After the hold time plus 15 s the path comes back, then a new container,
   created from the old one's `docker inspect` (image, entrypoint,
   environment, labels, binds), in the same namespace and with the same
   state directory. Its ironbgpd finds the restart marker the first one
   left. The controller reconciles it from its desired set and, with
   `--graceful-restart`, calls `CompleteReplay`.
5. The runner reads the router's table until it holds exactly the desired
   set, then makes more changes.

The namespace stands for the host's NIC and the cable to a switch: the
router's link stays up, as it would behind a switch, so the router has only
its Hold Timer to go by. Its TCP state is wiped while the host is down, so
the new container's kernel knows nothing of the old connection, as after a
reboot; a segment the router sends on it then gets a RST.

**What the router must do** follows from RFC 4724 §4.2, re-read on
2026-12-16: the router "may or may not detect the termination of the TCP
session with the Restarting Speaker"; when it does not, it "MUST treat the
subsequent open connection from the peer as an indication of the termination
of the old TCP session". Here its Hold Timer detects it first: the
session ends in the router's NOTIFICATION, so the rules of `partition-long`
apply (the table in "What the router must do"). The new process "MUST set the
"Restart State" bit" (§4.1): the restart marker, on storage that outlived the
host, is how ironbgpd knows it restarted (#531).

**Verdicts** (besides the ones above, which hold unchanged):

| Verdict | Fails when |
|---|---|
| `judge.host_loss` | the loss was not a host's: the speaker sent a BGP message, a FIN or a RST between the loss and the path's return (`path_back_at`, taken just before the speaker's side is unsilenced; a killed process's kernel closes its connections, a lost host's does not), or from then on a BGP message or a FIN on a connection of the old host (only a RST may come: the empty namespace's kernel answers the router's retransmissions with one even before the new container is requested); the container was not replaced; or no session was up before the loss |
| `judge.recovery` | a milestone of the recovery timeline is missing or out of order (below). Never because an interval is long: no maximum is set yet (#283, #612) |

**The recovery timeline** (`judge.recovery`'s detail in `judge.json`) is
read at the receiver, as #283 asks:

| Milestone | Read from |
|---|---|
| `lost` | the harness: the speaker's side silenced, its container destroyed |
| `detected` | the earliest of: the router, polled every 0.5 s while the host is down, no longer reporting the session Established; the capture's router NOTIFICATION on the old session; the old connection's close; the new session's first OPEN (RFC 4724 §4.2). The first two are labelled as the router's Hold Timer when they come a Hold Time after the speaker's last message |
| `back` | the harness: the new container requested, just before `docker run` (`back_at`; the path came back a moment earlier, at `path_back_at`, which ends `judge.host_loss`'s silent window instead) |
| `started` | the new container's log: ironbgpd started |
| `dial` | the capture: the new session's first OPEN, and from which side |
| `established` | the capture: the first KEEPALIVE each way on the new session |
| `installed` | the router: the first read of its table that held exactly the desired set, no route stale (begun and finished times) |

Each interval between them is labelled by its cause: the router's Hold
Timer, the time the host was down (the scenario's choice), startup and the
controller's replay up to `CompleteReplay` (sessions held, ADR-019), the next
connection attempt, the handshake, and the initial update with End-of-RIB
and the router's installation. Whether the router retained or flushed the
routes meanwhile is given by the Graceful Restart rule that applies, and,
at FRR with Graceful Restart, by its table read during the outage. These
are one run's figures on a shared machine, not claims about ironbgpd.

## A corrected peer (`corrected-peer`)

#164 made the per-peer session retry after every teardown that is not an
operator's (a refused OPEN included): ADR-023's `IdleHoldTimer` waits 1 s,
doubling per restart after a short session up to 60 s, and stops only after
ten consecutive refusing Ceases (RFC 4486 §4), which a Bad Peer AS is not.
`corrected-peer` checks that from the router:

1. A table, the session up. The router's configuration makes it passive
   toward the speaker for the whole run (FRR `neighbor ... passive`, XR
   `session-open-mode passive-only`), so the router never dials: a session
   can come back only by the speaker's retry.
2. The router's OPEN is given the wrong AS (`local-as 64511 no-prepend
   replace-as`), which resets the session. The speaker must refuse it (RFC
   4271 §6.2: "If the Autonomous System field of the OPEN message is
   unacceptable, then the Error Subcode MUST be set to Bad Peer AS"), and
   retry. The controller makes changes meanwhile.
3. After 30 s the router is corrected. ironbgpd is neither restarted nor
   reconfigured, and no `StartPeer` is sent.
4. The runner waits up to 180 s (three times ADR-023's longest hold) for
   the session, then reads the router until it holds exactly the desired
   set, and makes more changes.

| Verdict | Fails when |
|---|---|
| `judge.corrected_peer.refused` | the precondition: the speaker refused fewer than two of the router's OPENs while it was wrong (no retry shown, or no refusal), or no misconfiguration was recorded |
| `judge.corrected_peer.recovered` | no session (an UPDATE or End-of-RIB from the speaker) began after the correction; it never had a KEEPALIVE each way, or had them later than the 180 s window; or the router never held exactly the desired set after it. Both verdicts' detail gives the refused attempts and the seconds between them (the retry's pace), and the time from the correction to the new session, to Established and to the table |

The controls sweep runs it twice: `corrected-peer-baseline`, which must
pass, and `no-retry` (`--mutant stop-restarts:3`), with the `lab-mutants`
ironbgpd arming three automatic restarts after its first Established
session ends and no more. With ADR-023's doubling hold the three are
refused within about the first 7 to 10 s of the 30 s the router is wrong
(twice that still fits), so `.refused` passes, and the corrected router is
never dialled again: the control must fail `judge.corrected_peer.recovered`.
It is caught by the missing recovery, not by a short refused phase: with
the recovery's checks disabled it is not caught
(`the_no_retry_control_fails_on_the_recovery_alone`).

## The router's maximum-prefix limit (`limits`)

What the blocks already in place go through when the controller's table
crosses the router's limit, and whether ironbgpd's own limit (ADR-093)
prevents it. `--scenario limits` runs these; `all` leaves them out. The
router's limit is 100 routes a family, a value made up for the lab. 80 IPv4 and
60 IPv6 blocks are in place (140 together, so a limit on both families at once
would show), then 40 more IPv4 blocks cross it.

| Scenario | The router at its limit | Then |
|---|---|---|
| `limit-warn` | logs | the 40 are withdrawn |
| `limit-teardown` | ends the session, with no time set for its return | the table stays too large for 150 s, the 40 are withdrawn, and the session is cleared at the router only if the table has not come back by itself |
| `limit-timer` | ends it for one minute (FRR and XR `restart 1`, Junos `idle-timeout 1`) | the same |
| `limit-discard` (XRd, vJunos), `limit-hide` (vJunos) | keeps the session and drops, or hides, the excess | 30 blocks are withdrawn, the controller announces its table again, and last the router asks for it (a soft clear inbound) |
| `limit-counts` | ends the session | 40 routes the import policy refuses, then one more it accepts: received routes over the limit, accepted ones below. Once for each limit statement the router has |
| `limit-own` | ends the session | ironbgpd with `max_originated_routes_v4`/`_v6` = 90: a replacement of 25 blocks announced before it is withdrawn, a burst, the last free place, one more, and the replacement again in halves that fit |

| Verdict | Fails when |
|---|---|
| `judge.limit.router` | the session ends where the router was to keep it, or a block in place is lost at any reading; or, where it was to end: no Cease/1 (RFC 4486 §4) from the router, routes left after it that RFC 4271 §8.2.2 has it remove (or not kept, stale, where RFC 8538 §4 has it keep them), or a session back sooner than the router's documentation says |
| `judge.limit.recovery` | with the table below the limit again, the router does not come back to exactly the controller's table, or comes back without the operator's action its documentation asks for |
| `judge.limit.visible` | ironbgpd's log at its default level does not name the router's reason, or `/metrics` does not count the session as ended by a NOTIFICATION |
| `judge.limit.counts` | a statement counts other routes than documented |
| `judge.limit.own` | a call past ironbgpd's limit is not refused with `RESOURCE_EXHAUSTED` and `OriginationLimitExceeded`, or changes anything; one that fits is refused; or the session ends |

What the three routers do, by their documentation, which the scenarios hold
them to ([FRR](https://docs.frrouting.org/en/stable-10.4/bgp.html),
[IOS XR](https://www.cisco.com/c/en/us/td/docs/iosxr/cisco8000/bgp/72x/b-bgp-cg-8k-72x/implementing-bgp.html),
[Junos](https://www.juniper.net/documentation/us/en/software/junos/cli-reference/topics/ref/statement/prefix-limit-edit-protocols-bgp.html)):

| | FRR | IOS XR | Junos |
|---|---|---|---|
| Default action | ends the session | ends the session | logs |
| After it ends the session, with no time set | down until `clear bgp` | down until `clear bgp` | lets it back at once: it flaps while the table is too large, and recovers by itself |
| With a time set | back after it, ended again while the table is too large | the same | the same |
| Keeping the session and refusing the excess | no such action | `discard-extra-paths` | `drop-excess`, `hide-excess` |
| Counts | accepted routes; with `force`, refused ones too | accepted routes ([draft-sas-idr-maxprefix-inbound-05](https://www.ietf.org/archive/id/draft-sas-idr-maxprefix-inbound-05.txt); Cisco's guide says "received") | `prefix-limit` received, `accepted-prefix-limit` accepted |
| Per address family | yes | yes | yes |

Three things the documentation leaves out:

- **The limit is per family, the teardown is not**: an IPv4 burst takes the
  IPv6 blocks down too.
- **A discarded block does not come back when there is room again**, nor when
  the controller announces it again: ironbgpd already sent it, and sends an
  unchanged route again only when asked (ROUTE-REFRESH, RFC 2918). A soft clear
  inbound at the router brought it back.
- **FRR's `force` counts refused routes but looks at the count only when an
  accepted one arrives.**

With `--graceful-restart`, a router that exchanged RFC 8538's "N" bit may send
the Cease inside a Hard Reset, as §5.1 suggests; the blocks then go as without
Graceful Restart. FRR and Junos do. `judge.limit.visible` then holds ironbgpd to
naming the reason the Hard Reset carries.

`just lab-judge-controls --scenario limits` runs the negative controls:

| Control | Defect | Must fail |
|---|---|---|
| `limit-baseline`, `own-baseline` | none, under `limit-teardown` and `limit-own` | nothing |
| `no-router-limit` (`--mutant router-limit:1`, under `limit-teardown`) | the router has no limit | `judge.limit.router` |
| `warn-ends-session`, `discard-ends-session` (`--mutant router-limit:2`, under `limit-warn` and `limit-discard`) | the router ends the session where it should keep it | `judge.limit.router` |
| `never-below` (`--mutant limit-no-withdraw:1`, under `limit-timer`) | the controller never withdraws the excess | `judge.limit.recovery` |
| `no-own-limit` (`--mutant no-own-limit:1`, under `limit-own`) | ironbgpd without `max_originated_routes_*` | `judge.limit.own` |

What to set: [the operator guide](../../docs/src/operator-guide.md#the-api-driven-origination-profile).

## Running it

Requirements as for the other labs (`../README.md`, "Running it"): Linux,
Docker, containerlab, Rust. Nothing else: tshark runs from the lab's pinned
netshoot image.

```sh
just lab-judge                              # the low-pressure scenario
just lab-judge --scenario all               # every scenario, one deployment each
just lab-judge --scenario load --routes 200000
just lab-judge --scenario flips,restart --latency-limit 90
just lab-judge --scenario limits            # the router's maximum-prefix limit
just lab-judge-controls                     # baseline, then each negative control
```

Each run writes `$IRONBGP_LAB_OUT/<name>` (default
`$TMPDIR/ironbgp-lab/<name>`) and prints each assertion, then `PASS` or
`FAIL` and the failures. The exit status is 0 only if every scenario passed.

## Reading a result

- `record.json`: the summary that is kept
  ([the record](../README.md#the-record)).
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
`partition-short` three times, and `corrected-peer` twice. Each baseline must pass; each control must fail the named verdict in **both** families, and
that verdict must have run, and nothing but judge verdicts may fail
(`control_case`): a control whose router read or capture failed would fail
its verdict for that reason alone, so it does not count.

| Control | Defect | Must fail |
|---|---|---|
| `drop` (`--mutant drop:3`) | the driver records every announcement of every 3rd prefix per family and never sends it | `judge.rib.set.ipv4`, `judge.rib.set.ipv6` |
| `community` (`--mutant community:3`) | every announcement of every 3rd prefix per family is sent with an extra community 64496:13 | `judge.rib.attrs.*` |
| `delay` (`--mutant delay:4`) | every request for every 4th prefix per family is sent the latency limit plus 5 s after its recorded time | `judge.latency.wire.*` |
| `duplicate` (`--mutant duplicate-updates:2`) | ironbgpd built with the `lab-mutants` feature sends every 2nd UPDATE twice | `judge.churn.*` |
| `flap-baseline` | none, under `flap` | nothing |
| `withdrawal-lost-before-reset` (`--mutant drop-withdrawals:2`, under `flap`) | the `lab-mutants` ironbgpd sends a KEEPALIVE in place of its first two withdrawal-only UPDATEs: the withdrawals that `flap` makes more than the withdrawal limit before its reset | `judge.latency.wire.*`, while `judge.rib.set.*`, `judge.wire.set.*` and `judge.last_intent.*` pass: the reset hid the loss from every end state |
| `reconcile-resent` (`--mutant duplicate-updates:2`, under `controller-restart`) | the `lab-mutants` ironbgpd sends every 2nd UPDATE twice, as a daemon that turned the new controller's resent table into UPDATEs would | `judge.churn.*` |
| `partition-short-baseline` | none, under `partition-short` | nothing |
| `partition-noop` (`--mutant partition-noop:1`, under `partition-short`) | the lab records the cut but leaves the link up | `judge.partition` |
| `partition-overrun` (`--mutant partition-overrun:1`, under `partition-short`) | the cut lasts the hold time plus 15 s, so the session the scenario expects to survive is lost | `judge.sessions` |
| `corrected-peer-baseline` | none, under `corrected-peer` | nothing |
| `no-retry` (`--mutant stop-restarts:3`, under `corrected-peer`) | the `lab-mutants` ironbgpd, once its session has been Established, arms three more automatic restarts (all refused while the router is wrong) and no later one: the retry #164 added, gone | `judge.corrected_peer.recovered` |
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
| `topology.clab.yml` | the topology; every value can be overridden from the environment. `IRONBGP_LAB_SPEAKER_STATE` (the speaker's state directory on the host) has no default: the runner sets it; set it yourself to deploy by hand |
| `router/frr.conf` | FRR: accept all from the speaker except the refused ranges, `soft-reconfiguration inbound`, `bgp no-rib` |
| `speaker/entrypoint.sh` | addresses eth1 (`ip addr replace`: a new container finds the addresses there), runs ironbgpd and starts it again when it exits, logging each start |
| `capture.sh` | tcpdump of eth1 with a 64 MiB buffer; SIGTERM stops it cleanly so it reports its drops |
| `tools/ironbgp-lab/src/judge/` | model (ledger and expected routes), wire (tshark), rib (FRR), checks (the verdicts), driver, scenarios, run |

Not in CI, like the other labs. The XRd version of this judge (XRd's BMP
stream, RFC 7854 and RFC 9069 Loc-RIB, plus RIB and CEF counts) is
[`../xrd-judge`](../xrd-judge/README.md); the Juniper
vJunos-router version is [`../vjunos-judge`](../vjunos-judge/README.md).
