## 2026-12-20 (ironbgp-session: a received NOTIFICATION keeps an unregistered Hold Timer Expired or FSM Error subcode; NOTIFICATION codes and path attribute flags pinned to the IANA registries; the max-prefix latch and confederation RR stripping tested)

The NOTIFICATION codes and subcodes were tested only by round trips, and
decode mirrors encode, so a variant given the wrong number would still pass.
The rows the RFC tables marked "wire value untested" or "untested" now cite
tests. One defect the new tests found is fixed; nothing else in production
code changed.

- `ironbgp-session`: every NOTIFICATION variant is compared with a table
  typed in by hand from the IANA "BGP Error (Notification) Codes" registry and
  its subcode registries (RFC 4271 §4.5, RFC 4486, RFC 5492, RFC 6608,
  RFC 8538, RFC 9234, RFC 9384, RFC 9687): 36 (code, subcode) pairs, sent as
  exactly those octets and read back as the variant. Values with no variant
  (unassigned, deprecated or reserved subcodes, codes 7 and 9, unassigned
  codes) are kept in `Unknown` and re-encoded unchanged; Send Hold Timer
  Expired ignores its subcode, as RFC 9687 §6 says.
- Fixed: a received Hold Timer Expired with a non-zero subcode, or an FSM
  Error with a subcode RFC 6608 does not register (4 to 255), was read as
  subcode 0, against `NotificationError`'s promise to keep unlisted values,
  so the log's `error_subcode` and a re-encoding showed 0 instead of what the
  peer sent. Both are now `NotificationError::Unknown` with the peer's code
  and subcode (named "Hold Timer Expired/Unknown" and so on). Nothing reacts
  to them differently: the RFC 4486 §4 retry bound and Graceful Restart
  retention treat them as they treat subcode 0. Send Hold Timer Expired
  still ignores its subcode (RFC 9687 §6, "not used").
  `unassigned_hold_timer_and_fsm_subcodes_are_kept_as_received` failed before
  the fix (`left: (4, 0)`, `right: (4, 1)`);
  `an_unregistered_hold_timer_or_fsm_subcode_refuses_retry_as_subcode_0_does`
  and `received_hold_timer_expired_is_handled_alike_whatever_its_subcode`
  check that the reactions are unchanged.
- `ironbgp-session`: each of the 18 path attribute variants the encoder writes
  is checked as exact octets (Attribute Flags, Type Code, length, value)
  against the IANA "BGP Path Attributes" registry and the flags each RFC
  defines, and those octets are read back as the attribute.
- `ironbgpd`: RFC 4486 §4. An UPDATE-error reset, which otherwise reconnects,
  queued behind the over-limit UPDATE on both batch paths, with and without
  the RFC 8538 "N" bit, does not bring a latched session back.
- `ironbgpd`: ORIGINATOR_ID and CLUSTER_LIST are left out toward a
  `ConfedMember` peer for IPv4 and IPv6 routes, while LOCAL_PREF and MED are
  still sent (RFC 4456 §8, RFC 5065 §4 and §5.2). A peer is a
  route-reflector client only when configured as one (RFC 4456 §11), and
  the `CLUSTER_ID` defaults to the BGP Identifier (§7).
