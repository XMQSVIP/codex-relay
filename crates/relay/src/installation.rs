//! Native installation setup, validation and public entry points.
use crate::{
    error::{Error, Result},
    platform,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    io::Read,
    path::{Path, PathBuf},
};

mod archive;
mod cache;
#[cfg(any(windows, target_os = "macos", test))]
mod discovery;
pub(crate) mod managed;
mod process;
#[cfg(test)]
mod tests;
mod validation;

pub use archive::inspect_archive;
pub(crate) use cache::{
    check_replacement, check_saved, read_for_inspection, read_for_reuse, wait_for_save,
};
pub use cache::{read, read_with_refresh};
use process::running_desktop;
pub(crate) use validation::{check_worker, reuse_only, validation_error};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SourceFile {
    pub path: String,
    pub sha256: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct NativeClientInfo {
    pub name: String,
    pub title: String,
    pub version: String,
}

pub struct ArchiveInspection {
    pub source_files: Vec<SourceFile>,
    pub shared_websocket: bool,
    pub native_client_info: NativeClientInfo,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Installation {
    pub format: u32,
    #[serde(default)]
    pub manually_configured: bool,
    pub prepared_at: Value,
    pub desktop_executable: Option<PathBuf>,
    pub app_server_executable: PathBuf,
    pub app_server_sha256: String,
    pub archive: Option<PathBuf>,
    pub source_files: Vec<SourceFile>,
    #[serde(default)]
    pub app_server_version: Option<String>,
    #[serde(default)]
    pub native_client_info: Option<NativeClientInfo>,
}

impl Installation {
    pub(crate) fn same_runtime(&self, other: &Self) -> bool {
        self.app_server_sha256 == other.app_server_sha256
            && self.app_server_executable == other.app_server_executable
            && self.native_client_info == other.native_client_info
            && self.desktop_executable == other.desktop_executable
            && self.manually_configured == other.manually_configured
            && self.source_files == other.source_files
    }

    pub fn desktop_paths(&self) -> Result<(&Path, &Path)> {
        self.desktop_executable
            .as_deref()
            .zip(self.archive.as_deref())
            .ok_or_else(|| {
                Error::new(
                    "DESKTOP_UNAVAILABLE",
                    "当前为独立 Codex 模式，未配置桌面程序和应用归档；桌面调试不可用。",
                )
            })
    }
    pub fn client_info(&self) -> Result<&NativeClientInfo> {
        self.native_client_info.as_ref().ok_or_else(|| {
            Error::new(
                "NATIVE_CLIENT_INFO",
                "缺少原生客户端信息，请重新检测或设置安装路径。",
            )
        })
    }

    // The archive's --startup-client-info is for config discovery. Desktop uses
    // its display name for the live initialize handshake and originator.
    pub(crate) fn runtime_client_info(&self) -> Result<NativeClientInfo> {
        let mut info = self.client_info()?.clone();
        if info.name == "codex_desktop" && info.title == "Codex Desktop" {
            info.name.clone_from(&info.title);
        }
        Ok(info)
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct Stamp {
    length: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    inode: u64,
}

pub(crate) fn stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some(Stamp {
        length: meta.len(),
        modified: meta.modified().ok(),
        #[cfg(unix)]
        inode: std::os::unix::fs::MetadataExt::ino(&meta),
    })
}

async fn backend_digest(path: &Path) -> Result<String> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || hash_file(&path))
        .await
        .map_err(|_| Error::new("CLI_HASH", "原生程序摘要校验任务异常退出。"))?
}

pub fn hash_file(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = [0u8; 65536];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    Ok(hex::encode(hash.finish()))
}

pub async fn version(executable: &Path) -> Result<String> {
    query_version(executable, &mut false).await
}

async fn query_version(executable: &Path, in_use: &mut bool) -> Result<String> {
    use std::process::Stdio;
    let mut command = tokio::process::Command::new(executable);
    platform::hide(&mut command);
    let child = command
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    *in_use = true;
    let output = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait_with_output())
        .await
        .map_err(|_| Error::new("VERSION_TIMEOUT", "版本查询超时。"))??;
    *in_use = false;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() || !text.starts_with("codex-cli ") || text.len() > 128 {
        return Err(Error::new("VERSION_INVALID", "无法识别原生版本。"));
    }
    Ok(text)
}

