## 2026-12-20 (ironbgp-e2e: End-of-RIB, Graceful Restart and ROUTE-REFRESH tests check what the peer saw)

Eight end-to-end tests passed whether or not the promise they named was kept: most waited a few
seconds and checked that the session was still Established. They now read GoBGP's own record of the
session, with the expected value taken from the RFC.

- `eor_on_empty_rib_does_not_cause_session_reset`, `eor_after_full_table_dump_does_not_cause_session_reset`:
  GoBGP received End-of-RIB for both families and exactly the expected
  number of UPDATEs, and the session was not reset (RFC 4724 §4).
- `gr_r_bit_set_in_open_when_restarting`, `gr_r_bit_not_set_in_open_when_not_restarting`: the exact
  Restart Flags GoBGP received, R and N (RFC 4724 §3, §4.2; RFC 8538 §2).
- `no_gr_gobgp_drops_our_routes_when_the_session_is_lost` (was
  `no_gr_gobgp_withdraws_routes_immediately_on_session_loss`): ironbgpd's capability names no family,
  and after a SIGKILL GoBGP drops our routes (RFC 4724 §4.2).
- `gr_phase2_clean_disconnect_flushes_routes_immediately`, `gr_phase2_rfc8538_hard_reset_bypasses_gr_window`:
  the peer advertises a 120 s Restart Time, the routes still go within 15 s, and the session ended
  with the Cease subcode under test (RFC 4724 §4; RFC 8538 §3.2).
- `soft_reset_triggers_readvertisement_and_session_survives`: GoBGP received the ROUTE-REFRESH and
  sent UPDATEs for it, in the same session (RFC 2918 §4).
