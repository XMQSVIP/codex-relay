//! Persistent installation records and refresh rules. Inference uses the
//! prepared record; full verification belongs to setup and background checks.
use super::{
    Error, Installation, Result, check_worker, discover_installation, managed, prepare_standalone,
    reuse_only, validate, validation, validation_error,
};
use std::path::Path;

const CONFIG: &str = ".cache/launch-config.json";

pub async fn read() -> Result<Installation> {
    let bytes = tokio::fs::read(CONFIG)
        .await
        .map_err(|_| Error::new("LAUNCH_CONFIG", "当前目录尚未完成首次准备。请在“系统设置 → 环境与诊断”选择自动模式检测安装，或选择独立模式指定 Codex 路径。"))?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn paths_missing(installation: &Installation) -> bool {
    !installation.app_server_executable.is_file()
        || installation
            .desktop_executable
            .iter()
            .chain(installation.archive.iter())
            .any(|path| !path.is_file())
}

pub(crate) async fn check_saved(
    manager: &managed::Manager,
    cached: &Installation,
) -> Result<Installation> {
    let managed = manager
        .snapshot(Some(cached), |_| false)
        .active_version
        .is_some();
    let result = check_cached(cached, managed).await;
    validation::record(cached, &result);
    result
}

pub(super) async fn check_cached(cached: &Installation, managed: bool) -> Result<Installation> {
    if cached.format != 1 {
        return Err(Error::new(
            "LAUNCH_FORMAT",
            "原生安装记录格式无效，请重新检测安装。",
        ));
    }
    let missing = paths_missing(cached);
    if !missing {
        match validate(cached).await {
            Ok(()) => return Ok(cached.clone()),
            Err(e)
                if managed
                    || !matches!(
                        e.code.as_str(),
                        "CLI_VERSION" | "DESKTOP_VERSION" | "NATIVE_CLIENT_INFO"
                    ) =>
            {
                return Err(e);
            }
            Err(_) => {}
        }
    }
    if missing && (managed || cached.manually_configured) {
        return Err(validation::missing_error());
    }
    if cached.manually_configured {
        prepare_standalone(cached.app_server_executable.clone()).await
    } else {
        discover_installation().await
    }
}

/// Discover the installation on first use, or recover after Codex has been upgraded. Windows
/// installs use versioned paths for both the desktop package and app-server,
/// so an old launch-config can otherwise produce a generic process I/O error.
pub async fn read_with_refresh() -> Result<Installation> {
    refresh_installation(false, read().await, discover_installation()).await
}

/// Account setup can discover an in-place update before the next monitor poll.
pub(crate) async fn read_for_inspection() -> Result<Installation> {
    let cached = read().await;
    // Join a concurrent inspection. Ordinary inference never waits for a check.
    if let Ok(saved) = &cached
        && saved.manually_configured
        && let Some(error) = validation_error(saved)
        && error.code == "CLI_VERSION"
    {
        return rechecked_installation(saved, error).await;
    }
    let saved = refresh_installation(false, cached, discover_installation()).await?;
    if !saved.manually_configured {
        return check_cached(&saved, false).await;
    }
    match validate(&saved).await {
        Ok(()) => Ok(saved),
        Err(error) if saved.format == 1 && error.code == "CLI_VERSION" => {
            rechecked_installation(&saved, error).await
        }
        Err(error) => Err(error),
    }
}

async fn rechecked_installation(saved: &Installation, error: Error) -> Result<Installation> {
    // Managed binaries also have manually_configured set. Only the monitor
    // owns the management gate and can decide to re-prepare the same path.
    validation::recheck_changed(saved, error).await?;
    let current = read().await?;
    if !current.manually_configured || current.app_server_executable != saved.app_server_executable
    {
        return Err(Error::new(
            "DESKTOP_INSTALLATION_STALE",
            "检测期间原生安装已切换，请重新检测。",
        ));
    }
    check_worker(&current, None)?;
    validate(&current).await?;
    Ok(current)
}

pub(crate) async fn read_for_reuse() -> Result<Installation> {
    refresh_installation(true, read().await, discover_installation()).await
}

/// Slot selection can wait across an installation change. Only re-read the
/// saved configuration when a live host would actually be displaced.
pub(crate) async fn check_replacement(expected: &Installation) -> Result<()> {
    if read().await? != *expected {
        return Err(Error::new(
            "DESKTOP_INSTALLATION_STALE",
            "准备期间原生安装已切换，请重试。",
        ));
    }
    if paths_missing(expected) {
        validation::missing(expected);
        return Err(validation::missing_error());
    }
    check_worker(expected, None)
}

async fn refresh_installation(
    allow_reuse: bool,
    cached: Result<Installation>,
    preparation: impl std::future::Future<Output = Result<Installation>>,
) -> Result<Installation> {
    let installation = match cached {
        Err(error) if error.code == "LAUNCH_CONFIG" => return preparation.await,
        result => result?,
    };
    if let Some(error) = validation_error(&installation) {
        return if allow_reuse && reuse_only(&installation) {
            Ok(installation)
        } else {
            Err(error)
        };
    }
    if !paths_missing(&installation) {
        return Ok(installation);
    }
    if validation::missing(&installation) {
        check_worker(&installation, allow_reuse.then_some(&installation))?;
        return Ok(installation);
    }
    if installation.manually_configured {
        return Err(Error::new(
            "DESKTOP_PATH",
            "手动指定的原生安装文件不存在，请在“系统设置 → 环境与诊断”中更新路径。",
        ));
    }
    preparation.await.map_err(|error| {
        if matches!(
            error.code.as_str(),
            "DESKTOP_SELECTION" | "DESKTOP_BACKEND" | "WINDOWS_DISCOVERY"
        ) {
            Error::new(
                "DESKTOP_INSTALLATION_STALE",
                "原有 Codex 安装路径已失效。请检查安装后重新检测，或在“原生运行环境”选择独立模式指定 Codex 路径。",
            )
        } else {
            error
        }
    })
}

// Wake the monitor after a successful manual, managed or recovery install.
static SAVED: tokio::sync::Notify = tokio::sync::Notify::const_new();

pub(super) fn request_check() {
    SAVED.notify_one();
}

pub(crate) async fn wait_for_save() {
    SAVED.notified().await;
}

pub(super) async fn persist(installation: &Installation) -> Result<()> {
    tokio::fs::create_dir_all(".cache").await?;
    save_installation(installation, Path::new(CONFIG))
}

pub(super) fn save_installation(result: &Installation, path: &Path) -> Result<()> {
    // Replace only after every check succeeds; readers never see a partial configuration.
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    serde_json::to_writer_pretty(&mut file, result)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    request_check();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{
        NativeClientInfo, hash_file, standalone_client_info, tests::cached_installation,
    };
    use super::*;
    use sha2::{Digest, Sha256};

    #[tokio::test]
    async fn missing_installation_is_prepared_on_first_use_and_reports_discovery_errors() {
        let directory = tempfile::tempdir().unwrap();
        let prepared = cached_installation(directory.path());
        let result = refresh_installation(
            false,
            Err(Error::new("LAUNCH_CONFIG", "not prepared")),
            async { Ok(prepared.clone()) },
        )
        .await
        .unwrap();
        assert_eq!(result.app_server_executable, prepared.app_server_executable);
        let error = refresh_installation(
            false,
            Err(Error::new("LAUNCH_CONFIG", "not prepared")),
            async { Err(Error::new("DESKTOP_SELECTION", "installation not found")) },
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "DESKTOP_SELECTION");
        assert_eq!(error.message, "installation not found");
    }

    #[tokio::test]
    async fn cached_installation_is_reused_and_corrupt_cache_is_not_replaced() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("native");
        std::fs::write(&path, "fixture").unwrap();
        let result = refresh_installation(false, Ok(cached_installation(&path)), async {
            panic!("valid cache must not trigger discovery")
        })
        .await
        .unwrap();
        assert_eq!(result.app_server_executable, path);
        let error = refresh_installation(
            false,
            Err(Error::new("JSON_ERROR", "corrupt cache")),
            async { panic!("corrupt cache must not be silently replaced") },
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "JSON_ERROR");
    }

    #[tokio::test]
    async fn startup_preserves_verified_paths_and_rejects_changed_managed_binaries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("codex");
        std::fs::write(&path, b"fixture").unwrap();
        let mut cached = cached_installation(&path);
        cached.manually_configured = true;
        cached.archive = None;
        cached.desktop_executable = None;
        cached.app_server_sha256 = hex::encode(Sha256::digest(b"fixture"));
        cached.native_client_info = Some(standalone_client_info("codex-cli 1").unwrap());
        check_cached(&cached, false).await.unwrap();
        std::fs::write(&path, b"replacement").unwrap();
        assert_eq!(
            check_cached(&cached, true).await.unwrap_err().code,
            "CLI_VERSION"
        );
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            check_cached(&cached, false).await.unwrap_err().code,
            "INSTALLATION_MISSING"
        );
    }

    #[tokio::test]
    async fn standalone_configuration_persists_and_validates_without_desktop_files() {
        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("codex");
        std::fs::write(&binary, "fixture").unwrap();
        let mut install = cached_installation(&binary);
        install.manually_configured = true;
        install.desktop_executable = None;
        install.archive = None;
        install.app_server_sha256 = hash_file(&binary).unwrap();
        install.native_client_info = Some(NativeClientInfo {
            name: "codex_desktop".into(),
            title: "Codex Desktop".into(),
            version: "0.163.0".into(),
        });
        let path = directory.path().join("launch-config.json");
        std::fs::write(&path, "previous configuration").unwrap();
        save_installation(&install, &path).unwrap();
        let saved: Installation = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let runtime = saved.runtime_client_info().unwrap();
        assert_eq!(runtime.name, "Codex Desktop");
        assert_eq!(runtime.title, "Codex Desktop");
        assert_eq!(runtime.version, "0.163.0");
        assert_eq!(saved.client_info().unwrap().name, "codex_desktop");
        assert!(saved.manually_configured);
        assert!(saved.desktop_executable.is_none() && saved.archive.is_none());
        assert_eq!(
            saved.desktop_paths().unwrap_err().code,
            "DESKTOP_UNAVAILABLE"
        );
        validate(&saved).await.unwrap();
        refresh_installation(false, Ok(saved.clone()), async {
            panic!("standalone must not discover desktop")
        })
        .await
        .unwrap();
        std::fs::write(&binary, "changed").unwrap();
        assert_eq!(validate(&saved).await.unwrap_err().code, "CLI_VERSION");
    }

    #[tokio::test]
    async fn missing_manual_paths_never_fall_back_to_discovery() {
        let directory = tempfile::tempdir().unwrap();
        let mut cached = cached_installation(&directory.path().join("removed-native"));
        cached.manually_configured = true;
        let error = refresh_installation(false, Ok(cached), async {
            panic!("manual paths must not silently switch installations")
        })
        .await
        .unwrap_err();
        assert_eq!(error.code, "DESKTOP_PATH");
    }

    #[tokio::test]
    async fn missing_cached_paths_still_report_upgrade_recovery_guidance() {
        let directory = tempfile::tempdir().unwrap();
        let cached = cached_installation(&directory.path().join("removed-native"));
        let error = refresh_installation(false, Ok(cached), async {
            Err(Error::new("DESKTOP_SELECTION", "installation not found"))
        })
        .await
        .unwrap_err();
        assert_eq!(error.code, "DESKTOP_INSTALLATION_STALE");
    }
}
