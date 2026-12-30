//! The router's tables read while the session was down, kept with the run so
//! that `ironbgp-lab rejudge` can judge `judge.gr.retained.*` again (#614).
//!
//! Each read is saved as the router printed it, under a tag of its own
//! (`router/outage-<n>-...`, the files of the final read), and [`INDEX`]
//! lists the reads with their times. What is judged offline is parsed from
//! those files by the code that parsed them in the run.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::model::Family;
use super::rib::Rib;
use super::router::{Kind, recorded_family};
use crate::evidence::RunDir;

/// The list of the reads, in the run directory.
pub const INDEX: &str = "outage-reads.json";

/// The router's tables by family, and when the read began.
pub type Read = (f64, BTreeMap<Family, Rib>);

/// The reads a run directory holds, and what is wrong with them.
pub type Recorded = (Vec<Read>, Vec<String>);

#[derive(Serialize, Deserialize)]
struct Listed {
    t: f64,
    tag: String,
}

/// The tag of the run's `n`th read, from 0.
#[must_use]
pub fn tag(n: usize) -> String {
    format!("outage-{}", n + 1)
}

/// Lists `reads`, whose tables were saved under their [`tag`]s.
pub fn save_index(dir: &mut RunDir, reads: &[Read]) {
    let list: Vec<Listed> = reads
        .iter()
        .enumerate()
        .map(|(n, (t, _))| Listed { t: *t, tag: tag(n) })
        .collect();
    dir.write_json(INDEX, &list);
}

/// The reads a run directory holds, and what is wrong with them; `None` if it
/// lists none, as for a run from before they were saved. A table that is
/// missing or does not parse is left out of its read, which `judge` fails.
///
/// # Errors
///
/// When the list itself does not parse.
pub fn recorded(run_dir: &Path, kind: Kind) -> Result<Option<Recorded>, String> {
    let text = match std::fs::read_to_string(run_dir.join(INDEX)) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{INDEX}: {e}")),
    };
    let list: Vec<Listed> = serde_json::from_str(&text).map_err(|e| format!("{INDEX}: {e}"))?;
    let mut problems = Vec::new();
    let reads = list
        .into_iter()
        .map(|Listed { t, tag }| {
            let mut ribs = BTreeMap::new();
            for f in Family::ALL {
                match recorded_family(run_dir, kind, &tag, f) {
                    Ok((rib, _)) => {
                        ribs.insert(f, rib);
                    }
                    Err(e) => problems.push(e),
                }
            }
            (t, ribs)
        })
        .collect();
    Ok(Some((reads, problems)))
}
