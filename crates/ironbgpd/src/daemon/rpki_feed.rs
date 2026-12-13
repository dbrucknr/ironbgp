//! Inbound adapter for the RPKI RTR client: feeds ROA cache changes into
//! import and export policy.

use std::sync::Arc;

use tokio::{sync::RwLock, task::JoinHandle};

use super::DaemonState;
use crate::config::RpkiConfig;

/// Which validation-based policy the operator configured (RFC 8481 §5:
/// none unless configured).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RovPolicy {
    /// Reject Invalid routes on import (`reject_invalid`).
    pub(crate) import: bool,
    /// Withhold Invalid routes on export (`reject_invalid_on_export`,
    /// RFC 8893).
    pub(crate) export: bool,
}

impl RovPolicy {
    /// The policy `rpki` configures.
    pub(crate) fn of(rpki: &RpkiConfig) -> Self {
        Self {
            import: rpki.reject_invalid,
            export: rpki.reject_invalid_on_export,
        }
    }

    /// Import only, as `reject_invalid` alone sets it.
    #[cfg(test)]
    pub(crate) fn import(import: bool) -> Self {
        Self {
            import,
            export: false,
        }
    }

    fn any(self) -> bool {
        self.import || self.export
    }
}

/// Installs the ROV policy terms `rov` asks for, and stores `handle` on
/// `state`. If any term is installed, also spawns the background task that
/// re-evaluates what the terms judged whenever `handle`'s ROA cache changes
/// (see `ironbgp_rpki::RtrHandle::subscribe`), and returns it so that its
/// loss can be noticed: every peer's import policy for the import term
/// (RFC 6811 §4), every peer's exports for the export term (RFC 8893).
///
/// Split out from `run_with` so this exact sequence is directly testable
/// against any `RtrHandle` — a real one from `RtrClient::spawn`, or a
/// `for_testing()`/`insert_roa_v4`-driven one in tests — without needing a
/// live TCP RTR server either way.
pub(super) async fn install_rpki(
    handle: ironbgp_rpki::RtrHandle,
    rov: RovPolicy,
    state: &Arc<RwLock<DaemonState>>,
) -> Option<JoinHandle<()>> {
    // Subscribe before doing anything else. `handle` was already returned
    // by `RtrClient::spawn`, whose background sync task starts running
    // concurrently the instant it's spawned — on a multi-thread runtime
    // that's a real second OS thread, not just cooperative scheduling. A
    // `watch` receiver only observes changes sent *after* it subscribes, so
    // subscribing late risks missing the very first sync's notification
    // outright (not just seeing it delayed). Subscribing here, before the
    // `state.write().await` below, minimizes that window; the eager
    // `status().connected` check further down closes it completely by
    // catching the case where the first sync still won the race.
    let changed = rov.any().then(|| handle.subscribe());

    {
        let mut guard = crate::lock_timing::write_timed(state, "rpki_install").await;
        if rov.import {
            guard.install_rpki_import_terms(&handle);
        }
        if rov.export {
            guard.install_rpki_export_terms(&handle);
        }
        guard.rpki = Some(handle.clone());
    }
    let mut reeval = None;
    if let Some(mut changed) = changed {
        // If the first sync already completed before we subscribed above,
        // its notification was sent to no receiver and this one will never
        // see it — the watch channel only fires for changes after
        // subscription. Catch that case explicitly rather than relying on
        // subscribe() having won the race against the background task.
        if handle.status().connected {
            crate::lock_timing::write_timed(state, "rpki_reeval")
                .await
                .reevaluate_rov(rov);
        }
        // Re-evaluates whenever the ROA cache changes (any later update) —
        // closes the window between "route accepted (or sent) while the
        // cache was empty/stale" and the cache actually reflecting reality,
        // without waiting for a session reset. Ends only if the RtrClient's
        // own task ever drops its side of the channel, which never happens
        // in practice (that task runs forever) — a clean, non-panicking exit
        // either way.
        let reeval_state = Arc::clone(state);
        reeval = Some(tokio::spawn(async move {
            while changed.changed().await.is_ok() {
                crate::lock_timing::write_timed(&reeval_state, "rpki_reeval")
                    .await
                    .reevaluate_rov(rov);
            }
        }));
    }
    reeval
}

impl DaemonState {
    /// Publishes how large the RTR cache's answers have come and the bound on
    /// them (ADR-077), so that alerting needs no logs. The heartbeat's: the
    /// size can rise during an answer that never completes, which no change
    /// notification reports.
    pub(super) fn publish_rpki_answer_records(&self) {
        if let Some(handle) = &self.rpki {
            let status = handle.status();
            crate::metrics::set_rpki_answer_records(
                status.largest_answer_records,
                status.max_answer_records.get(),
            );
        }
    }

    /// Re-judges what `rov`'s terms judged, after the VRPs changed: every
    /// peer's Adj-RIB-In through import policy, then every peer's exports.
    /// Imports first, so that the export walks see the Loc-RIB the new VRPs
    /// leave.
    fn reevaluate_rov(&mut self, rov: RovPolicy) {
        if rov.import {
            self.reevaluate_all_import_policies();
        }
        if rov.export {
            self.reevaluate_all_exports();
        }
    }
}
