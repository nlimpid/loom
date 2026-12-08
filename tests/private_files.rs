//! `loom.json` and `loom.db` hold tokens. They are created with the same
//! restriction as the daemon token, which is already 0600.

#[cfg(unix)]
#[test]
fn the_config_and_the_database_are_private() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("loom-private-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let cfg = loom::config::Config::default();
    let path = dir.join("loom.json");
    loom::config::save(&path, &cfg).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "loom.json is {mode:o}");

    let db = dir.join("loom.db");
    let store = loom::store::Store::open(&db).unwrap();
    drop(store);
    let mode = std::fs::metadata(&db).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "loom.db is {mode:o}");
    let _ = std::fs::remove_dir_all(&dir);
}
