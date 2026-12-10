//! `lab/xrd/measure.py`'s milestone logic on synthetic polls
//! (`lab/xrd/test_measure.py`): a layer is complete only when it holds the
//! whole table, never because urgent routes make up the count. Runs
//! `python3`; no lab, no router.

use std::path::Path;
use std::process::Command;

#[test]
fn xrd_measure_milestones() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lab/xrd/test_measure.py");
    let out = Command::new("python3")
        .arg(&script)
        .env_remove("IRONBGP_XRD_MEASURE")
        .output()
        .expect("python3");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "test_measure.py failed:\n{text}");
    assert!(text.contains("Ran 14 tests"), "unexpected output:\n{text}");
}
