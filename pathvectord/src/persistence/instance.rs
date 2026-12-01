//! Telling one daemon process from the next.

use std::{collections::hash_map::RandomState, fmt, hash::BuildHasher as _, time::SystemTime};

/// Identifies one daemon process.
///
/// Originated routes and the other ephemeral changes are lost when the process
/// ends. A client that reads a different value from the one it read before
/// knows that happened. The value has no meaning beyond equality.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DaemonInstanceId(String);

impl DaemonInstanceId {
    /// A value no earlier process had. One is made per `DaemonState`, of which
    /// the daemon has one.
    pub(crate) fn generate() -> Self {
        // `RandomState` is keyed from the operating system's random source.
        let word = || RandomState::new().hash_one((std::process::id(), SystemTime::now()));
        Self(format!("{:016x}{:016x}", word(), word()))
    }
}

impl fmt::Display for DaemonInstanceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_one_is_different_and_not_empty() {
        let ids: std::collections::HashSet<String> = (0..1000)
            .map(|_| DaemonInstanceId::generate().to_string())
            .collect();
        assert_eq!(ids.len(), 1000);
        assert!(ids.iter().all(|id| id.len() == 32));
    }
}
