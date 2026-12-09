## 2026-12-09 (pathvector-session: a NOTIFICATION received in OpenSent is answered with an FSM Error — issue #391)

RFC 4271 §8.2.2 tells two received NOTIFICATIONs apart in OpenSent. A
version error (Event 24, `NotifMsgVerErr`) drops the connection and goes
Idle with no reply. Any other NOTIFICATION (Event 25, `NotifMsg`) is one of
"any other event (Events 9, 11-13, 20, 25-28)", to which the local system
"sends the NOTIFICATION with the Error Code Finite State Machine Error".
The session closed on both without a reply, on its own connection and on a
collision candidate that had our OPEN. It now sends FSM Error, RFC 6608 §4
subcode 1 ("Receive Unexpected Message in OpenSent State"), Data 3, for
Event 25, and still nothing for Event 24. OpenConfirm and Established send
nothing for either, as before. RFC 4271 §6.4 bars only reporting an error
in the received NOTIFICATION, so a malformed one still gets no reply. The
peer closes after its NOTIFICATION, so in practice the reply is seldom read.

`fsm/notification_received_tests.rs` covers every state that can read a
NOTIFICATION; `open_sent_answers_a_notification_by_its_rfc_4271_event` and
`candidate_that_sends_a_notification_in_place_of_its_open` check the bytes
on a real connection. The Event 25 tests fail without the fix; the Event 24
tests fail when a version error is treated as Event 25.
