## 2026-12-02 (docs: reconcile READMEs, rustdoc and RFC.md files with the code — issues #74, #78, #83, #94, #113, #121, #259)

Documentation only; no library or daemon behaviour changed. Each claim was
checked against the current code, and coverage claims against the RFC text.

- `pathvector-client`: the README's Rust examples are now compiled as
  doctests (three did not compile). The service list, method table,
  `DaemonClient` bounds, `peer_gr_restart_time` (RFC 4724 §3, §4.2), the
  attributes `Route` carries, and watch-stream semantics are corrected.
- `pathvector-policy`: evaluation stops at the first Accept or Reject; a
  matching Next term keeps its changes. Prefix lists test the whole range
  against the union of entries. New doctests prove both. RFC.md no longer
  cites a nonexistent `BlackholeCondition` or test names.
- `pathvector-rib`: RFC.md cites real files and tests; step 9 (route age)
  and step 6 (MED neighbour AS, #70) are marked partial. The README states
  what callers must validate before selection, and that steps 1 and 8 are
  implemented through the `NextHopOracle`.
- `pathvector-rpki`: RFC.md marks timer and reconnect handling partial
  (#93), records the duplicate-announcement and Error Report gaps (#92,
  #229), and corrects the ASPA citation (RFC 9582 is the ROA profile).
- `pathvector-types`: documents raw versus validated representations,
  NO_EXPORT / NO_EXPORT_SUBCONFED per RFC 1997, `Asn::PUBLIC_MAX` as a
  threshold (RFC 5398), and the extended-community layout (RFC 4360, 7153).
- `pathvectord`: the README no longer says malformed attributes reset the
  session, lists the real gRPC services (no WatchService; RpkiService
  added), and documents `local_ipv6`, `cluster_id` and `is_rr_client`.
  RFC.md's collision rows and session RFC.md's RFC 9234 rows no longer list
  fixed gaps.
- `README.md`: the Docker example named peers by host name, which the
  daemon rejects ("invalid IP address syntax"); it now uses fixed addresses.
