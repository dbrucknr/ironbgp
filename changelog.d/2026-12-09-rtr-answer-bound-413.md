## 2026-12-09 (pathvector-rpki, pathvectord: an RTR answer may stage at most `max_answer_records` records — issue #413, ADR-077)

An RTR cache that kept sending distinct Prefix PDUs and never sent End of
Data grew the client's staged records, and its memory, without limit: the
response deadline (ADR-029) bounds silence, and every PDU is progress. One
answer may now stage at most `RtrConfig::max_answer_records` records (the
distinct records of a full load, or the distinct records an update mentions;
default 2 000 000, about 1.9 times the 1 045 005 unique VRPs the global RPKI
held on 2026-12-09). `pathvectord` sets it with `[daemon.rpki]
max_answer_records`. The record past the bound refuses the answer: the client
sends Error Report 1 "Internal Error" with no PDU copied (RFC 8210 §12: "ran
out of memory"; §5.11: a generic error's Erroneous PDU field "MUST be empty")
and drops the session. Nothing of that answer is published. The completed
data and its serial stay, and still expire at the deadline their own End of
Data set (§6). `status().last_error` names the bound. A staged record
measured about 223 bytes in a full load and 69 in an update (release build,
x86_64 Linux), so the default bounds an answer in flight at about 450 MB.

Tests: `regression_tests/answer_bound.rs` (a full load and an update past the
bound are refused, and the update's refusal does not extend the data's expiry;
an answer of exactly the bound commits; a record repeated in an update counts
once) and `config::tests::rpki_answer_bound_defaults_and_refuses_zero`.
