//! Locate the desktop's bundled backend without launching the desktop.
//! Only return candidates here. inspect_paths verifies them before execution and persistence.
use super::InstallationPaths;
#[cfg(any(windows, target_os = "macos"))]
use super::{Error, Result};
use std::path::{Path, PathBuf};

fn bundled_paths(
    desktop: PathBuf,
    resources: &Path,
    backends: &[&str],
) -> Option<InstallationPaths> {
    let archive = resources.join("app.asar");
    if !desktop.is_file() || !archive.is_file() {
        return None;
    }
    let backend = backends
        .iter()
        .map(|name| resources.join(name))
        .find(|p| p.is_file())?;
    Some(InstallationPaths {
        desktop_executable: Some(desktop),
        app_server_executable: backend,
        archive: Some(archive),
    })
}

#[cfg(windows)]
pub(super) async fn windows_app() -> Result<PathBuf> {
    let location = crate::platform::powershell(
        r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$p = Get-AppxPackage -Name 'OpenAI.Codex' | Sort-Object Version -Descending | Select-Object -First 1
if ($p) { $p.InstallLocation }
"#,
        &[],
    )
    .await?;
    let root = PathBuf::from(location);
    if !root.is_absolute() {
        return Err(not_found());
    }
    Ok(root.join("app"))
}

#[cfg(any(windows, test))]
fn windows_paths(app: &Path) -> Option<InstallationPaths> {
    let desktop = ["ChatGPT.exe", "Codex.exe"]
        .iter()
        .map(|name| app.join(name))
        .find(|p| p.is_file())?;
    bundled_paths(
        desktop,
        &app.join("resources"),
        &["codex-cli/bin/codex.exe", "codex.exe"],
    )
}

#[cfg(windows)]
async fn installed() -> Result<Option<InstallationPaths>> {
    let app = windows_app().await?;
    Ok(windows_paths(&app))
}

#[cfg(any(target_os = "macos", test))]
fn macos_paths(bundle: &Path, desktop: PathBuf) -> Option<InstallationPaths> {
    // bin/codex can be a shell launcher. Use the signed Mach-O inside CodexCLI.app.
    bundled_paths(
        desktop,
        &bundle.join("Contents/Resources"),
        &["codex-cli/CodexCLI.app/Contents/MacOS/codex", "codex"],
    )
}

#[cfg(target_os = "macos")]
async fn find_bundle(roots: Vec<PathBuf>) -> Result<Option<InstallationPaths>> {
    use crate::platform::macos;
    for root in roots {
        if !root.is_absolute() || !root.join("Contents/Info.plist").is_file() {
            continue;
        }
        let desktop = match macos::bundle_executable(&root).await {
            Ok(path) => path,
            Err(error) if error.code == "DESKTOP_IDENTITY" => continue,
            Err(error) => return Err(error),
        };
        if let Some(paths) = macos_paths(&root, desktop) {
            return Ok(Some(paths));
        }
    }
    Ok(None)
}

#[cfg(target_os = "macos")]
async fn installed() -> Result<Option<InstallationPaths>> {
    let dirs = std::iter::once(PathBuf::from("/Applications"))
        .chain(std::env::var_os("HOME").map(|home| PathBuf::from(home).join("Applications")));
    let standard = dirs.flat_map(|dir| {
        ["Codex.app", "ChatGPT.app", "Codex Desktop.app"].map(|name| dir.join(name))
    });
    if let Some(paths) = find_bundle(standard.collect()).await? {
        return Ok(Some(paths));
    }
    // Spotlight also finds renamed or relocated apps. It may be disabled.
    let matches = crate::platform::macos::output(
        "/usr/bin/mdfind",
        &["-0", "kMDItemCFBundleIdentifier == 'com.openai.codex'"],
    )
    .await
    .unwrap_or_default();
    find_bundle(
        matches
            .split('\0')
            .filter(|p| p.ends_with(".app"))
            .map(PathBuf::from)
            .collect(),
    )
    .await
}

#[cfg(any(windows, target_os = "macos"))]
pub(super) async fn automatic_paths() -> Result<InstallationPaths> {
    if let Some(paths) = installed().await? {
        return Ok(paths);
    }
    // Keep support for unusual layouts without relying on a process in normal installs.
    let paths = super::running_desktop(None).await.map_err(|error| {
        if matches!(error.code.as_str(), "DESKTOP_SELECTION" | "DESKTOP_BACKEND") {
            not_found()
        } else {
            error
        }
    })?;
    #[cfg(windows)]
    {
        // A Store update can leave an older desktop running from the previous package.
        let app = windows_app().await?;
        if !paths
            .desktop_executable
            .as_ref()
            .is_some_and(|exe| exe.starts_with(&app))
            || !paths.app_server_executable.starts_with(&app)
        {
            return Err(not_found());
        }
    }
    Ok(paths)
}

