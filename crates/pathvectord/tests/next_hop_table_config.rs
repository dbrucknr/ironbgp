//! Issue #300: the daemon does not start with a `fib_table` of its own and no
//! `next_hop_table`, and says what to add.

use std::process::Command;

#[test]
fn a_config_without_next_hop_table_is_refused_with_the_choices() {
    let dir = std::env::temp_dir().join(format!("pathvectord-nht-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("pathvectord.toml");
    std::fs::write(
        &path,
        "[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0.1\"\nfib_table = 100\n",
    )
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_pathvectord"))
        .arg(&path)
        .output()
        .expect("run pathvectord");
    std::fs::remove_dir_all(&dir).unwrap();

    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("invalid config"), "{stderr}");
    for expected in [
        "fib_table = 100",
        "next_hop_table = 254",
        "next_hop_table = 100",
        "next_hop_table = 0",
    ] {
        assert!(stderr.contains(expected), "{expected}: {stderr}");
    }
}
