# ceos-multihop: eBGP multihop and GTSM against a router two hops away

Issue #338, [ADR-065](../../DECISIONS.md#adr-065--a-sessions-ttl-is-per-peer-ebgp-defaults-to-one-hop-gtsm-is-opt-in).
The speaker and an Arista cEOS router peer across `mid`, a Linux router that
forwards between them and decrements the TTL, over IPv4 and IPv6:

```text
speaker 198.51.100.2/24  --eth1--  mid  --eth2--  router (cEOS) 203.0.113.1/24
        2001:db8:100::2/64         .1 / .2        2001:db8:400::1/64
        AS 64496                                  AS 64497
```

| Case | Speaker | Router | Expected | What it shows |
|---|---|---|---|---|
| `multihop` | `ebgp_multihop = 2` | `ebgp-multihop 2` | both sessions Established | the setting reaches a peer two hops away |
| `default` | nothing | `ebgp-multihop 2` | neither Established | control: the eBGP default is TTL 1, which dies at `mid` |
| `gtsm` | `ttl_security_hops = 2` | `ttl maximum-hops 2` (plus `ebgp-multihop 2`, which EOS needs for a peer off its connected subnets) | both Established | GTSM: the speaker sends at 255 and accepts 254 |
| `gtsm-one-hop` | `ttl_security_hops = 1` | `ttl maximum-hops 2` | neither Established | control: the speaker's kernel drops the router's packets, which arrive at 254 |
| `half` | `ebgp_multihop = 2` on the IPv4 peer only | `ebgp-multihop 2` | IPv4 Established, IPv6 never | control for the runner: a one-family success must not be judged `down` |

```sh
lab/ceos-multihop/run.sh <ironbgpd image> <cEOS image> [<evidence dir>]
```

builds nothing: give it an image built as in [`../README.md`](../README.md). It
deploys each case in turn, waits up to `IRONBGP_LAB_WAIT` seconds (180) for the
router to report both sessions Established, records the router's neighbor
detail, the speaker's log and `TCPMinTTLDrop` counter, and `mid`'s ICMP Time
Exceeded count, and destroys the lab. Each family is judged on its own: a
control passes only if the router's BGP answered and neither session was
Established at any observation, so a regression in one family fails it. `half`
checks that judgment. A deploy or router that never answered is a failure. The
exit status is 0 only if every case met its expectation.

The router's view is the verdict because it is independent of the daemon under
test. The counters say why a control failed: `mid` sending Time Exceeded in
`default`, the speaker's `TCPMinTTLDrop` rising in `gtsm-one-hop`.
