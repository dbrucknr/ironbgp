## 2026-12-15 (ironbgpd tests: BLACKHOLE blocks through the replay, backpressure, refresh and unblock)

Two tests from an independent audit of main a85f465c; no behaviour changes.
`daemon::replay_end_of_rib_tests::each_end_of_rib_follows_the_live_blackhole_set_under_backpressure_and_refresh`
originates eight IPv4 /32 and eight IPv6 /128 BLACKHOLE blocks to a peer that
reads one UPDATE at a time, withdraws three of each while the queue is full,
completes a replay the timeout released, and asks for a ROUTE-REFRESH in both
families, with no `advertisement_interval` and with 30 s. Each family's
End-of-RIB must follow exactly the five blocks still originated (RFC 4724 §4,
§4.2; ADR-062), once; every announcement must carry BLACKHOLE (RFC 7999 §5),
read from the encoded bytes by a parser of its own; and no UPDATE may pass
4,096 octets (RFC 4271 §4). Against the binary,
`replay_gate::blackhole_host_routes_are_blocked_unblocked_and_blocked_again_on_one_session`
blocks an IPv4 and an IPv6 host over gRPC, unblocks both and blocks one again
on the same session. Negative controls: `EndOfRibAtTimeout`,
`EndOfRibIgnoresBarrier`, and two new mutants, `CommunitiesNotSent` and
`Ipv4OriginatedWithdrawalIgnored`.