#[cfg(any(windows, target_os = "macos"))]
fn not_found() -> Error {
    Error::new(
        "DESKTOP_SELECTION",
        "未找到官方 Codex 安装。请确认已安装官方桌面应用，或在“原生运行环境”选择独立模式指定 Codex 路径。",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(root: &Path, name: &str) -> PathBuf {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"fixture").unwrap();
        path
    }

    #[test]
    fn macos_uses_bundled_binary_and_requires_matching_archive() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Custom Name.app");
        let desktop = fixture(&root, "Contents/MacOS/ChatGPT");
        let resources = root.join("Contents/Resources");
        fixture(&resources, "codex-cli/bin/codex");
        let backend = fixture(&resources, "codex-cli/CodexCLI.app/Contents/MacOS/codex");
        assert!(macos_paths(&root, desktop.clone()).is_none());
        fixture(&resources, "app.asar");
        assert_eq!(
            macos_paths(&root, desktop.clone())
                .unwrap()
                .app_server_executable,
            backend
        );
        std::fs::remove_file(backend).unwrap();
        assert!(macos_paths(&root, desktop.clone()).is_none());
        let flat = fixture(&resources, "codex");
        assert_eq!(
            macos_paths(&root, desktop).unwrap().app_server_executable,
            flat
        );
    }

    #[test]
    fn windows_resolves_only_files_in_the_selected_package() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("WindowsApps/OpenAI.Codex_2/app");
        let desktop = fixture(&app, "ChatGPT.exe");
        let archive = fixture(&app, "resources/app.asar");
        fixture(
            dir.path(),
            "WindowsApps/OpenAI.Codex_1/app/resources/codex.exe",
        );
        assert!(windows_paths(&app).is_none());
        let flat = fixture(&app, "resources/codex.exe");
        let paths = windows_paths(&app).unwrap();
        assert_eq!(paths.desktop_executable, Some(desktop));
        assert_eq!(paths.archive, Some(archive));
        assert_eq!(paths.app_server_executable, flat);
        let nested = fixture(&app, "resources/codex-cli/bin/codex.exe");
        assert_eq!(windows_paths(&app).unwrap().app_server_executable, nested);
    }

    #[test]
    fn windows_requires_a_desktop_and_archive_alongside_the_cli() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("Codex Package/app");
        fixture(&app, "resources/codex.exe");
        let archive = fixture(&app, "resources/app.asar");
        assert!(windows_paths(&app).is_none());
        let desktop = fixture(&app, "Codex.exe");
        assert_eq!(
            windows_paths(&app).unwrap().desktop_executable,
            Some(desktop)
        );
        std::fs::remove_file(archive).unwrap();
        assert!(windows_paths(&app).is_none());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn renamed_bundles_require_codex_identity_and_a_local_executable_name() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = |name: &str, id: &str, executable: &str| {
            let root = dir.path().join(name);
            fixture(&root, "Contents/Resources/app.asar");
            fixture(&root, "Contents/Resources/codex");
            fixture(&root, "Contents/MacOS/ChatGPT");
            std::fs::write(
                root.join("Contents/Info.plist"),
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
                <plist version="1.0"><dict>
                    <key>CFBundleIdentifier</key><string>{id}</string>
                    <key>CFBundleExecutable</key><string>{executable}</string>
                </dict></plist>"#
                ),
            )
            .unwrap();
            root
        };
        let unrelated = bundle("Codex.app", "example.unrelated", "ChatGPT");
        let invalid = bundle("Invalid.app", "com.openai.codex", "../MacOS/ChatGPT");
        let valid = bundle("Renamed Desktop.app", "com.openai.codex", "ChatGPT");
        let paths = find_bundle(vec![unrelated, invalid, valid.clone()])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            paths.desktop_executable,
            Some(valid.join("Contents/MacOS/ChatGPT"))
        );
        assert_eq!(
            paths.app_server_executable,
            valid.join("Contents/Resources/codex")
        );
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[tokio::test]
    #[ignore = "Requires an installed official desktop, no process discovery or configuration writes"]
    async fn installed_desktop_without_process_discovery() {
        let paths = installed().await.unwrap().expect("desktop installation");
        let installation = super::super::inspect_paths(paths, false).await.unwrap();
        super::super::validate(&installation).await.unwrap();
        println!(
            "Verified {} with {}",
            installation.client_info().unwrap().version,
            installation.app_server_executable.display()
        );
    }
}
