//! A `loom.json` that will not parse is not an empty config. `loom server
//! add` used to read it as none and write a file holding only the server it
//! was adding, which drops the bearer tokens the broken file still had.

use std::process::Command;

#[test]
fn a_broken_config_is_not_replaced_by_an_add() {
    let dir = std::env::temp_dir().join(format!("loom-broken-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("loom.json");
    std::fs::write(&path, "{\n  \"servers\": []\n,\n}\n").unwrap();
    let before = std::fs::read_to_string(&path).unwrap();

    let bin = env!("CARGO_BIN_EXE_loom");
    let out = Command::new(bin)
        .args([
            "--home",
            &dir.display().to_string(),
            "server",
            "add",
            "gamma",
            "--",
            "echo",
            "g",
        ])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "an add over a broken file succeeded: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("parsing"), "{err}");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        before,
        "the broken file was rewritten"
    );

    let listed = Command::new(bin)
        .args(["--home", &dir.display().to_string(), "server", "list"])
        .output()
        .unwrap();
    assert!(
        !listed.status.success(),
        "a list over a broken file succeeded"
    );
    let err = String::from_utf8_lossy(&listed.stderr);
    assert!(
        !err.contains("no servers"),
        "a broken file read as no servers: {err}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    let _ = std::fs::remove_dir_all(&dir);
}