pub async fn prepare(pid: Option<u32>) -> Result<Installation> {
    if let Some(pid) = pid {
        return prepare_paths(running_desktop(Some(pid)).await?, false).await;
    }
    // Explicit automatic setup can switch away from standalone mode, but must
    // never treat a manually selected executable as a verified desktop.
    #[cfg(any(windows, target_os = "macos"))]
    if let Ok(saved) = read().await
        && !saved.manually_configured
        && saved.desktop_paths().is_ok()
        && saved.format == 1
    {
        let result = cache::check_cached(&saved, false).await;
        validation::record(&saved, &result);
        if result.is_err() {
            cache::request_check();
        }
        return result;
    }
    discover_installation().await
}

async fn discover_installation() -> Result<Installation> {
    #[cfg(any(windows, target_os = "macos"))]
    let paths = discovery::automatic_paths().await?;
    #[cfg(not(any(windows, target_os = "macos")))]
    let paths = running_desktop(None).await?;
    prepare_paths(paths, false).await
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CodexPath {
    app_server_executable: PathBuf,
}

impl CodexPath {
    pub(crate) fn validate(&self) -> Result<()> {
        self.paths().validate()
    }

    fn paths(&self) -> InstallationPaths {
        InstallationPaths {
            app_server_executable: self.app_server_executable.clone(),
            desktop_executable: None,
            archive: None,
        }
    }
}

pub(crate) async fn prepare_codex(input: CodexPath) -> Result<Installation> {
    prepare_standalone(input.app_server_executable).await
}

/// Configure an isolated app-server without requiring a desktop installation.
pub async fn prepare_standalone(executable: PathBuf) -> Result<Installation> {
    prepare_paths(
        CodexPath {
            app_server_executable: executable,
        }
        .paths(),
        true,
    )
    .await
}

#[derive(Debug)]
struct InstallationPaths {
    desktop_executable: Option<PathBuf>,
    app_server_executable: PathBuf,
    archive: Option<PathBuf>,
}

impl InstallationPaths {
    fn validate(&self) -> Result<()> {
        if self.desktop_executable.is_some() != self.archive.is_some() {
            return Err(Error::new(
                "INVALID_INPUT",
                "桌面程序和应用归档需同时填写；独立 Codex 模式请同时留空。",
            ));
        }
        for (label, path) in [
            ("桌面程序", self.desktop_executable.as_ref()),
            ("Codex", Some(&self.app_server_executable)),
            ("应用归档", self.archive.as_ref()),
        ] {
            let Some(path) = path else {
                continue;
            };
            if !path.is_absolute() || !path.is_file() {
                return Err(Error::new(
                    "INVALID_INPUT",
                    &format!("{label}路径必须是中转站所在机器上已存在的文件绝对路径。"),
                ));
            }
        }
        Ok(())
    }
}

async fn prepare_paths(
    paths: InstallationPaths,
    manually_configured: bool,
) -> Result<Installation> {
    let result = inspect_paths(paths, manually_configured).await?;
    cache::persist(&result).await?;
    Ok(result)
}

async fn inspect_paths(
    paths: InstallationPaths,
    manually_configured: bool,
) -> Result<Installation> {
    inspect_checked_paths(paths, manually_configured, None, &mut ProbeFiles::default()).await
}

// A dropped future can signal a kill, but cannot confirm exit. Preserve only
// the directories of this probe while a process may still be using them.
#[derive(Default)]
struct ProbeFiles {
    staging: Option<tempfile::TempDir>,
    workspace: Option<tempfile::TempDir>,
    in_use: bool,
}

impl Drop for ProbeFiles {
    fn drop(&mut self) {
        if self.in_use {
            for dir in [self.staging.take(), self.workspace.take()]
                .into_iter()
                .flatten()
            {
                let _ = dir.keep();
            }
        }
    }
}

async fn inspect_checked_paths(
    paths: InstallationPaths,
    manually_configured: bool,
    expected_digest: Option<&str>,
    files: &mut ProbeFiles,
) -> Result<Installation> {
    paths.validate()?;
    let InstallationPaths {
        desktop_executable,
        app_server_executable,
        archive,
    } = paths;
    let (source_files, native_client_info) =
        if let Some((desktop, archive)) = desktop_executable.as_ref().zip(archive.as_ref()) {
            #[cfg(not(target_os = "macos"))]
            let _ = desktop;
            #[cfg(target_os = "macos")]
            platform::macos::validate_bundle(desktop, &app_server_executable, archive).await?;
            let inspection = inspect_archive(archive)?;
            if !inspection.shared_websocket {
                return Err(Error::new(
                    "DESKTOP_WS_UNSUPPORTED",
                    "安装版本不支持已知共享连接入口。",
                ));
            }
            (inspection.source_files, Some(inspection.native_client_info))
        } else {
            (vec![], None)
        };
    // Check managed binaries before even running --version. Reuse this digest for the record.
    let before = stamp(&app_server_executable);
    let app_server_sha256 = backend_digest(&app_server_executable).await?;
    if expected_digest.is_some_and(|expected| expected != app_server_sha256) {
        return Err(Error::new(
            "CODEX_INTEGRITY",
            "已安装程序的校验值不一致，请修复此版本。",
        ));
    }
    let app_server_version = query_version(&app_server_executable, &mut files.in_use).await?;
    let native_client_info = match native_client_info {
        Some(info) => info,
        None => standalone_client_info(&app_server_version)?,
    };
    let result = Installation {
        format: 1,
        manually_configured,
        prepared_at: crate::now_ms().into(),
        desktop_executable,
        app_server_sha256,
        app_server_version: Some(app_server_version),
        app_server_executable,
        archive,
        source_files,
        native_client_info: Some(native_client_info),
    };
    if result.desktop_executable.is_none() {
        verify_standalone(&result, files).await?;
    }
    if before.is_none() || stamp(&result.app_server_executable) != before {
        return Err(Error::new(
            "CODEX_CHANGED",
            "校验期间原生程序发生变化，请重试。",
        ));
    }
    Ok(result)
}

fn standalone_client_info(version: &str) -> Result<NativeClientInfo> {
    let version = version
        .strip_prefix("codex-cli ")
        .filter(|v| {
            !v.is_empty()
                && v.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
        })
        .ok_or_else(|| Error::new("VERSION_INVALID", "无法从 Codex 可执行文件读取有效版本。"))?;
    Ok(NativeClientInfo {
        name: "codex_desktop".into(),
        title: "Codex Desktop".into(),
        // Standalone mode has no Electron package: use the executable's real version.
        version: version.into(),
    })
}

async fn verify_standalone(installation: &Installation, files: &mut ProbeFiles) -> Result<()> {
    let directory = tempfile::Builder::new()
        .prefix("relay-installation-check-")
        .tempdir()?;
    let home = directory.path().join("home");
    tokio::fs::create_dir(&home).await?;
    let workspace = files.workspace.insert(directory);
    crate::backend::Backend::probe_direct(installation, workspace.path(), &home, &mut files.in_use)
        .await?;
    let workspace = files.workspace.take().unwrap();
    tokio::task::spawn_blocking(move || workspace.close())
        .await
        .map_err(|_| Error::new("CODEX_CLEANUP", "清理安装校验目录的任务异常退出。"))??;
    Ok(())
}

pub async fn validate(installation: &Installation) -> Result<()> {
    if installation.format != 1
        || backend_digest(&installation.app_server_executable).await?
            != installation.app_server_sha256
    {
        return Err(Error::new(
            "CLI_VERSION",
            "原生后端已变化，请重新检测安装。",
        ));
    }
    if installation.desktop_executable.is_none() && installation.archive.is_none() {
        installation.client_info()?;
        return Ok(());
    }
    validate_desktop(installation).await
}

#[cfg(not(any(windows, target_os = "macos")))]
async fn validate_desktop(_: &Installation) -> Result<()> {
    Err(Error::new(
        "DESKTOP_UNAVAILABLE",
        "当前平台仅支持独立 Codex 模式，请重新配置 Codex 路径。",
    ))
}

#[cfg(any(windows, target_os = "macos"))]
async fn validate_desktop(installation: &Installation) -> Result<()> {
    let (desktop_executable, archive) = installation.desktop_paths()?;
    #[cfg(windows)]
    if !installation.manually_configured {
        let expected = discovery::windows_app().await?.join(
            desktop_executable
                .file_name()
                .ok_or_else(|| Error::new("DESKTOP_VERSION", "桌面路径无效。"))?,
        );
        if !expected
            .to_string_lossy()
            .eq_ignore_ascii_case(&desktop_executable.to_string_lossy())
        {
            return Err(Error::new("DESKTOP_VERSION", "桌面安装版本已变化。"));
        }
    }
    #[cfg(target_os = "macos")]
    platform::macos::validate_bundle(
        desktop_executable,
        &installation.app_server_executable,
        archive,
    )
    .await?;
    let inspection = inspect_archive(archive)?;
    let mut saved = installation.source_files.clone();
    saved.sort_by(|a, b| a.path.cmp(&b.path));
    if !inspection.shared_websocket
        || inspection.source_files != saved
        || &inspection.native_client_info != installation.client_info()?
    {
        return Err(Error::new(
            "DESKTOP_VERSION",
            "桌面协议或客户端信息已变化，请重新检测安装。",
        ));
    }
    Ok(())
}
