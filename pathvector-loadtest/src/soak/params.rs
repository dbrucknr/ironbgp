//! The workload's parameters and their presets.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::workload::POOL_CAPACITY;

/// Everything that determines the workload. Saved with the evidence.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Params {
    pub mode: String,
    pub seed: u64,
    /// Cycles to run at least.
    pub cycles: u32,
    /// Keep cycling until this much time has passed.
    pub duration_secs: u64,
    pub controller_routes: usize,
    pub source_routes: usize,
    pub rpki_routes: usize,
    /// Routes churned per step, as a percentage of the nominal count.
    pub churn_percent: usize,
    /// Run the slow-peer step every this many cycles, starting with the first.
    pub slow_every: u32,
    pub burst_routes: usize,
    pub burst_large_communities: u32,
    pub burst_max_rounds: u32,
    pub converge_deadline_secs: u64,
    pub late_bound_ms: u64,
    pub silence_bound_ms: u64,
    pub max_rss_mb: u64,
    pub max_rss_growth_mb: u64,
    pub max_fd_growth: u64,
    pub max_thread_growth: u64,
    pub rpc_batch: usize,
    /// Burst rounds in the management-only overflow probe.
    pub probe_rounds: u32,
    /// How long a probe waits for a table before calling it diverged.
    pub probe_window_ms: u64,
    /// Routes with distinct attributes in the batch and table-dump probes.
    pub distinct_batch: usize,
    /// Connections tried in the table-dump probe.
    pub dump_attempts: usize,
    /// How long a peer the daemon should have given up on has to come back.
    pub hook_recovery_secs: u64,
}

impl Params {
    /// A run of a couple of minutes, for CI.
    #[must_use]
    pub fn smoke(seed: u64) -> Self {
        Self {
            mode: "smoke".to_string(),
            seed,
            cycles: 6,
            duration_secs: 0,
            controller_routes: 300,
            source_routes: 200,
            rpki_routes: 50,
            churn_percent: 10,
            slow_every: 100,
            burst_routes: 100,
            burst_large_communities: 200,
            burst_max_rounds: 100,
            converge_deadline_secs: 30,
            late_bound_ms: 10_000,
            silence_bound_ms: 6_000,
            max_rss_mb: 512,
            max_rss_growth_mb: 64,
            max_fd_growth: 4,
            max_thread_growth: 4,
            rpc_batch: 500,
            probe_rounds: 40,
            probe_window_ms: 5_000,
            // More than the 256 UPDATEs a session's channel holds.
            distinct_batch: 1000,
            dump_attempts: 3,
            hook_recovery_secs: 15,
        }
    }

    /// Larger tables, cycling for hours.
    #[must_use]
    pub fn long(seed: u64) -> Self {
        Self {
            mode: "long".to_string(),
            duration_secs: 3600,
            controller_routes: 4000,
            source_routes: 4000,
            rpki_routes: 500,
            slow_every: 10,
            converge_deadline_secs: 60,
            max_rss_mb: 2048,
            max_rss_growth_mb: 128,
            ..Self::smoke(seed)
        }
    }

    pub(super) fn converge_deadline(&self) -> Duration {
        Duration::from_secs(self.converge_deadline_secs)
    }

    pub(super) fn late_bound(&self) -> Duration {
        Duration::from_millis(self.late_bound_ms)
    }

    pub(super) fn silence_bound(&self) -> Duration {
        Duration::from_millis(self.silence_bound_ms)
    }

    pub(super) fn probe_window(&self) -> Duration {
        Duration::from_millis(self.probe_window_ms)
    }

    pub(super) fn hook_recovery(&self) -> Duration {
        Duration::from_secs(self.hook_recovery_secs)
    }

    /// Rejects values the workload cannot be built from.
    ///
    /// # Errors
    ///
    /// Names the first one.
    pub fn validate(&self) -> Result<(), String> {
        // Source pools keep a quarter spare to announce from.
        let limit = POOL_CAPACITY * 4 / 5;
        for (name, value, min) in [
            ("controller_routes", self.controller_routes, 10),
            ("source_routes", self.source_routes, 10),
            ("rpki_routes", self.rpki_routes, 2),
            ("burst_routes", self.burst_routes, 1),
        ] {
            if value < min || value > limit {
                return Err(format!("{name} must be in {min}..={limit}"));
            }
        }
        // More distinct attribute sets per flush would trip the very defect
        // the distinct-batch hook isolates.
        if self.burst_routes > 200 {
            return Err("burst_routes must be at most 200".to_string());
        }
        if !(100..POOL_CAPACITY).contains(&self.distinct_batch)
            || !self.distinct_batch.is_multiple_of(100)
        {
            return Err("distinct_batch must be a multiple of 100 below the pool size".into());
        }
        if self.burst_large_communities > 300 {
            return Err("burst_large_communities must be at most 300".to_string());
        }
        if self.slow_every == 0 || self.rpc_batch == 0 || self.churn_percent > 50 {
            return Err(
                "slow_every and rpc_batch must be above 0, churn_percent at most 50".into(),
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_are_valid_and_the_burst_limit_is_enforced() {
        assert_eq!(Params::smoke(1).validate(), Ok(()));
        assert_eq!(Params::long(1).validate(), Ok(()));
        let mut p = Params::smoke(1);
        p.burst_routes = 201;
        assert!(p.validate().is_err());
        p = Params::smoke(1);
        p.source_routes = 1_000_000;
        assert!(p.validate().is_err());
    }
}
