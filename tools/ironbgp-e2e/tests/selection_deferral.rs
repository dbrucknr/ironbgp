//! End-to-end tests for RFC 4724 §4.1 (Restarting-Speaker
//! Selection_Deferral_Timer) over a complete, real BGP session path.
//!
//! Since #546 (ADR-089) the deferral covers route selection, as RFC 4724
//! §4.1 says, not only advertisement: each test checks that the route is
//! received but not selected, then selected and advertised at release.
//!
//! Closes the gap identified in review of PR #50: the existing unit-level
//! coverage (`crates/ironbgpd/src/daemon/mod.rs`'s `selection_deferral_tests`)
//! operates directly on `DaemonState`, bypassing TOML config parsing, real
//! OPEN capability negotiation, receiving an actual wire-encoded EOR, the
//! `tokio::select!` timer branch in `daemon/mod.rs`, and delivery of the
//! catch-up dump over a real BGP session. These tests exercise the complete
//! configuration → negotiation → route processing → timer/wait-set →
//! catch-up path via [`SelectionDeferralHarness`].

use std::time::Duration;

use ironbgp_client::DaemonClient as _;
use ironbgp_e2e::{
    SELECTION_DEFERRAL_TEST_PREFIX, SelectionDeferralHarness, TwoSourceSelectionDeferralHarness,
    wait_for_gobgp_rib_entry, wait_for_received, wait_for_route,
};

/// Whether ironbgpd's Loc-RIB has selected the test prefix.
async fn selected(client: &mut ironbgp_client::IronbgpClient) -> bool {
    matches!(
        client.get_best_route(SELECTION_DEFERRAL_TEST_PREFIX).await,
        Ok(Some(_))
    )
}

/// RFC 4724 §4.1: the restarting speaker "MUST defer route selection for an
/// address family until it either (a) receives the End-of-RIB marker from all
/// its peers [...] or (b) the Selection_Deferral_Timer [...] has expired", and
/// "prior to route selection, the speaker has no routes to advertise to its
/// peers and no routes to update the forwarding state" (ADR-089). A route
/// from a GR-capable peer that never sends its End-of-RIB is received (it is
/// in the peer's Adj-RIB-In) but neither selected into ironbgpd's Loc-RIB nor
/// advertised to another peer (the "observer") until the timer expires; then
/// it is both.
#[tokio::test]
async fn route_withheld_from_observer_until_deferral_timer_expires() {
    // The Selection_Deferral_Timer deadline is `daemon_start + DEFERRAL_SECS`
    // (`daemon_start` captured when the ironbgpd *process* starts, per
    // `daemon/deferral.rs`), not relative to session Established — so the
    // margin that matters here is DEFERRAL_SECS minus (container startup +
    // healthchecks + both `wait_for_established` calls + `wait_for_route`)
    // elapsed by the time the snapshot assertion below runs. A tighter
    // value (previously 8s) left too little headroom on a loaded/slow CI
    // runner: if that margin is exhausted, the timer can force-release
    // before the snapshot check, turning this into a real (not
    // false-positive) intermittent failure rather than a deterministic
    // proof of the withheld state (flagged in PR #52 review). This remains
    // a wall-clock mitigation, not a true fix — a fully deterministic
    // version would need an explicit synchronization point (e.g. a
    // gRPC-exposed deferral-pending status) instead of inferring "still
    // pending" from a single timed snapshot; see TODO.md.
    const DEFERRAL_SECS: u16 = 20;
    let mut h = SelectionDeferralHarness::new("withhold-eor", DEFERRAL_SECS).await;

    // The route has been received: it is in the source's Adj-RIB-In.
    wait_for_received(&mut h.client, h.source_addr, 1, Duration::from_secs(15))
        .await
        .expect("the source's route did not reach its Adj-RIB-In within 15 s");

    // But not selected: the Loc-RIB is left as it was.
    assert!(
        !selected(&mut h.client).await,
        "RFC 4724 §4.1: the route must not be selected before the \
         Selection_Deferral_Timer expires (the source never sent End-of-RIB)"
    );

    // The observer must NOT have received it yet — deferral is still active,
    // well before DEFERRAL_SECS has elapsed since the harness itself took a
    // few seconds to stand up both sessions.
    let rib_text = ironbgp_e2e::gobgp_rib_text(&h.observer_id);
    assert!(
        !rib_text.contains(SELECTION_DEFERRAL_TEST_PREFIX),
        "RFC 4724 §4.1: the observer must not receive the deferred route before the \
         Selection_Deferral_Timer expires (source peer never sent EOR); got RIB:\n{rib_text}"
    );

    // Once the timer expires, the daemon force-releases both families and
    // flushes pending outbound state — the observer must then receive the
    // route.
    wait_for_gobgp_rib_entry(
        &h.observer_id,
        SELECTION_DEFERRAL_TEST_PREFIX,
        Duration::from_secs(u64::from(DEFERRAL_SECS) + 15),
    )
    .await
    .expect(
        "RFC 4724 §4.1: the observer must receive the deferred route once the \
         Selection_Deferral_Timer expires",
    );
    wait_for_route(
        &mut h.client,
        SELECTION_DEFERRAL_TEST_PREFIX,
        Duration::from_secs(15),
    )
    .await
    .expect("RFC 4724 §4.1: the route must be selected once the timer expires");
}

