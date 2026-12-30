# Project instructions

## Engineering principles

Read [ENGINEERING_PRINCIPLES.md](ENGINEERING_PRINCIPLES.md) before planning
changes. Apply its guidance on state ownership, recovery, independent test
oracles, and evidence. Keep deployment claims and remaining gates in
`PRODUCTION_READINESS.md`; record durable design decisions in `DECISIONS.md`.

Before writing or reviewing a test that involves time, concurrency, a peer, a
port or a negative control, read the matching
[lessons in TESTING.md](TESTING.md#lessons): the mistakes this project's tests
actually made, and how to check for each. A table there says which ones apply.

## Keep callers' business logic out

ironbgp is a general, RFC-compliant BGP system. **Nothing of the business logic
of a program that drives it may enter the daemon, its API, its client or their
defaults.** Read [the principle](ENGINEERING_PRINCIPLES.md#keep-the-daemon-independent-of-what-drives-it)
before a change that such a program prompted, and check it when reviewing one:

1. The issue or PR states the need in BGP terms, without the program's concepts.
2. The change makes sense to an operator who has never heard of that program.
3. It keeps every RFC requirement under a load that never pauses, and a test
   shows it when the change is about order, priority or a limit.
4. Names, comments, errors and API text use BGP's words, and each limit says
   what it comes from.

If one of these fails, the change belongs in the calling program.

## When to open an issue

Reviews and fixes keep finding work that's out of scope. Put each finding in
the first place below that fits:

1. **Fix it in the current PR** if it is small and within the PR's scope,
   including a finding from that PR's own review.
2. **Comment on an existing issue** if one already covers it. Search open and
   recently closed issues first (`gh issue list --search ...`).
3. **Open a new issue** only for:
   - a defect in current behavior;
   - an RFC violation in behavior the project supports;
   - a gate or blocker listed in `PRODUCTION_READINESS.md` or the deployment
     profile.

   State which of these it is in the issue body, and give it a priority.
4. **Otherwise, don't open a new issue.** Record the idea in the PR
   description or, if it should outlive the PR, as a line in its area's
   umbrella issue (#667 metrics, #668 management API, #669 test tooling).

When a PR closes an issue, also close or update the issues it makes obsolete.
Don't open an issue only to note that a follow-up is possible.

## Link work to its issue

An issue tells the truth only if the work done on it is recorded there. In a
triage on 2026-12-21, 21 of 126 open issues were partly done and none of them
said so, because no PR had named them.

- **Before starting**, search open and recently closed issues for the area
  (`gh issue list --search ...`, then read the likely ones). Work that changes
  behaviour should have an issue, or a line in an umbrella issue.
- **Every PR names its issues** in the description, one per line:
  - `Closes #N` when the PR finishes the issue, so it closes on merge;
  - `Part of #N` when it does only some of it. When it merges, comment on the
    issue with what is now done and what is left;
  - `No issue:` and a reason, for changes with nothing to track, such as typos
    or CI housekeeping.
- **Check the issues a change touches.** A fix often settles, overtakes or
  changes the priority of an issue next to it. Close or update those issues in
  the same PR, with a sentence saying why.
- **Keep the title's priority (`[P1]`, `[P2]`, `[P3]`) and the body's
  priority the same.** Change both, and say why in a comment.

## Tests that come with a change

- **A bug fix includes a regression test that fails without the fix.** Run
  it against the code before the fix, or against the fix reverted, and say in
  the PR description that you did. If the defect can't be reproduced in a
  test, explain why in the PR.
- **A new check needs a negative control.** For each important verdict,
  break the code it protects (a mutant, a reverted line, a disabled step) and
  confirm the test fails. Name the controls in the PR description.
- **Test failure handling, not only the happy path.** When a change adds or
  alters how the daemon reacts to an error (I/O failure, a closed channel, a
  misbehaving peer, malformed input, a timeout, cancellation), add a test that
  drives that path and checks the intended reaction.
- **Derive expected results independently** of the implementation, from the
  RFC, the design record or a model, as described in
  [ENGINEERING_PRINCIPLES.md](ENGINEERING_PRINCIPLES.md).

Coverage numbers are a pointer to untested code, not evidence on their own.
Lines that can't be reached, or that need privileges CI lacks, should be
explained rather than covered by contrived tests.

## Changelog entries go in `changelog.d/`

Never add an entry to `CHANGELOG.md` directly. Create a new file,
`changelog.d/YYYY-MM-DD-short-slug.md`, starting with its `## ` heading — see
`changelog.d/README.md`. Direct edits make open PRs conflict with each other
and re-run CI. If a branch already edits `CHANGELOG.md`, move its entry into a
fragment the next time it syncs with `main`.

## Overlapping changes

Each PR is reviewed and tested on its own, so a bug in how two PRs interact can
pass both. When open PRs change the same state, test them together before any
of them merges.

1. **Use a combined branch when PRs overlap.** This applies when two or more
   open PRs change the same state: Adj-RIB-Out and outbound sending, MRAI, the
   Loc-RIB, or restart and recovery.
   - Merge them by merge commit into a throwaway branch (`integ/<topic>-<date>`)
     made from current `main`.
   - Run full CI there with `gh workflow run CI --ref <branch>`, and run the
     system model (`system_model_tests.rs`).
   - None of them merges to `main` until that combined run passes.
   - Each PR is still reviewed on its own, and the combined branch is never
     merged itself.
2. **Stack a PR on the one it builds on.** If PR B needs PR A, base B on A's
   branch rather than on `main`, and say so in B's description. Review stays
   small, and the merge order is explicit. CI runs on B against A's branch, and
   again when B's base changes; merge B only after that second run
   (`Base changed / ...`) passes.
3. **One agent or contributor owns each area at a time.** Parallel work should
   go to different areas. Changes in one area then arrive as a stack that has
   already been tested together, instead of as parallel PRs that conflict.

## RFC-governed behavior: implementation and testing discipline

This project implements BGP and related protocols across many RFCs
(4271, 4724, 7606, 9234, 5492, 6793, 6396, and more — see
`RFC_REQUIREMENTS.md`). A systematic clause-by-clause audit (`RFC_AUDIT.md`)
found multiple real, previously-undetected bugs in code that had passing
tests and looked correct — including cases where a test's own name cited
the correct RFC while asserting behavior that RFC actually prohibits. The
root cause in nearly every case: the implementation and its test were
derived from memory or from a plausible-sounding mental model of the
protocol, not from an independent, fresh read of the primary RFC text.

When implementing or modifying BGP wire-format or protocol-error-handling
behavior governed by an RFC:

1. **Fetch and read the specific RFC section directly** (e.g. via
   `curl https://www.rfc-editor.org/rfc/rfcNNNN.txt`) before writing code
   or tests. Do not rely on trained-in memory of "how BGP generally
   works" — quote the actual clause being implemented against.

2. **Check whether a later RFC amends that exact clause** before finalizing
   behavior. RFC 7606, RFC 8654, RFC 9234, RFC 9003, and RFC 6608 all
   revise specific clauses of RFC 4271 — a clause that's correct per
   RFC 4271 alone can be wrong once its amending RFC is checked. This
   project's own bug history includes exactly this failure mode: a
   correctly-implemented-per-RFC-4271 behavior that RFC 7606 silently
   revises.

3. **Derive each test's expected behavior independently from the RFC
   text, not from what the implementation currently does.** A test that
   merely characterizes existing code behavior will pass forever even if
   that behavior is wrong — it provides zero evidence of spec compliance.
   Cite the specific clause the test is proving.

4. **For any field that's nominally singular but the wire format allows
   repetition** (a capability, a path attribute, an optional parameter),
   explicitly identify and test the duplicate/conflict policy the spec
   requires. Do not let `.find()`/`.find_map()`'s implicit "first match
   wins" stand in for a real decision — check whether the spec wants the
   first instance, the last instance, or rejection on conflicting values.
   (This exact bug shape was found independently in both the Graceful
   Restart and BGP Role capability handling.)

5. **Test well-formed-but-policy-violating input, not just malformed
   bytes.** Fuzzing and malformed-input tests catch corrupted wire
   format; they do not catch a technically well-formed message from a
   technically-valid peer that violates a semantic/policy rule (e.g. an
   eBGP peer sending a LOCAL_PREF attribute that must be ignored). These
   need their own deliberately-constructed test cases informed by the
   RFC's error-handling and security-considerations sections.

See `RFC_AUDIT.md` for the full log of findings this discipline is meant
to prevent going forward, and the open GitHub issues for the gaps that remain.
