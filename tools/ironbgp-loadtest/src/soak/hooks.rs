//! Behaviour the harness does not yet require, in one table, so that promoting
//! it to a required check is one line.
//!
//! **To promote** a hook once its fix is merged: change its `false` to `true`
//! in [`HOOKS`]. Before that, `--require <name or issue>` does it for one run.
//! A required hook passes only if the behaviour works; the rest of the steps
//! are in the README, "Promoting an expected failure".

use std::collections::BTreeSet;

use super::checks::HookOutcome;

/// One behaviour waiting on a fix or on a feature.
#[derive(Debug, Clone, Copy)]
pub struct HookInfo {
    pub name: &'static str,
    /// The issue it waits on, or `unfiled`.
    pub issue: &'static str,
    /// Set once the fix is merged: the behaviour must then hold.
    pub required: bool,
    /// Whether a full run evaluates it. The others only run with
    /// `--reproduce`, since they need their own daemon configuration.
    pub full_run: bool,
}

/// A hook a full run evaluates.
const fn hook(name: &'static str, issue: &'static str, required: bool) -> HookInfo {
    HookInfo {
        name,
        issue,
        required,
        full_run: true,
    }
}

pub const REJECTED_OPEN: &str = "recovery-after-rejected-open";
pub const FSM_ERROR: &str = "recovery-after-fsm-error";
pub const READINESS: &str = "readiness-endpoints";
pub const TASK_METRICS: &str = "task-metrics";
pub const INSTANCE_ID: &str = "restart-detection-by-instance-id";
pub const SECURE_MANAGEMENT: &str = "secure-management-connection";
pub const RIB_FIB: &str = "rib-fib-divergence";
pub const LOCAL_PREF: &str = "local-pref-toward-internal-peers";
/// First the reset owed for an overflow (#297); since PR #379 (#281) the
/// delivery of what a stalled peer is owed once it reads again.
pub const MANAGEMENT_OVERFLOW: &str = "overflow-from-management-changes-acted-on";
pub const BATCH_OVERFLOW: &str = "batch-larger-than-update-channel";
pub const DUMP_OVERFLOW: &str = "table-dump-larger-than-update-channel";
/// Since PR #379 (#281) the only rule that ends a stalled peer's session.
pub const SEND_HOLD: &str = "stalled-peer-closed-by-send-hold-timer";
pub const RESTRICTION: &str = "restart-keeps-acknowledged-restriction";
pub const FIB_TABLE: &str = "empty-fib-table-advertises-nothing";

pub const HOOKS: [HookInfo; 14] = [
    hook(REJECTED_OPEN, "#164", true),
    hook(FSM_ERROR, "#164", true),
    hook(READINESS, "#235", false),
    hook(TASK_METRICS, "#235", false),
    hook(INSTANCE_ID, "#237", false),
    hook(SECURE_MANAGEMENT, "#232", false),
    hook(RIB_FIB, "#240", false),
    hook(LOCAL_PREF, "#231", false),
    hook(MANAGEMENT_OVERFLOW, "#281", true),
    hook(BATCH_OVERFLOW, "#281", true),
    hook(DUMP_OVERFLOW, "#281", true),
    hook(SEND_HOLD, "#281", true),
    hook(RESTRICTION, "#237", true),
    HookInfo {
        name: FIB_TABLE,
        issue: "#300",
        required: true,
        full_run: false,
    },
];

/// The table's entry for `name`.
#[must_use]
pub fn find(name: &str) -> Option<&'static HookInfo> {
    HOOKS.iter().find(|h| h.name == name)
}

/// The hooks that must work in one run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Requirements(BTreeSet<&'static str>);

impl Requirements {
    /// Those the table marks required, plus those `asked` for by hook name or
    /// by issue (`164` or `#164`, which selects every hook waiting on it).
    ///
    /// # Errors
    ///
    /// If a request matches no hook, so that a typo cannot require nothing.
    pub fn new(asked: &[String]) -> Result<Self, String> {
        let mut required: BTreeSet<&'static str> = HOOKS
            .iter()
            .filter(|h| h.required)
            .map(|h| h.name)
            .collect();
        for want in asked {
            let issue = format!("#{}", want.trim_start_matches('#'));
            let matched: Vec<&'static str> = HOOKS
                .iter()
                .filter(|h| h.name == want || h.issue == issue)
                .map(|h| h.name)
                .collect();
            if matched.is_empty() {
                return Err(format!(
                    "--require {want}: no hook has that name or issue; see --list-hooks"
                ));
            }
            required.extend(matched);
        }
        Ok(Self(required))
    }

    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.0.contains(name)
    }

    pub fn iter(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.0.iter().copied()
    }
}

