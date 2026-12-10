//! `lab/xrd-restart/restart.py`'s verdict logic on synthetic router answers
//! (`lab/xrd-restart/test_restart.py`): when the router's table was short and
//! for how long, kept against flushed, which routes the RIB installed again,
//! and which log and trace lines belong to the speaker's session. Runs
//! `python3`; no lab, no router.

use std::path::Path;
use std::process::Command;

#[test]
fn xrd_restart_verdicts() {
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lab/xrd-restart/test_restart.py");
    let out = Command::new("python3")
        .arg(&script)
        .env_remove("IRONBGP_XRD_RESTART")
        .output()
        .expect("python3");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "test_restart.py failed:\n{text}");
    assert!(text.contains("Ran 28 tests"), "unexpected output:\n{text}");
}