/// RFC 4724 §4.1's wait-set-satisfied release path (distinct from the
/// timer-expiry path above): a GR-capable peer advertising
/// `restart_time == 0` (RFC 4724 §3's EOR-only mode) must still block
/// release until its own real EOR arrives — it is not exempt from the
/// wait-set merely because it claims no forwarding-state preservation.
///
/// The mock peer holds its EOR until this test explicitly releases it via
/// `SelectionDeferralHarness::release_delayed_eor` (a real control-socket
/// signal, not a fixed sleep — flagged by code review on PR #52: an
/// earlier fixed-delay version raced the mock's own wall-clock timer
/// against unbounded harness-startup/session-establishment overhead). This
/// makes the *mock's own EOR* deterministic: the negative ("not yet
/// released") check below is guaranteed to run before the mock has any
/// possibility of having sent its EOR, since the mock cannot send it until
/// this test calls `release_delayed_eor()` — which happens strictly after
/// that check.
///
/// This does *not* by itself make the whole test deterministic, though —
/// ironbgpd's own `Selection_Deferral_Timer` is a second, independent
/// clock anchored at daemon *process* startup (`daemon/deferral.rs::new`),
/// running the entire time this test's harness is starting three
/// containers and waiting on two `wait_for_established` calls plus
/// `wait_for_route` below. If that setup ever took longer than
/// `DEFERRAL_SECS`, the daemon's own timer could force-release before this
/// test's negative check ever runs — a second review pass on PR #52 flagged
/// exactly this gap in an earlier version of this comment, which
/// overclaimed full determinism. Since the EOR release is now
/// test-controlled, the happy path's runtime doesn't depend on
/// `DEFERRAL_SECS` at all, so there's no cost to making it comfortably
/// larger than any realistic harness-startup time instead of just "much
/// longer than the mock's old fixed delay".
#[tokio::test]
async fn restart_time_zero_peer_blocks_release_until_its_own_eor_arrives() {
    const DEFERRAL_SECS: u16 = 120;
    let mut h = SelectionDeferralHarness::new("restart-time-zero-delayed-eor", DEFERRAL_SECS).await;

    wait_for_received(&mut h.client, h.source_addr, 1, Duration::from_secs(15))
        .await
        .expect("the source's route did not reach its Adj-RIB-In within 15 s");
    assert!(
        !selected(&mut h.client).await,
        "RFC 4724 §4.1: nothing is selected before the source's End-of-RIB"
    );

    // The observer must not have the route yet — if ironbgpd wrongly
    // excluded a restart_time=0 peer from the wait-set entirely (the exact
    // regression this test guards; see PR #50's P1 fix), release would
    // happen immediately on Established, well before this test releases
    // the mock's held-back EOR below. Deterministically guaranteed: the
    // mock is still blocked on its own control socket at this point, since
    // nothing has connected to it yet.
    let rib_text = ironbgp_e2e::gobgp_rib_text(&h.observer_id);
    assert!(
        !rib_text.contains(SELECTION_DEFERRAL_TEST_PREFIX),
        "RFC 4724 §4.1: a restart_time=0 (EOR-only) peer must still block release \
         until its own EOR arrives — the route must not reach the observer this \
         early; got RIB:\n{rib_text}"
    );

    h.release_delayed_eor();

    // The route must reach the observer promptly after the release signal
    // (well before DEFERRAL_SECS) — proving release was gated on the
    // peer's real EOR, not the timer.
    wait_for_gobgp_rib_entry(
        &h.observer_id,
        SELECTION_DEFERRAL_TEST_PREFIX,
        Duration::from_secs(15),
    )
    .await
    .expect(
        "RFC 4724 §4.1: a restart_time=0 (EOR-only) peer must still release the wait-set \
         once its own EOR arrives, well before the (deliberately much longer) \
         Selection_Deferral_Timer would have expired on its own",
    );
    wait_for_route(
        &mut h.client,
        SELECTION_DEFERRAL_TEST_PREFIX,
        Duration::from_secs(15),
    )
    .await
    .expect("RFC 4724 §4.1: the route must be selected once the End-of-RIB arrives");
}

