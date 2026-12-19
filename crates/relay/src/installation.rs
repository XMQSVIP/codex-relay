use crate::{
    error::{Error, Result},
    platform,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

#[cfg(any(windows, target_os = "macos", test))]
mod discovery;
pub(crate) mod managed;
mod validation;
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

fn has_native_client_info(network_source: &str) -> bool {
    // Match observed desktop identity declarations, without executing bundle code.
    // 26.1016 embeds clientInfo in initialize; 26.1021 serializes the same identity
    // as --startup-client-info when reading the native startup configuration.
    // 26.1027 keeps the startup declaration but moves it into early-bootstrap chunks.
    ['`', '"', '\''].iter().any(|q| {
        network_source.contains(&format!(
            "clientInfo:{{name:{q}codex_desktop{q},title:{q}Codex Desktop{q},version:"
        ))
            || network_source.contains(&format!(
                "{q}--startup-client-info{q},JSON.stringify({{name:{q}codex_desktop{q},title:{q}Codex Desktop{q},version:"
            ))
    })
}

fn native_client_info(package: &Value, network_source: &str) -> Result<NativeClientInfo> {
    let version = package["version"].as_str().filter(|v| {
        !v.is_empty()
            && v.len() <= 128
            && v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
    });
    if !has_native_client_info(network_source)
        || package["name"] != "openai-codex-electron"
        || package["productName"] != "Codex"
        || version.is_none()
    {
        return Err(Error::new(
            "NATIVE_CLIENT_INFO",
            "无法识别安装包的原生桌面客户端信息；需要适配当前版本。",
        ));
    }
    Ok(NativeClientInfo {
        name: "codex_desktop".into(),
        title: "Codex Desktop".into(),
        // Electron app.getVersion() reads package.json, not the Appx or CLI version.
        version: version.unwrap().into(),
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

pub fn inspect_archive(path: &Path) -> Result<ArchiveInspection> {
    let mut file = std::fs::File::open(path)?;
    let length = file.metadata()?.len();
    let mut prefix = [0u8; 16];
    file.read_exact(&mut prefix)?;
    let number = |i| u32::from_le_bytes(prefix[i..i + 4].try_into().unwrap()) as u64;
    let header_size = number(4);
    let json_size = number(12);
    if number(0) != 4
        || !(8..=32 * 1024 * 1024).contains(&header_size)
        || json_size > header_size - 8
        || 8 + header_size > length
    {
        return Err(Error::new("ASAR_HEADER", "应用归档头无效。"));
    }
    let mut bytes = vec![0; json_size as usize];
    file.read_exact(&mut bytes)?;
    let header: Value = serde_json::from_slice(&bytes)?;
    let data_start = 8 + header_size;
    let (offset, size) = archive_entry(&header["files"]["package.json"])?;
    if size > 1024 * 1024 {
        return Err(Error::new("ASAR_SIZE", "应用包元数据大小超限。"));
    }
    let package_bytes = read_archive_bytes(&mut file, data_start, offset, size, length)?;
    let package: Value = serde_json::from_slice(&package_bytes)?;
    let main = package["main"]
        .as_str()
        .unwrap_or("")
        .trim_start_matches("./");
    if main.is_empty()
        || main.contains(['\\', ':'])
        || main
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(Error::new("ASAR_ENTRY", "应用包启动入口无效。"));
    }
    let source_directory = main
        .rsplit_once('/')
        .map_or("", |(directory, _)| &main[..directory.len() + 1]);
    let mut entries = Vec::new();
    fn visit(
        node: &Value,
        path: &str,
        depth: usize,
        source_directory: &str,
        entries: &mut Vec<(String, u64, u64)>,
    ) -> Result<()> {
        if depth > 32 {
            return Err(Error::new("ASAR_DEPTH", "应用归档层级超限。"));
        }
        if let Some(files) = node.get("files").and_then(Value::as_object) {
            for (name, child) in files {
                if name.contains(['/', '\\']) || name == ".." {
                    return Err(Error::new("ASAR_PATH", "应用归档路径无效。"));
                }
                // Dependencies are not application startup declarations, even for a root entrypoint.
                if name == "node_modules" {
                    continue;
                }
                visit(
                    child,
                    &if path.is_empty() {
                        name.clone()
                    } else {
                        format!("{path}/{name}")
                    },
                    depth + 1,
                    source_directory,
                    entries,
                )?;
            }
        } else if path.starts_with(source_directory)
            && [".js", ".cjs", ".mjs"]
                .iter()
                .any(|suffix| path.ends_with(suffix))
            && node.get("unpacked") != Some(&Value::Bool(true))
        {
            if entries.len() >= 256 {
                return Err(Error::new("ASAR_AMBIGUOUS", "归档候选文件过多。"));
            }
            let (offset, size) = archive_entry(node)?;
            entries.push((path.into(), offset, size));
        }
        Ok(())
    }
    visit(&header, "", 0, source_directory, &mut entries)?;
    if entries.iter().map(|(_, _, size)| size).sum::<u64>() > 128 * 1024 * 1024 {
        return Err(Error::new("ASAR_SIZE", "归档候选文件总大小超限。"));
    }
    if !entries.iter().any(|(path, _, _)| path == main) {
        return Err(Error::new(
            "ASAR_ENTRY",
            "应用包启动入口不在可读取的脚本中。",
        ));
    }
    let mut files = vec![SourceFile {
        path: "package.json".into(),
        sha256: hex::encode(Sha256::digest(&package_bytes)),
    }];
    let mut websocket = false;
    let mut network_source = None;
    for (path, offset, size) in entries {
        let bytes = read_archive_bytes(&mut file, data_start, offset, size, length)?;
        let source = String::from_utf8_lossy(&bytes);
        websocket |= source.contains("CODEX_APP_SERVER_WS_URL")
            && source.contains("CODEX_APP_SERVER_FORCE_CLI");
        if has_native_client_info(&source) && network_source.replace(source.into_owned()).is_some()
        {
            return Err(Error::new(
                "ASAR_AMBIGUOUS",
                "存在多个原生客户端初始化文件。",
            ));
        }
        files.push(SourceFile {
            path,
            sha256: hex::encode(Sha256::digest(&bytes)),
        });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(ArchiveInspection {
        source_files: files,
        shared_websocket: websocket,
        native_client_info: native_client_info(&package, network_source.as_deref().unwrap_or(""))?,
    })
}

fn archive_entry(node: &Value) -> Result<(u64, u64)> {
    let offset = node["offset"]
        .as_str()
        .and_then(|v| v.parse::<u64>().ok())
        .ok_or_else(|| Error::new("ASAR_OFFSET", "归档偏移无效。"))?;
    let size = node["size"]
        .as_u64()
        .filter(|s| *s <= 32 * 1024 * 1024)
        .ok_or_else(|| Error::new("ASAR_OFFSET", "归档大小无效。"))?;
    if node.get("unpacked") == Some(&Value::Bool(true)) {
        return Err(Error::new("ASAR_PATH", "应用元数据必须位于归档内。"));
    }
    Ok((offset, size))
}

fn read_archive_bytes(
    file: &mut std::fs::File,
    data_start: u64,
    offset: u64,
    size: u64,
    length: u64,
) -> Result<Vec<u8>> {
    let start = data_start
        .checked_add(offset)
        .ok_or_else(|| Error::new("ASAR_OFFSET", "归档偏移溢出。"))?;
    if start.checked_add(size).is_none_or(|end| end > length) {
        return Err(Error::new("ASAR_OFFSET", "归档偏移越界。"));
    }
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = vec![0; size as usize];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

pub async fn read() -> Result<Installation> {
    let bytes = tokio::fs::read(".cache/launch-config.json")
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

async fn check_cached(cached: &Installation, managed: bool) -> Result<Installation> {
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

/// Account setup already performs a full check. Recover an automatic install
/// updated in place since the last monitor poll, without changing manual paths.
pub(crate) async fn read_for_inspection() -> Result<Installation> {
    let saved = read_with_refresh().await?;
    if saved.manually_configured {
        validate(&saved).await?;
        Ok(saved)
    } else {
        check_cached(&saved, false).await
    }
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

pub async fn version(executable: &Path) -> Result<String> {
    let mut command = tokio::process::Command::new(executable);
    platform::hide(&mut command);
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        command.arg("--version").kill_on_drop(true).output(),
    )
    .await
    .map_err(|_| Error::new("VERSION_TIMEOUT", "版本查询超时。"))??;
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
        let result = check_cached(&saved, false).await;
        validation::record(&saved, &result);
        if result.is_err() {
            SAVED.notify_one();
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

async fn running_desktop(pid: Option<u32>) -> Result<InstallationPaths> {
    let snapshot = platform::discover().await?;
    let pid = match pid {
        Some(pid) => Some(pid),
        None => match std::env::var("CODEX_APP_TOOLS_PIPE_PATH") {
            Ok(pipe) => platform::pipe_owner(&pipe).await.ok(),
            Err(_) => None,
        },
    };
    let desktops: Vec<_> = platform::desktop_owners(&snapshot)
        .into_iter()
        .filter(|d| pid.is_none_or(|pid| pid == d.pid))
        .collect();
    if desktops.len() != 1 {
        return Err(Error::new(
            "DESKTOP_SELECTION",
            "无法确定唯一桌面，请指定 --desktop-pid。",
        ));
    }
    let desktop = &desktops[0];
    let app_server_executable = desktop_backend(&snapshot, desktop.pid)?;
    let desktop_executable = PathBuf::from(desktop.executable.as_ref().unwrap());
    #[cfg(target_os = "macos")]
    let archive = platform::macos::bundle(&desktop_executable)?.join("Contents/Resources/app.asar");
    #[cfg(not(target_os = "macos"))]
    let archive = desktop_executable
        .parent()
        .unwrap()
        .join("resources/app.asar");
    if [&desktop_executable, &app_server_executable, &archive]
        .iter()
        .any(|p| matches!(p.try_exists(), Ok(false)))
    {
        return Err(validation::missing_error());
    }
    Ok(InstallationPaths {
        desktop_executable: Some(desktop_executable),
        app_server_executable,
        archive: Some(archive),
    })
}

fn desktop_backend(snapshot: &platform::Snapshot, desktop_pid: u32) -> Result<PathBuf> {
    let processes: std::collections::HashMap<_, _> =
        snapshot.processes.iter().map(|p| (p.pid, p)).collect();
    let mut backends: Vec<_> = snapshot
        .processes
        .iter()
        .filter(|p| {
            if !p.is_app_server {
                return false;
            }
            let mut parent_pid = p.parent_pid;
            // Bound traversal even if a changing process snapshot contains a cycle.
            for _ in 0..processes.len() {
                if parent_pid == desktop_pid {
                    return true;
                }
                let Some(parent) = processes.get(&parent_pid) else {
                    break;
                };
                // An app-server's own children belong to its turns, not the desktop.
                if parent.is_app_server {
                    break;
                }
                parent_pid = parent.parent_pid;
            }
            false
        })
        .collect();
    // Recent desktops run more than one app-server from the same signed binary.
    backends.sort_by(|a, b| a.executable.cmp(&b.executable));
    backends.dedup_by(|a, b| a.executable == b.executable);
    if backends.len() != 1 {
        return Err(Error::new(
            "DESKTOP_BACKEND",
            if backends.is_empty() {
                "未找到指定桌面进程使用的 app-server 后端。可省略 --desktop-pid 自动检测安装。"
            } else {
                "检测到桌面使用多个不同路径的 app-server 后端，无法唯一确定安装。请省略 --desktop-pid 自动检测安装，或选择独立模式指定 Codex 路径。"
            },
        ));
    }
    Ok(PathBuf::from(backends[0].executable.as_ref().ok_or_else(
        || Error::new("DESKTOP_BACKEND", "无法读取后端路径。"),
    )?))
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
    tokio::fs::create_dir_all(".cache").await?;
    save_installation(&result, Path::new(".cache/launch-config.json"))?;
    Ok(result)
}

async fn inspect_paths(
    paths: InstallationPaths,
    manually_configured: bool,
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
    let app_server_version = version(&app_server_executable).await?;
    let native_client_info = match native_client_info {
        Some(info) => info,
        None => standalone_client_info(&app_server_version)?,
    };
    let result = Installation {
        format: 1,
        manually_configured,
        prepared_at: crate::now_ms().into(),
        desktop_executable,
        app_server_sha256: backend_digest(&app_server_executable).await?,
        app_server_version: Some(app_server_version),
        app_server_executable,
        archive,
        source_files,
        native_client_info: Some(native_client_info),
    };
    if result.desktop_executable.is_none() {
        verify_standalone(&result).await?;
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

// Wake the monitor after a successful manual, managed or recovery install.
static SAVED: tokio::sync::Notify = tokio::sync::Notify::const_new();

pub(crate) async fn wait_for_save() {
    SAVED.notified().await;
}

fn save_installation(result: &Installation, path: &Path) -> Result<()> {
    // Replace only after every check succeeds; readers never see a partial configuration.
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    serde_json::to_writer_pretty(&mut file, result)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    SAVED.notify_one();
    Ok(())
}

async fn verify_standalone(installation: &Installation) -> Result<()> {
    // Keep the directory on failed/cancelled startup; it must not be deleted before
    // the owned process tree has confirmed exit. No account or model is used here.
    let directory = tempfile::Builder::new()
        .prefix("relay-installation-check-")
        .tempdir()?
        .keep();
    let home = directory.join("home");
    tokio::fs::create_dir(&home).await?;
    let backend =
        crate::backend::Backend::start_direct(installation, &directory, Some(&home)).await?;
    backend.stop().await?;
    tokio::fs::remove_dir_all(&directory).await?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn process(
        pid: u32,
        parent_pid: u32,
        executable: &str,
        is_app_server: bool,
    ) -> platform::Process {
        platform::Process {
            pid,
            parent_pid,
            name: Path::new(executable)
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            executable: Some(executable.into()),
            is_app_server,
        }
    }

    #[test]
    fn desktop_backend_follows_helpers_and_deduplicates_the_same_binary() {
        let mut snapshot = platform::Snapshot {
            processes: vec![
                process(10, 1, "/app/ChatGPT", false),
                process(11, 10, "/app/codex", true),
            ],
            pipes: vec![],
            listeners: vec![],
        };
        assert_eq!(
            desktop_backend(&snapshot, 10).unwrap(),
            Path::new("/app/codex")
        );
        snapshot.processes.extend([
            process(12, 10, "/app/Codex (Aperitif)", false),
            process(13, 12, "/app/Codex (Aperitif)", false),
            process(14, 13, "/app/codex", true),
            // Servers launched by turns and by other desktops must not count.
            process(15, 14, "/bin/zsh", false),
            process(16, 15, "/other/codex", true),
            process(20, 1, "/other/ChatGPT", false),
            process(21, 20, "/other/codex", true),
        ]);
        assert_eq!(
            desktop_backend(&snapshot, 10).unwrap(),
            Path::new("/app/codex")
        );
        snapshot.processes.retain(|p| p.pid != 11);
        assert_eq!(
            desktop_backend(&snapshot, 10).unwrap(),
            Path::new("/app/codex")
        );
        assert_eq!(
            desktop_backend(&snapshot, 20).unwrap(),
            Path::new("/other/codex")
        );
    }

    #[test]
    fn desktop_backend_rejects_ambiguous_missing_and_cyclic_processes() {
        let mut snapshot = platform::Snapshot {
            processes: vec![
                process(10, 1, "/app/ChatGPT", false),
                process(11, 10, "/app/codex", true),
                process(12, 10, "/different/codex", true),
            ],
            pipes: vec![],
            listeners: vec![],
        };
        let error = desktop_backend(&snapshot, 10).unwrap_err();
        assert_eq!(error.code, "DESKTOP_BACKEND");
        assert!(error.message.contains("多个不同路径"));
        snapshot.processes.retain(|p| p.pid == 10);
        snapshot.processes.extend([
            process(13, 99, "/app/codex", true),
            process(14, 15, "/app/helper", false),
            process(15, 14, "/app/helper", false),
            process(16, 14, "/app/codex", true),
        ]);
        let error = desktop_backend(&snapshot, 10).unwrap_err();
        assert_eq!(error.code, "DESKTOP_BACKEND");
        assert!(error.message.contains("未找到"));
        snapshot.processes.push(process(17, 10, "/app/codex", true));
        snapshot.processes.last_mut().unwrap().executable = None;
        assert_eq!(
            desktop_backend(&snapshot, 10).unwrap_err().message,
            "无法读取后端路径。"
        );
    }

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
                app_server_executable: desktop_backend(&snapshot, desktop.pid).unwrap(),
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

    #[test]
    fn startup_client_info_accepts_observed_identity_and_rejects_unrelated_literals() {
        let package =
            json!({"name":"openai-codex-electron","productName":"Codex","version":"26.1021.31345"});
        // Reduced from application-network-startup-B4Wezh-6.js in 26.1021.
        let source = "let n=[`--print-startup-config`,`--startup-client-info`,JSON.stringify({name:`codex_desktop`,title:`Codex Desktop`,version:t})]";
        for quote in ["`", "\"", "'"] {
            let source = source.replace('`', quote);
            let info = native_client_info(&package, &source).unwrap();
            assert_eq!(
                info,
                NativeClientInfo {
                    name: "codex_desktop".into(),
                    title: "Codex Desktop".into(),
                    version: "26.1021.31345".into(),
                }
            );
        }
        for source in [
            source.replace("--startup-client-info", "--unrelated-option"),
            source.replace("JSON.stringify", "unrelated"),
            source.replace("codex_desktop", "other_client"),
            source.replace("Codex Desktop", "Other Client"),
            "let name=`codex_desktop`,title=`Codex Desktop`,flag=`--startup-client-info`;".into(),
        ] {
            assert_eq!(
                native_client_info(&package, &source).unwrap_err().code,
                "NATIVE_CLIENT_INFO"
            );
        }
        for (field, value) in [
            ("name", "other-package"),
            ("productName", "Other"),
            ("version", ""),
            ("version", "bad\r\nheader"),
        ] {
            let mut invalid = package.clone();
            invalid[field] = value.into();
            assert!(native_client_info(&invalid, source).is_err());
        }
    }

    #[test]
    fn archive_inspection_records_startup_identity_and_source_hash() {
        let package = serde_json::to_vec(&json!({"name":"openai-codex-electron","productName":"Codex","version":"26.1021.31345","main":".vite/build/application-network-startup-fixture.js"})).unwrap();
        let source = b"let n=[`--startup-client-info`,JSON.stringify({name:`codex_desktop`,title:`Codex Desktop`,version:t})];const ws=`CODEX_APP_SERVER_WS_URL`,cli=`CODEX_APP_SERVER_FORCE_CLI`;";
        let entry = "application-network-startup-fixture.js";
        let header = serde_json::to_vec(&json!({"files":{
            "package.json":{"offset":"0","size":package.len()},
            ".vite":{"files":{"build":{"files":{entry:{"offset":package.len().to_string(),"size":source.len()}}}}}
        }})).unwrap();
        let aligned = (header.len() + 3) & !3;
        let mut bytes = Vec::new();
        for n in [
            4,
            8 + aligned as u32,
            4 + aligned as u32,
            header.len() as u32,
        ] {
            bytes.extend_from_slice(&n.to_le_bytes());
        }
        bytes.extend_from_slice(&header);
        bytes.resize(16 + aligned, 0);
        bytes.extend_from_slice(&package);
        bytes.extend_from_slice(source);
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("app.asar");
        std::fs::write(&archive, bytes).unwrap();
        let inspected = inspect_archive(&archive).unwrap();
        assert!(inspected.shared_websocket);
        assert_eq!(inspected.native_client_info.version, "26.1021.31345");
        assert_eq!(inspected.source_files.len(), 2);
        assert!(inspected.source_files.contains(&SourceFile {
            path: format!(".vite/build/{entry}"),
            sha256: hex::encode(Sha256::digest(source)),
        }));
    }

    #[test]
    fn bootstrap_archive_finds_identity_among_chunks_and_rejects_ambiguity() {
        // Reduced from early-bootstrap-824-e56448c7829c41c2.js in 26.1027.
        let source = "async function k(e,t){let r=[\"--print-startup-config\",\"--startup-client-info\",JSON.stringify({name:\"codex_desktop\",title:\"Codex Desktop\",version:t})]}const ws=\"CODEX_APP_SERVER_WS_URL\",cli=\"CODEX_APP_SERVER_FORCE_CLI\";";
        let unrelated = "let name=\"codex_desktop\",title=\"Codex Desktop\";";
        let names: Vec<_> = (0..18)
            .map(|i| format!("early-bootstrap-{i}-fixture.js"))
            .collect();
        let mut scripts: Vec<_> = names
            .iter()
            .map(|name| (name.as_str(), unrelated))
            .collect();
        scripts[8].1 = source;
        let (_temp, archive) = bootstrap_archive_fixture(&scripts);
        let inspected = inspect_archive(&archive).unwrap();
        assert!(inspected.shared_websocket);
        assert_eq!(inspected.native_client_info.version, "26.1027.30824");
        assert_eq!(inspected.source_files.len(), 19);
        assert!(inspected.source_files.contains(&SourceFile {
            path: format!(".vite/build/{}", names[8]),
            sha256: hex::encode(Sha256::digest(source.as_bytes())),
        }));

        let (_temp, archive) = bootstrap_archive_fixture(&[("early-bootstrap.js", source)]);
        assert!(inspect_archive(&archive).is_ok());
        scripts[9].1 = source;
        let (_temp, archive) = bootstrap_archive_fixture(&scripts);
        assert_eq!(
            inspect_archive(&archive).err().unwrap().code,
            "ASAR_AMBIGUOUS"
        );
        let (_temp, archive) =
            bootstrap_archive_fixture(&[("early-bootstrap-824-fixture.js", unrelated)]);
        assert_eq!(
            inspect_archive(&archive).err().unwrap().code,
            "NATIVE_CLIENT_INFO"
        );
        let (_temp, archive) = bootstrap_archive_fixture(&[("unrelated.js", source)]);
        assert!(inspect_archive(&archive).is_ok());
    }

    #[test]
    fn archive_discovers_renamed_entry_directory_and_modules_by_content() {
        let source = "clientInfo:{name:`codex_desktop`,title:`Codex Desktop`,version:r};const ws=`CODEX_APP_SERVER_WS_URL`,cli=`CODEX_APP_SERVER_FORCE_CLI`;";
        for main in ["changed/runtime/start.cjs", "start.js"] {
            let directory = main
                .rsplit_once('/')
                .map_or("", |(prefix, _)| &main[..prefix.len() + 1]);
            let chunk = format!("{directory}chunks/arbitrary-new-name.mjs");
            let dependency = format!("{directory}node_modules/dependency/index.js");
            let (_temp, archive) = application_archive_fixture(
                &format!("./{main}"),
                &[(main, ""), (&chunk, source), (&dependency, source)],
            );
            let inspected = inspect_archive(&archive).unwrap();
            assert!(inspected.shared_websocket);
            assert_eq!(inspected.native_client_info.version, "26.1027.30824");
            assert_eq!(inspected.source_files.len(), 3);
        }
        // Identity literals in renderer files outside the entry directory are not startup evidence.
        let (_temp, archive) = application_archive_fixture(
            "runtime/main.js",
            &[("runtime/main.js", ""), ("renderer/app.js", source)],
        );
        assert_eq!(
            inspect_archive(&archive).err().unwrap().code,
            "NATIVE_CLIENT_INFO"
        );
        for main in [
            "",
            "../main.js",
            "/main.js",
            "C:/main.js",
            "runtime/missing.js",
        ] {
            let (_temp, archive) =
                application_archive_fixture(main, &[("runtime/main.js", source)]);
            assert_eq!(inspect_archive(&archive).err().unwrap().code, "ASAR_ENTRY");
        }
    }

    #[test]
    fn bootstrap_archive_keeps_candidate_count_and_total_size_bounded() {
        let names: Vec<_> = (0..257)
            .map(|i| format!("early-bootstrap-{i}-fixture.js"))
            .collect();
        let scripts: Vec<_> = names.iter().map(|name| (name.as_str(), "")).collect();
        let (_temp, archive) = bootstrap_archive_fixture(&scripts);
        assert_eq!(
            inspect_archive(&archive).err().unwrap().code,
            "ASAR_AMBIGUOUS"
        );
        let package =
            serde_json::to_vec(&json!({"main":".vite/build/early-bootstrap-0-fixture.js"}))
                .unwrap();
        let files: serde_json::Map<_, _> = (0..5)
            .map(|i| {
                (
                    format!("early-bootstrap-{i}-fixture.js"),
                    json!({"offset":"0","size":32 * 1024 * 1024}),
                )
            })
            .collect();
        let (_temp, archive) = write_archive_fixture(
            json!({"files":{
                "package.json":{"offset":"0","size":package.len()},
                ".vite":{"files":{"build":{"files":files}}}
            }}),
            &package,
        );
        assert_eq!(inspect_archive(&archive).err().unwrap().code, "ASAR_SIZE");
    }

    fn bootstrap_archive_fixture(scripts: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
        let paths: Vec<_> = scripts
            .iter()
            .map(|(name, _)| format!(".vite/build/{name}"))
            .collect();
        let scripts: Vec<_> = paths
            .iter()
            .zip(scripts)
            .map(|(path, (_, source))| (path.as_str(), *source))
            .collect();
        application_archive_fixture(&paths[0], &scripts)
    }

    fn application_archive_fixture(
        main: &str,
        scripts: &[(&str, &str)],
    ) -> (tempfile::TempDir, PathBuf) {
        let mut contents = serde_json::to_vec(&json!({"name":"openai-codex-electron","productName":"Codex","version":"26.1027.30824","main":main})).unwrap();
        let mut header = json!({"files":{"package.json":{"offset":"0","size":contents.len()}}});
        for (path, source) in scripts {
            let mut parent = &mut header;
            let parts: Vec<_> = path.split('/').collect();
            for part in &parts[..parts.len() - 1] {
                parent = parent["files"]
                    .as_object_mut()
                    .unwrap()
                    .entry(*part)
                    .or_insert_with(|| json!({"files":{}}));
            }
            parent["files"][parts[parts.len() - 1]] =
                json!({"offset":contents.len().to_string(),"size":source.len()});
            contents.extend_from_slice(source.as_bytes());
        }
        write_archive_fixture(header, &contents)
    }

    fn write_archive_fixture(header: Value, contents: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let header = serde_json::to_vec(&header).unwrap();
        let aligned = (header.len() + 3) & !3;
        let mut bytes = Vec::new();
        for n in [
            4,
            8 + aligned as u32,
            4 + aligned as u32,
            header.len() as u32,
        ] {
            bytes.extend_from_slice(&n.to_le_bytes());
        }
        bytes.extend_from_slice(&header);
        bytes.resize(16 + aligned, 0);
        bytes.extend_from_slice(contents);
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("app.asar");
        std::fs::write(&archive, bytes).unwrap();
        (temp, archive)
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

    #[test]
    fn native_identity_uses_desktop_package_version_and_requires_known_initializer() {
        let package =
            json!({"name":"openai-codex-electron","productName":"Codex","version":"26.1016.51333"});
        let source = "clientInfo:{name:`codex_desktop`,title:`Codex Desktop`,version:r}";
        let info = native_client_info(&package, source).unwrap();
        assert_eq!(info.version, "26.1016.51333");
        assert_eq!(info.name, "codex_desktop");
        assert!(native_client_info(&package, "").is_err());
        assert!(
            native_client_info(&package, &source.replace("codex_desktop", "unrecognized")).is_err()
        );
        assert!(native_client_info(&json!({"version":"0.163.0"}), source).is_err());
        let mut invalid = package;
        invalid["version"] = "bad\r\nheader".into();
        assert!(native_client_info(&invalid, source).is_err());
    }
}
