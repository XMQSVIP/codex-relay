use super::*;

#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "Requires a running official Codex desktop; reads installation without saving configuration or sending model requests"]
async fn running_desktop_installation_is_recognized() {
    let snapshot = platform::discover().await.unwrap();
    let desktops = platform::desktop_owners(&snapshot);
    assert_eq!(desktops.len(), 1);
    let desktop = &desktops[0];
    let executable = PathBuf::from(desktop.executable.as_ref().unwrap());
    let archive = platform::macos::bundle(&executable)
        .unwrap()
        .join("Contents/Resources/app.asar");
    let installation = inspect_paths(
        InstallationPaths {
            desktop_executable: Some(executable),
            app_server_executable: process::desktop_backend(&snapshot, desktop.pid).unwrap(),
            archive: Some(archive),
        },
        false,
    )
    .await
    .unwrap();
    println!(
        "Detected desktop {} with backend {}",
        installation.client_info().unwrap().version,
        installation.app_server_executable.display()
    );
}

pub(super) fn cached_installation(path: &Path) -> Installation {
    Installation {
        format: 1,
        manually_configured: false,
        prepared_at: Value::Null,
        desktop_executable: Some(path.into()),
        app_server_executable: path.into(),
        app_server_sha256: "fixture".into(),
        archive: Some(path.into()),
        source_files: vec![],
        app_server_version: None,
        native_client_info: None,
    }
}

#[tokio::test]
#[ignore = "Requires BRIDGE_NATIVE_BINARY; isolated initialization only, no credentials or model requests"]
async fn standalone_binary_initializes_without_desktop() {
    let install = inspect_paths(
        InstallationPaths {
            app_server_executable: std::env::var_os("BRIDGE_NATIVE_BINARY").unwrap().into(),
            desktop_executable: None,
            archive: None,
        },
        true,
    )
    .await
    .unwrap();
    assert_eq!(install.client_info().unwrap().name, "codex_desktop");
    assert_eq!(install.client_info().unwrap().title, "Codex Desktop");
    assert_eq!(
        install.client_info().unwrap().version,
        install
            .app_server_version
            .as_ref()
            .unwrap()
            .strip_prefix("codex-cli ")
            .unwrap()
    );
    assert!(install.desktop_executable.is_none() && install.archive.is_none());
    validate(&install).await.unwrap();
}

#[test]
fn standalone_identity_uses_codex_version_and_rejects_invalid_metadata() {
    let info = standalone_client_info("codex-cli 0.163.0-alpha.11.2").unwrap();
    assert_eq!(info.name, "codex_desktop");
    assert_eq!(info.title, "Codex Desktop");
    assert_eq!(info.version, "0.163.0-alpha.11.2");
    for version in ["", "0.163.0", "codex-cli ", "codex-cli bad\r\nheader"] {
        assert!(standalone_client_info(version).is_err());
    }
}

#[test]
fn standalone_paths_require_only_codex_and_reject_partial_desktop_settings() {
    let directory = tempfile::tempdir().unwrap();
    let binary = directory.path().join("codex");
    std::fs::write(&binary, "fixture").unwrap();
    let mut paths = InstallationPaths {
        app_server_executable: binary.clone(),
        desktop_executable: None,
        archive: None,
    };
    paths.validate().unwrap();
    paths.desktop_executable = Some(binary);
    assert_eq!(paths.validate().unwrap_err().code, "INVALID_INPUT");
}

#[tokio::test]
async fn manual_paths_validate_all_files_and_archive_before_executing() {
    let directory = tempfile::tempdir().unwrap();
    let executable = directory.path().join("not-an-executable");
    std::fs::write(&executable, "fixture").unwrap();
    let paths = |path: PathBuf| InstallationPaths {
        desktop_executable: Some(executable.clone()),
        app_server_executable: executable.clone(),
        archive: Some(path),
    };
    for invalid in [
        PathBuf::new(),
        PathBuf::from("relative"),
        directory.path().to_owned(),
        directory.path().join("missing"),
    ] {
        assert_eq!(paths(invalid).validate().unwrap_err().code, "INVALID_INPUT");
    }
    // A malformed archive is rejected before trying to run the fake executable.
    let archive = directory.path().join("app.asar");
    std::fs::write(&archive, [0; 16]).unwrap();
    let error = prepare_paths(paths(archive), true).await.unwrap_err();
    #[cfg(not(target_os = "macos"))]
    assert_eq!(error.code, "ASAR_HEADER");
    #[cfg(target_os = "macos")]
    assert_eq!(error.code, "DESKTOP_PATH");
}

#[test]
#[ignore = "Requires BRIDGE_NATIVE_ARCHIVE; reads the installed archive without executing code or changing configuration"]
fn installed_archive_identity_is_recognized() {
    let archive = PathBuf::from(std::env::var_os("BRIDGE_NATIVE_ARCHIVE").unwrap());
    let inspected = inspect_archive(&archive).unwrap();
    assert!(inspected.shared_websocket);
    assert_eq!(inspected.native_client_info.name, "codex_desktop");
    assert_eq!(inspected.native_client_info.title, "Codex Desktop");
    assert!(!inspected.native_client_info.version.is_empty());
    println!(
        "Detected desktop {} from {} checked files",
        inspected.native_client_info.version,
        inspected.source_files.len()
    );
}
