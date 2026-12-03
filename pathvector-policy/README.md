# pathvector-policy

BGP route policy engine for the [pathvector](https://github.com/dbrucknr/pathvector) ecosystem.

---

## What is a BGP route policy?

Every route entering or leaving a BGP router runs through a *policy* — a program that inspects the route's attributes and decides what to do with it. In Junos these are called policy-statements; in IOS they are route-maps. In pathvector they are [`Policy`] values made up of [`Term`]s.

A policy is an ordered list of terms. Each term has two parts:

- **Condition** — does this route match? (prefix in a list, community present, AS path length, etc.)
- **Action** — what do we do if it matches? (accept, reject, set local-pref, prepend AS path, etc.)

Evaluation stops at the **first terminal decision**, not at the first matching term:

- Terms are checked in order. A term whose condition does not match is skipped and does not change the route.
- A term whose condition matches runs its action. The action may change the route, then returns a [`Decision`].
- `Accept` or `Reject` ends evaluation and is the policy's result.
- `Next` continues with the following term. **Changes made so far stay on the route**, and later conditions see the changed route: a term that sets `LOCAL_PREF` 200 and returns `Next` makes a later `LOCAL_PREF >= 200` condition match.
- If no term returns `Accept` or `Reject`, the configurable **default action** (`Accept` or `Reject`) applies. Changes made by `Next` terms are kept on the route in both cases; the caller discards a rejected route.

Every built-in modifying action (`SetLocalPref`, `AddCommunity`, …) returns `Next`. Only [`Accept`] and [`Reject`] are terminal. An [`ActionSequence`] runs its steps in order and stops at the first step that returns `Accept` or `Reject`; later steps in that sequence do not run. If every step returns `Next`, the sequence returns `Next` and evaluation moves on to the next term.

```text
                 route
                   │
          ┌────────▼────────┐
          │     Term 1      │  condition matches? ──no──▶ next term
          │  condition      │
          │  action         │  yes
          └────────┬────────┘
                   │ Action: Accept / Reject / Next (fall through)
                   ▼
             final decision
```

A real example — "prefer routes from ISP-A, deprioritise ISP-B, reject everything else":

```text
term prefer-isp-a:
  if community == 65001:100 → set local-pref 200, accept

term deprioritise-isp-b:
  if community == 65002:100 → set local-pref 50, accept

term default-reject:
  (no condition — matches everything)  → reject
```

A modifier that falls through changes what later terms see:

```rust
use pathvector_policy::{
    Accept, AnyCondition, CompareOp, Decision, DefaultAction, LocalPrefCondition,
    PolicyBuilder, SetLocalPref,
};
use pathvector_policy::testutil::TestRoute;
use pathvector_types::LocalPref;

let policy = PolicyBuilder::<TestRoute>::new(DefaultAction::Reject)
    // Matches every route, sets LOCAL_PREF 200, returns Next.
    .term(AnyCondition, SetLocalPref::new(LocalPref::new(200)))
    // Sees the LOCAL_PREF set by the first term.
    .term(LocalPrefCondition::new(CompareOp::GreaterOrEqual, LocalPref::new(200)), Accept)
    .build();

let mut route = TestRoute::new("192.0.2.0/24");
assert_eq!(policy.evaluate(&mut route), Decision::Accept);
assert_eq!(route.local_pref, Some(LocalPref::new(200)));

// Without a terminal term the default applies, and the change is still on the route.
let only_modifier = PolicyBuilder::<TestRoute>::new(DefaultAction::Reject)
    .term(AnyCondition, SetLocalPref::new(LocalPref::new(200)))
    .build();
let mut route = TestRoute::new("192.0.2.0/24");
assert_eq!(only_modifier.evaluate(&mut route), Decision::Reject);
assert_eq!(route.local_pref, Some(LocalPref::new(200)));
```

---

## Dispatch design

The policy engine uses a **hybrid dispatch** model that keeps the common-case fast while remaining ergonomic.

`Term<C, A>` is fully generic (monomorphized). The condition type `C` and action type `A` are resolved at compile time — zero vtable overhead inside a term's match/action logic.

`Policy<R>` holds `Vec<Box<dyn EvaluateTerm<R>>>`. There is exactly **one vtable call per term** when iterating the policy. BGP is a control-plane protocol (thousands of route updates per second, not millions per microsecond), so this single indirection is negligible compared to the actual attribute inspection work.

---

## Core types

| Type | Description |
|---|---|
| [`BgpRoute`] | Trait that route types implement to participate in policy evaluation |
| [`Decision`] | What a policy returns: `Accept`, `Reject`, or `Next` |
| [`DefaultAction`] | What happens when no term matches |
| [`Condition`] | Trait for match logic; inspects a route by reference |
| [`Action`] | Trait for action logic; modifies a route via `&mut` and returns a `Decision` |
| [`Term`] | A condition paired with an action |
| [`Policy`] | An ordered list of terms with a default action |

---

## Built-in conditions

| Type | Matches when… |
|---|---|
| [`AnyCondition`] | Always — useful as a catch-all final term |
| [`Not<C>`] | The inner condition does not match |
| [`PrefixListCondition<A>`] | The route's prefix falls within an [`IpSet`](ipnetx::ipset::IpSet) |
| [`PrefixMatchCondition<A>`] | At least one [`PrefixMatch`](ipnetx::prefix_match::PrefixMatch) entry contains the route's prefix and admits its length |
| [`CommunityCondition`] | The route carries a specific standard community |
| [`LargeCommunityCondition`] | The route carries a specific large community |
| [`AsPathContainsCondition`] | The AS path contains a specific ASN |
| [`AsPathLengthCondition`] | The AS path length satisfies a comparison |
| [`LocalPrefCondition`] | `LOCAL_PREF` satisfies a comparison |
| [`MedCondition`] | `MED` satisfies a comparison |
| [`OriginCondition`] | `ORIGIN` equals a specific value |
| [`RoaValidityCondition<A>`](RoaValidityCondition) | The RFC 6811 origin validation state (`Valid`, `Invalid`, `NotFound`) equals a target |
| [`OtcLeakCondition`] | RFC 9234 ingress: the route is a leak given the session's role and its OTC |
| [`OtcPropagationCondition`] | RFC 9234 egress: the route already carries OTC |

**Absent attributes.** [`LocalPrefCondition`] and [`MedCondition`] never match a
route that has no `LOCAL_PREF` or `MED`, whatever the operator, including
`CompareOp::NotEqual`. `Not(LocalPrefCondition::new(..))` therefore matches every
route without `LOCAL_PREF`. Neither condition substitutes a default value.

**RFC 6811 validity.** [`RoaValidityCondition`] asks the `pathvector-rpki` cache
for the route's state when the condition runs. The Route Origin ASN follows
RFC 6811 §2: the last ASN of a final `AS_SEQUENCE`; the `local_as` passed to
[`RoaValidityCondition::new`] when the path is empty or ends in a
confederation segment; and "NONE" (looked up as ASN 0, which no VRP matches)
when the path ends in an `AS_SET`. The caller chooses `local_as`; the
condition does not check that it is the right AS for a confederation. The
crate can match a validation state but has no action that stores one on the
route.

**BLACKHOLE (RFC 7999).** There is no dedicated condition.
`CommunityCondition::new(Community::BLACKHOLE)` matches a route carrying
`0xFFFF029A`. The daemon handles authorized BLACKHOLE announcements itself
(`pathvectord/src/blackhole.rs`), not through this crate.

### Address coverage or prefix matching?

[`PrefixListCondition`] asks whether every address of the route's prefix is in a
set. The set merges adjacent ranges and has no notion of prefix length, so
entries `10.0.0.0/25` and `10.0.0.128/25` cover a route for `10.0.0.0/24`.
A route less specific than every entry does not match: a set holding only
`10.0.0.0/25` does not match `10.0.0.0/24`, although the network addresses are
equal.

```rust
use std::net::Ipv4Addr;
use ipnetx::{ipset::IpSetBuilder, prefix::IpPrefix};
use pathvector_policy::{Condition, PrefixListCondition};
use pathvector_policy::testutil::TestRoute;

let halves = {
    let mut b = IpSetBuilder::<Ipv4Addr>::new();
    b.add_prefix(IpPrefix::new(Ipv4Addr::new(10, 0, 0, 0), 25).unwrap());
    b.add_prefix(IpPrefix::new(Ipv4Addr::new(10, 0, 0, 128), 25).unwrap());
    PrefixListCondition::new(b.build())
};
// Neither /25 covers the /24 alone; together they do.
assert!(halves.matches(&TestRoute::new("10.0.0.0/24")));
// A more specific route inside the set also matches.
assert!(halves.matches(&TestRoute::new("10.0.0.64/26")));

let one_half = {
    let mut b = IpSetBuilder::<Ipv4Addr>::new();
    b.add_prefix(IpPrefix::new(Ipv4Addr::new(10, 0, 0, 0), 25).unwrap());
    PrefixListCondition::new(b.build())
};
// Same network address, but the /24 is not wholly inside the set.
assert!(!one_half.matches(&TestRoute::new("10.0.0.0/24")));
```

[`PrefixMatchCondition`] keeps each entry separate. An entry is an
[`ipnetx::prefix_match::PrefixMatch`], a prefix with its own length window:

| Constructor | Admits |
|---|---|
| `PrefixMatch::exact(p)` | `p` only |
| `PrefixMatch::or_longer(p)` | `p` and every more-specific prefix inside it |
| `PrefixMatch::new(p, min, max)` | Prefixes inside `p` whose length is in `min..=max` |

`new` requires `prefix length ≤ min ≤ max ≤ address width`. Host bits are
ignored. A route matches the condition if any one entry matches it; an empty
list matches nothing.

To use the list as a filter, reject what it does not match
(`Term::new(Not(condition), Reject)`) so that later terms can still reject the
routes it does match. The bounds are plain numbers; no compatibility with a
vendor's prefix-list syntax is claimed. The daemon has no configuration for
prefix entries.

---

## Built-in actions

| Type | Effect |
|---|---|
| [`Accept`] | Accept the route — terminal |
| [`Reject`] | Reject the route — terminal |
| [`Next`] | Fall through to the next term without modifying |
| [`SetLocalPref`] | Set (or clear) `LOCAL_PREF` |
| [`SetMed`] | Set (or clear) `MED` |
| [`SetOrigin`] | Set `ORIGIN` |
| [`PrependAsPath`] | Prepend an ASN one or more times |
| [`AddCommunity`] | Add a standard community |
| [`RemoveCommunity`] | Remove a specific standard community |
| [`SetCommunities`] | Replace the full community list, removing well-known communities too (RFC 8642 behavior choice; see `RFC.md`) |
| [`AddLargeCommunity`] | Add a large community |
| [`RemoveLargeCommunity`] | Remove a specific large community |
| [`SetNextHop`] | Set `NEXT_HOP` |
| [`SetOtc`] | RFC 9234: attach OTC if the route has none |
| [`ActionSequence`] | Run actions in order; stop at the first `Accept` or `Reject`, otherwise return `Next` |

Every built-in action other than `Accept`, `Reject` and `ActionSequence` returns `Next`.

---

## License

MIT