/// RFC 4724 §4.1: the wait-set is evaluated over the *full configured peer
/// set*, not satisfied by any single peer's End-of-RIB. `source_a` sends its
/// EOR the instant its handshake completes; `source_b` never sends one. A
/// single-source harness cannot distinguish "the wait-set correctly waits
/// on every configured GR peer" from "the wait-set incorrectly releases as
/// soon as any one peer sends EOR" — both look identical with only one GR
/// peer configured. This test proves it's the former: `source_a`'s fast EOR
/// must not be mistaken for satisfying `source_b`'s still-outstanding one.
#[tokio::test]
async fn fast_eor_from_one_source_does_not_release_wait_set_for_the_other() {
    // Same wall-clock-margin reasoning as
    // `route_withheld_from_observer_until_deferral_timer_expires` above —
    // and this harness starts a fourth container (two sources instead of
    // one) before its own snapshot check, so the margin was even tighter
    // at the previous value of 8s.
    const DEFERRAL_SECS: u16 = 20;
    let mut h =
        TwoSourceSelectionDeferralHarness::new("eor-immediately", "withhold-eor", DEFERRAL_SECS)
            .await;

    // source_b's route in its Adj-RIB-In confirms both sessions are up and
    // source_b has announced. It is not selected while deferred (ADR-089).
    wait_for_received(
        &mut h.client,
        h.source_second_addr,
        1,
        Duration::from_secs(15),
    )
    .await
    .expect("source_b's route did not reach its Adj-RIB-In within 15 s");
    assert!(
        !selected(&mut h.client).await,
        "RFC 4724 §4.1: source_a's End-of-RIB alone must not release selection"
    );

    // By this point source_a's EOR (sent immediately on handshake) has
    // certainly already arrived. If ironbgpd's wait-set incorrectly
    // treated any single peer's EOR as satisfying the whole set, release
    // would have already happened — well before source_b's outstanding EOR
    // (which source_b, running `withhold-eor`, will never send) or the
    // Selection_Deferral_Timer (DEFERRAL_SECS) have anything to do with it.
    let rib_text = ironbgp_e2e::gobgp_rib_text(&h.observer_id);
    assert!(
        !rib_text.contains(SELECTION_DEFERRAL_TEST_PREFIX),
        "RFC 4724 §4.1: source_a's immediate EOR must not be mistaken for satisfying \
         source_b's still-outstanding EOR — the wait-set must cover every configured \
         GR peer, not just the fastest one; got RIB:\n{rib_text}"
    );

    // Only the Selection_Deferral_Timer itself (source_b never sends EOR)
    // eventually releases the gate — confirms this isn't just "never
    // releases at all".
    wait_for_gobgp_rib_entry(
        &h.observer_id,
        SELECTION_DEFERRAL_TEST_PREFIX,
        Duration::from_secs(u64::from(DEFERRAL_SECS) + 15),
    )
    .await
    .expect(
        "RFC 4724 §4.1: the observer must eventually receive the route once the \
         Selection_Deferral_Timer expires, since source_b never sends its EOR",
    );
    wait_for_route(
        &mut h.client,
        SELECTION_DEFERRAL_TEST_PREFIX,
        Duration::from_secs(15),
    )
    .await
    .expect("RFC 4724 §4.1: the route must be selected once the timer expires");
}
