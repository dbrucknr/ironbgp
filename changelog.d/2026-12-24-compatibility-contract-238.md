## 2026-12-24 (ironbgpd: what versions promise each other, and three fixes — issue #238)

**The contract** (ADR-116; `PERSISTENCE.md`, "Compatibility between versions"): from the first
release after v0.1.0, one release and the next can follow each other in either direction. A file
that cannot be honoured in full is refused and left as it was. The operator's guide has the steps for
an upgrade, a failed upgrade and a rollback; none has been rehearsed between two versions.

**Fixed:**

- The FIB journal's version was compared as a prefix, so a journal of format version 10 (none exists
  yet) would have been taken for another boot's and replaced, and its kernel routes forgotten. Any
  version but 1 is now refused by number.
- `ironbgpd check` did not read the FIB journal, and said `ok` where the start then failed. Both now
  refuse a damaged one, or one of another version, before anything is bound.
- A planned-restart record was believed whatever else it said, so the Forwarding State bit could have
  been set on a record this version does not understand (RFC 4724 §4.1: "only if the forwarding state
  has indeed been preserved"). It must now hold `state = planned` and nothing else but comments.
- An incremental build did not notice a change to `management.proto`, which is outside the crate, and
  kept (and tested) the old API. `build.rs` now names it.

**Tests:** committed files of today's formats (`crates/ironbgpd/tests/formats/`) must still be read,
and be what is written now. `the_api_still_has_everything_the_last_release_had` fails on a management
API field, enum value or RPC that is removed, renumbered, retyped or renamed; additions pass.