/// The verdict and exit status of a `--reproduce` run.
///
/// 0: as recorded (or, once required, working). 3: no longer fails, so it can
/// be promoted. 2: cannot be run here, or did not reach the state it is for.
/// 1: anything else.
#[must_use]
pub fn judge_reproduction(
    outcome: Option<&HookOutcome>,
    required: bool,
    broke: bool,
) -> (&'static str, u8) {
    match outcome {
        _ if broke => ("FAIL", 1),
        Some(HookOutcome::NotMet(_)) => ("PRECONDITION NOT MET", 2),
        Some(HookOutcome::Xpass(_)) if required => ("PASS", 0),
        _ if required => ("FAIL", 1),
        Some(HookOutcome::Xfail(_)) => ("REPRODUCED", 0),
        Some(HookOutcome::Xpass(_)) => ("NO LONGER FAILS", 3),
        Some(HookOutcome::Skipped(_)) => ("CANNOT RUN HERE", 2),
        Some(HookOutcome::Fail(_)) | None => ("FAIL", 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_issue_requires_every_hook_waiting_on_it() {
        let r = Requirements::new(&["164".to_string(), "#281".to_string()]).unwrap();
        for name in [
            REJECTED_OPEN,
            FSM_ERROR,
            MANAGEMENT_OVERFLOW,
            BATCH_OVERFLOW,
            DUMP_OVERFLOW,
            SEND_HOLD,
        ] {
            assert!(r.contains(name), "{name}");
        }
        assert!(!r.contains(LOCAL_PREF));
        let one = Requirements::new(&[LOCAL_PREF.to_string()]).unwrap();
        assert!(one.contains(LOCAL_PREF));
    }

    /// Required without being asked: the fixes that are merged and whose hook
    /// shows the behaviour. The #235 hooks only show that something exists.
    #[test]
    fn merged_and_asserted_behaviour_is_required() {
        let r = Requirements::new(&[]).unwrap();
        assert_eq!(
            r.iter().collect::<BTreeSet<_>>(),
            BTreeSet::from([
                REJECTED_OPEN,
                FSM_ERROR,
                MANAGEMENT_OVERFLOW,
                BATCH_OVERFLOW,
                DUMP_OVERFLOW,
                SEND_HOLD,
                RESTRICTION,
                FIB_TABLE,
            ])
        );
    }

    #[test]
    fn a_request_matching_nothing_is_an_error() {
        assert!(Requirements::new(&["#999".to_string()]).is_err());
        assert!(Requirements::new(&["recovery".to_string()]).is_err());
    }

    #[test]
    fn a_reproduction_says_whether_to_promote() {
        let xfail = HookOutcome::Xfail(String::new());
        let xpass = HookOutcome::Xpass(String::new());
        let judge = |o: &HookOutcome, required| judge_reproduction(Some(o), required, false).1;
        assert_eq!(judge(&xfail, false), 0);
        assert_eq!(judge(&xpass, false), 3);
        assert_eq!(judge(&xpass, true), 0);
        assert_eq!(judge(&xfail, true), 1);
        assert_eq!(judge(&HookOutcome::Fail(String::new()), false), 1);
        assert_eq!(judge(&HookOutcome::Skipped(String::new()), false), 2);
        // Not reaching the state is neither a pass nor the daemon's failure.
        let not_met = HookOutcome::NotMet(String::new());
        for required in [false, true] {
            assert_eq!(
                judge_reproduction(Some(&not_met), required, false),
                ("PRECONDITION NOT MET", 2)
            );
        }
        assert_eq!(judge_reproduction(None, false, false).1, 1);
        assert_eq!(judge_reproduction(Some(&xfail), false, true).1, 1);
    }

    #[test]
    fn names_are_unique_and_documented() {
        let readme = include_str!("../../README.md");
        let mut seen = BTreeSet::new();
        for h in HOOKS {
            assert!(seen.insert(h.name), "{} twice", h.name);
            assert!(readme.contains(h.name), "{} is not in the README", h.name);
        }
    }
}
