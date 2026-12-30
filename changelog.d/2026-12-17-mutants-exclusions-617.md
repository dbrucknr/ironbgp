## 2026-12-17 (cargo-mutants: exclusions for the triaged survivors; AS 0 repeated in one segment — issue #617)

`.cargo/mutants.toml` now excludes every mutant the full runs on
`ironbgp-rib` (29), `ironbgp-session` (111) and the lab judge's verdict files
(88) triaged as one no test can or should catch, each with its reason:
equivalent, harmless (message text, detail counts, tuning sizes), or in code no
test build compiles (`lab_mutant.rs`, the Kani-only `update_proofs.rs`, the
`lab-mutants` `#[cfg]` blocks, the non-Linux `restore_default`). Nothing else
is excluded: `cargo mutants --list` over the workspace differs from the previous
configuration by exactly those 228 mutants. With it, the crates' own tests leave
no unexplained survivor; `ironbgp-rib`'s 15 remaining ones are caught by
`ironbgpd`'s tests and stay listed.

The verification run found one more survivor in `ironbgp-session`: with `|`
changed to `^` in the AS 0 scan, AS 0 twice in one segment cancelled out and
the UPDATE was accepted. RFC 7607 §2 makes AS 0 in `AS_PATH` or `AS4_PATH`
malformed however often it appears. New tests cover AS 0 twice and four times
in an `AS_SEQUENCE` (treat-as-withdraw), in an `AS_SET` or `AS_CONFED_SET` (AS 0
recorded beside the set), and in `AS4_PATH` (attribute discard), with three
times as a control; all three fail with the mutant. The existing property test
reached the case only by chance. Test and tooling change; no behaviour changes.

The mutation-checks docs give the state per crate and how to add an exclusion.

One `ironbgp-rib` survivor first triaged as harmless is not: `now_unix_secs`
stamps `received_at`, which best-path step 9 compares to prefer the older eBGP
route. It is not excluded; a new test checks that a route built without a time
of receipt carries the current Unix time.

The same holds for one judge survivor: `runs`, which groups prefixes for
`split_update`, with `+` changed to `*` lets a one-octet prefix (0.0.0.0/0) and
a two-octet one share a piece that has room for two octets, so the piece is
4,097 octets (RFC 4271 §4.1 caps a message at 4,096). It is not excluded; a
new test splits exactly that case and checks each piece's length.

And for the listener: when a socket is replaced after a TCP MD5 key change,
`take_queued` drains the old socket's queue, which is discarded as soon as the
drain ends. Mutants that ended the drain on a transient accept error
(`ECONNABORTED`, `EINTR`) would have dropped the connections still queued. The
decision is now a small function, `QueuedAccept::after_error` (same behaviour),
with a test for each class of error; the five exclusions are gone. The
drain's bound, `MAX_QUEUED`, is no tuning size either: it must cover a full
queue (the backlog plus one, by the kernel's full-queue check), and a test now
pins it.
