//! A recorded failing workload: everything needed to run it again on its own,
//! and what was seen when it was recorded.

use std::path::Path;

use serde::Deserialize;

use super::{hooks, params::Params};

/// Where and against what a failure was reproduced.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reproduced {
    pub date: String,
    pub platform: String,
    pub daemon_commit: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fixture {
    /// The entry in [`hooks::HOOKS`] it reproduces.
    pub hook: String,
    pub issue: String,
    pub summary: String,
    /// What a daemon without the problem does.
    pub expected: String,
    /// What was seen when it was recorded.
    pub observed: String,
    pub reproduced: Reproduced,
    /// Every parameter of the workload, the seed included.
    pub workload: Params,
    /// The daemon's configuration, with `{bgp_port}`, `{grpc_port}`,
    /// `{metrics_port}`, `{health_port}` and `{rtr_port}` filled in per run.
    pub daemon_config: String,
}

impl Fixture {
    /// Reads and checks a fixture file.
    ///
    /// # Errors
    ///
    /// If it cannot be read or parsed, names a hook that does not exist,
    /// disagrees with the table about the issue, or has unusable parameters.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("reading {}: {e}", path.display()))?;
        let fixture: Self =
            toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        let hook = hooks::find(&fixture.hook)
            .ok_or_else(|| format!("{}: no hook {:?}", path.display(), fixture.hook))?;
        if hook.issue != fixture.issue {
            return Err(format!(
                "{}: issue {} but the hook table says {}",
                path.display(),
                fixture.issue,
                hook.issue
            ));
        }
        fixture.workload.validate()?;
        Ok(fixture)
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, path::PathBuf};

    use super::*;
    use crate::soak::topology::Role;

    fn fixtures() -> Vec<(PathBuf, Fixture)> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures");
        let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "toml"))
            .collect();
        paths.sort();
        paths
            .into_iter()
            .map(|p| {
                let f = Fixture::load(&p).unwrap_or_else(|e| panic!("{e}"));
                (p, f)
            })
            .collect()
    }

    /// Every fixture loads, is named after its hook, and its configuration
    /// still describes the peers the harness simulates.
    #[test]
    fn checked_in_fixtures_are_runnable() {
        for (path, f) in fixtures() {
            assert_eq!(
                path.file_stem().unwrap().to_str(),
                Some(f.hook.as_str()),
                "{}",
                path.display()
            );
            for role in Role::ALL {
                let spec = role.spec();
                let peer = format!(
                    "address = \"{}\"\nport = 1\nremote_as = {}\n",
                    spec.addr, spec.asn
                );
                assert!(
                    f.daemon_config.contains(&peer),
                    "{}: no peer {}",
                    f.hook,
                    spec.name
                );
            }
            for port in ["{bgp_port}", "{grpc_port}", "{metrics_port}", "{rtr_port}"] {
                assert!(f.daemon_config.contains(port), "{}: {port}", f.hook);
            }
            for text in [&f.summary, &f.expected, &f.observed, &f.reproduced.platform] {
                assert!(!text.trim().is_empty(), "{}", f.hook);
            }
        }
    }

    /// Everything that fails against today's daemon is preserved. The other
    /// hooks are skipped because there is nothing yet to run.
    #[test]
    fn each_reproducible_failure_has_a_fixture() {
        let recorded: BTreeSet<String> = fixtures().into_iter().map(|(_, f)| f.hook).collect();
        let failing = [
            hooks::REJECTED_OPEN,
            hooks::FSM_ERROR,
            hooks::LOCAL_PREF,
            hooks::MANAGEMENT_OVERFLOW,
            hooks::BATCH_OVERFLOW,
            hooks::DUMP_OVERFLOW,
            hooks::SEND_HOLD,
            hooks::RESTRICTION,
            hooks::FIB_TABLE,
        ];
        assert_eq!(recorded, failing.map(String::from).into_iter().collect());
    }
}
