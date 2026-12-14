## 2026-12-14 (ironbgpd: a selection step's budget is spent on selection only — issue #570)

After a restart, the RFC 4724 §4.1 selection of deferred prefixes runs in bounded
steps of at most `SELECTION_STEP_PREFIXES` prefixes. `step_selection` charged that
budget before it knew whether IPv4 had a prefix pending, so a scan of an empty (or
already released) IPv4 set cost one prefix. At a budget of one, every step was spent
that way and IPv6 was never selected, nor sent with its End-of-RIB. The production
budget of 4,096 hid it, and the budget can be changed only in tests, so no deployment
was affected; but the design requires correctness at any bound of at least one.

The budget now counts prefixes actually selected. The randomized model of the
deferral now covers IPv6 as well as IPv4: both families mixed (including one UPDATE
that carries both) or one family empty, per-family End-of-RIB release, the timer,
withdrawals and peer loss, at step budgets of one to four. It derives each family's
gate from the RFC clause, checks that a deferred family has nothing selected,
programmed or sent, that a released family finishes within a number of steps bounded
by the budget, and that the final Loc-RIB, FIB and the table a peer is sent equal
selection over the Adj-RIBs-In. Tests: `ipv6_selection_progresses_at_a_budget_of_one_with_ipv4_empty`,
`both_families_are_selected_one_prefix_per_hold_at_a_budget_of_one`,
`deferred_selection_matches_the_model`, and the negative controls under the mutant
`EmptyFamilyChargesStep` (the code before the fix), which the fixed-seed randomized
model finds as well as the hand-written cases.
