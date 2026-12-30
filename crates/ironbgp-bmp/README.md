# ironbgp-bmp

A BGP Monitoring Protocol (BMP, [RFC 7854](https://www.rfc-editor.org/rfc/rfc7854))
monitoring station for the ironbgp ecosystem.

A router connects to the station and streams its BGP state; the station decodes
the stream and rebuilds, for every monitored peer, the RIBs the router reports:
the pre-policy Adj-RIB-In above all, and the post-policy Adj-RIB-In, the
Adj-RIB-Out ([RFC 8671](https://www.rfc-editor.org/rfc/rfc8671)) and the Loc-RIB
([RFC 9069](https://www.rfc-editor.org/rfc/rfc9069)) when the router sends them.

The station only receives and never writes to a router. The `encode` module is
the other direction: the messages a router sends about its sessions, which
`ironbgpd` uses to report to stations. It has no Route Monitoring yet (#335).

---

## What is BMP?

BMP lets a router stream its BGP state to an external collector without the
collector taking part in any BGP session. The collector is the BMP *monitoring
station*; the router is the *monitored router*.

The station is passive: it receives routes and peer events but never sends
routes or influences routing, so it is safe to run alongside a live network.

BMP is used for:
- **Route visibility**: every route a router receives, including ones its
  import policy rejects (pre-policy Adj-RIB-In)
- **Monitoring**: route flaps, peer drops, unexpected prefix changes
- **Archiving**: a history of routing table changes for compliance or
  post-incident analysis

| Message | What the station does with it |
|---|---|
| Initiation | Records the router's sysName, sysDescr and strings |
| Peer Up | Starts tracking a peer; its OPENs decide how its UPDATEs are read |
| Route Monitoring | Applies the UPDATE to the peer's view for its L (policy) and O (direction) flags |
| Statistics Report | Decodes counters and gauges; keeps the latest per peer |
| Peer Down | Drops the peer and every route it had |
| Route Mirroring | Reports the mirrored PDUs; changes no view |
| Termination | Closes the session |

---

## Usage

```rust
use ironbgp_bmp::{Station, StationConfig};
use tokio::net::TcpListener;

let station = Station::new(StationConfig {
    // RFC 7854 §11: configure which routers may connect.
    allowed_routers: Some(vec!["192.0.2.1".parse().unwrap()]),
    ..StationConfig::default()
});
let listener = TcpListener::bind("0.0.0.0:11019").await?;
let serving = station.clone();
tokio::spawn(async move { serving.serve(listener).await });

// Later: read a router's views.
for router in station.routers() {
    station.with_router(router, |monitor| {
        for (peer, state) in monitor.peers() {
            if let Some(rib) = state.adj_rib_in() {
                println!("{peer:?}: {} IPv4, {} IPv6 routes", rib.v4.len(), rib.v6.len());
            }
        }
    });
}
```

`Station::with_events` also delivers every event (peer up/down, routes changed,
End-of-RIB, statistics, anomalies) on a channel.

The layers are usable on their own: `message` decodes BMP messages, `codec` frames
a TCP stream, and `RouterMonitor` holds one session's state with no I/O.

A runnable station that prints events and view sizes:

```sh
cargo run -p ironbgp-bmp --example bmp_station -- 0.0.0.0:11019
```

---

## Behaviour worth knowing

- **Views show what the router reported, decoded.** The station applies no
  import policy and no rule meant for the router itself (a `LOCAL_PREF` from an
  eBGP peer stays in the pre-policy Adj-RIB-In). It is not a byte-exact
  record: the UPDATE goes through the session codec, which applies RFC 7606
  error handling (malformed attributes discarded, treat-as-withdraw), merges
  `AS4_PATH` into `AS_PATH`, and treats AS 0 and `AS_SET` as withdraw, before
  the route is stored. Route Monitoring itself may be state-compressed by the
  router (RFC 7854 §5); Route Mirroring is the message for exact copies.
- **Self-originated routes in the pre-policy Adj-RIB-Out are marked.** There, and
  only there, a mandatory attribute the router doesn't know yet is sent zero or
  empty (RFC 8671 §5.2). The route is kept with `peer_type` `Local` and, for an
  empty next hop, no next hop.
- **ADD-PATH Route Monitoring is refused, not misread.** The session codec cannot
  read Path Identifiers, so UPDATEs in a direction where ADD-PATH is in use are
  reported as `Anomaly::AddPathUnsupported`. The check is per direction, not
  per family: ADD-PATH for one family refuses that direction's UPDATEs for all
  families. GoBGP's Loc-RIB stream is one such case.
- **A view that may be stale says so.** If an UPDATE cannot be read in full (it
  does not decode, or has an error a BGP speaker resets the session for), the
  view may keep a route the router withdrew. `RibView::out_of_sync` reports it
  and `Event::ViewOutOfSync` is sent once; a malformed Peer Up, Peer Down or
  Route Monitoring message marks the whole router (`RouterMonitor::out_of_sync`).
  BMP cannot ask for a RIB again: a new Peer Up for the peer, or reconnecting
  the session, gives a fresh view.
- **A router can leave a route in without a sign of it.** FRR 10.7.1 sends no
  withdrawal for a route its import policy had rejected, nor for the Loc-RIB
  routes of a neighbor whose session ended, so those stay in the view; nor does
  it send the `LOCAL_PREF` of a post-policy or Loc-RIB route. The
  [capture notes](tests/fixtures/README.md) list each case with its clause.
- **State lasts as long as the session.** When a router disconnects, its views
  are dropped; on reconnect it re-sends a Peer Up and a full dump for every peer.
- **Only IPv4 and IPv6 unicast** are stored; other families are counted.

---

## Why a separate crate?

A monitoring station needs no path selection, policy or session management, only
the BGP message codec and RIB tables. Keeping BMP separate means operators who run
only `ironbgpd` do not build it, and the station can be embedded in log
aggregators or monitoring systems.

---

## RFC compliance

See [RFC.md](RFC.md) for every requirement, its status and the test that proves it.

| RFC | Title | Status |
|---|---|---|
| [RFC 7854](https://www.rfc-editor.org/rfc/rfc7854) | BGP Monitoring Protocol (BMP) | ⚠️ Receiver; passive only |
| [RFC 8671](https://www.rfc-editor.org/rfc/rfc8671) | Adj-RIB-Out in BMP | ✅ Received |
| [RFC 9069](https://www.rfc-editor.org/rfc/rfc9069) | Local RIB in BMP | ✅ Received |
| [RFC 9736](https://www.rfc-editor.org/rfc/rfc9736) | BMP Peer Up Message Namespace | ✅ |

---

## License

MIT
