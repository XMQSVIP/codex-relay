//! Exercise automatic setup in an isolated working directory, never the user's cache.
#![cfg(any(windows, target_os = "macos"))]

use codex_relay::installation::Installation;
use std::{fs, process::Command};

#[test]
#[ignore = "Requires the official Codex desktop installed. No login or model requests."]
fn automatic_setup_reuses_cache_and_refreshes_changed_installations() {
    let work = tempfile::tempdir().unwrap();
    let cache = work.path().join(".cache/launch-config.json");
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_codex-relay"))
            .current_dir(work.path())
            .arg("prepare")
            .args(args)
            .output()
            .unwrap()
    };
    let prepare = || {
        let result = run(&[]);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        serde_json::from_slice::<Installation>(&fs::read(&cache).unwrap()).unwrap()
    };
    let initial = prepare();
    assert!(!initial.manually_configured);
    initial.desktop_paths().unwrap();
    assert_eq!(
        prepare(),
        initial,
        "a valid cache must retain its generation"
    );

    let mut changed = initial.clone();
    changed.app_server_sha256 = "outdated".into();
    let mut moved = initial.clone();
    moved.app_server_executable = work.path().join("removed");
    let mut upgraded = initial.clone();
    upgraded.native_client_info.as_mut().unwrap().version = "0.0.1".into();
    for stale in [changed, moved, upgraded] {
        fs::write(&cache, serde_json::to_vec(&stale).unwrap()).unwrap();
        let mut refreshed = prepare();
        assert_ne!(refreshed.prepared_at, initial.prepared_at);
        refreshed.prepared_at = initial.prepared_at.clone();
        assert_eq!(refreshed, initial);
    }

    let before = fs::read(&cache).unwrap();
    assert!(!run(&["--desktop-pid", "0"]).status.success());
    assert_eq!(fs::read(&cache).unwrap(), before);
}
