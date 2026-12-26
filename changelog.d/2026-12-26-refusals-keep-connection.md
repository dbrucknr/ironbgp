## 2026-12-26 (ironbgpd: refused management requests no longer cost the connection — issue #793)

When more changes of a kind were in progress than the daemon works on at once (64 single withdrawals, for example),
the excess is refused with `ABORTED`, to be sent again. A refusal could overtake the message of the request it
answered. The HTTP/2 library counted each such message against the connection, and after some 2,300 it closed the
connection as a flood (`too_many_data_frames`). Every call in progress on it then failed with a transport error, and
the client could not tell which had been applied.

The daemon now reads and discards a refused request's message, for at most 1 s and 16 KiB, before it answers. A message that comes
later is still counted.

**Tests:** `a_client_refused_thousands_of_times_keeps_its_connection` sends 4,000 changes over one connection, each
message only after the daemon has counted the refusal, and fails without the fix with the library's own error.
`a_refusal_does_not_wait_for_ever_for_the_message` covers a message that never comes.
