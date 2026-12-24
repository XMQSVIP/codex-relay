//! Versioned Codex installations. Downloads never overwrite a running binary.
use super::{
    Installation, InstallationPaths, ProbeFiles, cache::save_installation, inspect_checked_paths,
};
use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

mod archive;
mod download;
mod repair;
mod retention;
mod staging;
mod target;
pub(crate) use download::Candidate;
use target::Target;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::{mock_latest, release as test_release, staged_extraction};

const DAY_MS: u64 = 24 * 60 * 60 * 1000;
const RETRY_MS: u64 = 60 * 60 * 1000;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Action {
    Check,
    Install,
    Activate,
    Repair,
    Remove,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Operation {
    pub id: Uuid,
    pub action: Action,
    pub phase: String,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub started_at: u64,
    pub finished_at: Option<u64>,
    pub message: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VersionView {
    pub version: String,
    pub installed_at: u64,
    pub in_use: bool,
    pub needs_repair: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct View {
    pub supported: bool,
    pub auto_upgrade: bool,
    pub platform: &'static str,
    pub architecture: Option<String>,
    pub active_version: Option<String>,
    pub latest_version: Option<String>,
    pub download_url: Option<String>,
    pub checked_at: Option<u64>,
    pub last_attempt_at: Option<u64>,
    pub versions: Vec<VersionView>,
    pub operation: Option<Operation>,
    pub error: Option<Error>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Cache {
    #[serde(default)]
    auto_upgrade: bool,
    #[serde(default)]
    github_asset: bool,
    latest_version: Option<String>,
    checked_at: Option<u64>,
    attempted_at: Option<u64>,
    failed: bool,
}

impl Cache {
    fn load(root: &Path) -> Option<Self> {
        let cache = read_json::<Self>(&root.join("check.json"))
            .ok()?
            .unwrap_or_default();
        cache
            .latest_version
            .as_deref()
            .is_none_or(|v| version(v).is_some())
            .then_some(cache)
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Release {
    version: String,
    installed_at: u64,
    executable: String,
    sha256: String,
    integrity: String,
}

struct Runtime {
    cache: Cache,
    releases: Vec<Release>,
    invalid_binaries: std::collections::HashSet<String>,
    pending_cleanup: Vec<String>,
    operation: Option<Operation>,
    cancel: Option<CancellationToken>,
    error: Option<Error>,
}

pub(crate) struct Manager {
    root: PathBuf,
    config: PathBuf,
    target: Option<Target>,
    runtime: Mutex<Runtime>,
    registry: download::Registry,
}

pub(crate) struct VersionLock(File);

impl Drop for VersionLock {
    fn drop(&mut self) {
        // A concurrent process launch can briefly inherit the descriptor before
        // exec. Release the lock at the end of our operation, not on last close.
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

pub(crate) struct Run {
    manager: Arc<Manager>,
    id: Uuid,
    pub cancel: CancellationToken,
    original_config: Option<Vec<u8>>,
    lock: Arc<VersionLock>,
    finished: bool,
}

impl Manager {
    pub(crate) fn open(root: PathBuf, config: PathBuf) -> Self {
        let target = Target::host();
        let cache = Cache::load(&root);
        let error = cache.is_none().then(|| {
            Error::new(
                "CODEX_STATE",
                "更新检查记录无法读取，自动升级已关闭，请重新检查更新。",
            )
        });
        let mut releases = Vec::new();
        if let Ok(entries) = std::fs::read_dir(root.join("versions")) {
            for entry in entries.flatten() {
                let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if version(&name).is_some() {
                    if let Ok(release) = read_record(&root, &name) {
                        releases.push(release);
                    }
                }
            }
        }
        let pending_cleanup = retention::pending(&root, &releases);
        Self {
            root,
            config,
            target,
            runtime: Mutex::new(Runtime {
                cache: cache.unwrap_or_default(),
                releases,
                invalid_binaries: Default::default(),
                pending_cleanup,
                operation: None,
                cancel: None,
                error,
            }),
            registry: download::Registry::official(),
        }
    }

    pub(crate) fn snapshot(
        &self,
        installation: Option<&Installation>,
        in_use: impl Fn(&Path) -> bool,
    ) -> View {
        let selected = installation.map(|install| {
            install
                .app_server_executable
                .canonicalize()
                .unwrap_or_else(|_| install.app_server_executable.clone())
        });
        let state = self.runtime.lock().unwrap();
        let active_version = selected
            .as_ref()
            .and_then(|selected| {
                state.releases.iter().find(|release| {
                    let executable = self
                        .root
                        .join("versions")
                        .join(&release.version)
                        .join(&release.executable);
                    executable == *selected
                        || executable.canonicalize().as_ref().ok() == Some(selected)
                })
            })
            .map(|release| release.version.clone());
        let active_corrupt = installation
            .and_then(super::validation_error)
            .is_some_and(|error| error.code == "CLI_VERSION");
        let mut versions: Vec<_> = state
            .releases
            .iter()
            .map(|release| VersionView {
                version: release.version.clone(),
                installed_at: release.installed_at,
                in_use: in_use(&self.root.join("versions").join(&release.version)),
                needs_repair: state.invalid_binaries.contains(&release.version)
                    || (active_corrupt && active_version.as_ref() == Some(&release.version))
                    || !self
                        .root
                        .join("versions")
                        .join(&release.version)
                        .join(&release.executable)
                        .is_file(),
            })
            .collect();
        versions.sort_by_key(|release| std::cmp::Reverse(version(&release.version)));
        View {
            supported: self.target.is_some(),
            auto_upgrade: state.cache.auto_upgrade,
            platform: std::env::consts::OS,
            architecture: self.target.map(|t| t.arch.to_owned()),
            active_version,
            latest_version: state.cache.latest_version.clone(),
            download_url: state.cache.latest_version.as_ref().zip(self.target).map(
                |(v, target)| {
                    if state.cache.github_asset {
                        return target.asset_url(v);
                    }
                    format!(
                        "https://registry.npmjs.org/@openai/codex/-/codex-{}.tgz",
                        target.npm_version(v)
                    )
                },
            ),
            checked_at: state.cache.checked_at,
            last_attempt_at: state.cache.attempted_at,
            versions,
            operation: state.operation.clone(),
            error: state.error.clone(),
        }
    }

    pub(crate) fn due(&self, now: u64) -> bool {
        if self.target.is_none() {
            return false;
        }
        let state = self.runtime.lock().unwrap();
        // Desktop users keep local detection without online checks until they opt in.
        if self.target.is_some_and(|t| t.os != "linux")
            && state.releases.is_empty()
            && state.cache.attempted_at.is_none()
        {
            return false;
        }
        let delay = if state.cache.failed { RETRY_MS } else { DAY_MS };
        state.cancel.is_none()
            && state
                .cache
                .attempted_at
                .is_none_or(|at| now.checked_sub(at).is_none_or(|elapsed| elapsed >= delay))
    }

    pub(crate) fn validate_action(&self, action: Action, selected: Option<&str>) -> Result<()> {
        if selected.is_some_and(|value| version(value).is_none())
            || (action == Action::Check && selected.is_some())
            || (matches!(action, Action::Activate | Action::Remove | Action::Repair)
                && selected.is_none())
        {
            return Err(Error::new("INVALID_INPUT", "请选择有效的 Codex 稳定版本。"));
        }
        target::supported(self.target)?;
        Ok(())
    }

    async fn prepare_lock(&self) -> Result<VersionLock> {
        target::supported(self.target)?;
        tokio::fs::create_dir_all(&self.root).await?;
        crate::platform::protect_directory(&self.root).await?;
        self.lock_versions()
    }

    pub(crate) async fn set_auto_upgrade(&self, enabled: bool) -> Result<()> {
        let _lock = self.prepare_lock().await?;
        let mut cache = Cache::load(&self.root).unwrap_or_default();
        cache.auto_upgrade = enabled;
        write_json(&self.root.join("check.json"), &cache)?;
        self.runtime.lock().unwrap().cache = cache;
        Ok(())
    }

    pub(crate) async fn begin(
        self: &Arc<Self>,
        action: Action,
        shutdown: &CancellationToken,
    ) -> Result<Run> {
        if shutdown.is_cancelled() {
            return Err(cancelled());
        }
        let lock = self.prepare_lock().await?;
        tokio::fs::create_dir_all(self.root.join("versions")).await?;
        crate::platform::protect_directory(&self.root.join("versions")).await?;
        let original_config = config_bytes(&self.config)?;
        let cancel = shutdown.child_token();
        let id = Uuid::new_v4();
        let mut state = self.runtime.lock().unwrap();
        if state.cancel.is_some() {
            return Err(Error::new("BUSY", "已有 Codex 安装任务在运行。"));
        }
        state.error = None;
        state.cancel = Some(cancel.clone());
        state.operation = Some(Operation {
            id,
            action,
            phase: "checking".into(),
            downloaded_bytes: 0,
            total_bytes: None,
            started_at: crate::now_ms(),
            finished_at: None,
            message: "正在准备…".into(),
        });
        Ok(Run {
            manager: self.clone(),
            id,
            cancel,
            original_config,
            lock: Arc::new(lock),
            finished: false,
        })
    }

    pub(crate) fn lock_versions(&self) -> Result<VersionLock> {
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.root.join("install.lock"))?;
        fs2::FileExt::try_lock_exclusive(&lock)
            .map_err(|_| Error::new("BUSY", "已有 Codex 安装任务在运行。"))?;
        Ok(VersionLock(lock))
    }

    pub(crate) fn cancel(&self, id: Uuid) -> Result<()> {
        let state = self.runtime.lock().unwrap();
        if state.operation.as_ref().is_none_or(|op| op.id != id) || state.cancel.is_none() {
            return Err(Error::new("NOT_FOUND", "该安装任务已结束。"));
        }
        if state
            .operation
            .as_ref()
            .is_some_and(|op| matches!(op.phase.as_str(), "activating" | "removing"))
        {
            return Err(Error::new("BUSY", "正在完成版本切换或删除，请等待完成。"));
        }
        state.cancel.as_ref().unwrap().cancel();
        Ok(())
    }

    pub(crate) async fn check(&self, run: &Run) -> Result<Candidate> {
        run.phase("checking", "正在检查官方稳定版…");
        // Another process may have disabled upgrades since startup. Reload
        // under install.lock before writing the check record or acting on it.
        let mut cache = Cache::load(&self.root).unwrap_or_default();
        cache.attempted_at = Some(crate::now_ms());
        cache.failed = true;
        self.runtime.lock().unwrap().cache = cache;
        self.save_cache()?;
        let latest = self
            .registry
            .latest(target::supported(self.target)?, &run.cancel)
            .await?;
        run.check_cancelled()?;
        {
            let mut state = self.runtime.lock().unwrap();
            state.cache.latest_version = Some(latest.version.clone());
            state.cache.github_asset = latest.github_asset();
            state.cache.checked_at = Some(crate::now_ms());
            state.cache.failed = false;
        }
        self.save_cache()?;
        Ok(latest)
    }

    fn save_cache(&self) -> Result<()> {
        let cache = self.runtime.lock().unwrap().cache.clone();
        write_json(&self.root.join("check.json"), &cache)
    }

    pub(crate) async fn install(&self, run: &Run, candidate: Candidate) -> Result<Installation> {
        let selected = candidate.version.as_str();
        if let Some(saved) = run.original_installation()
            && let Some(current) = self.snapshot(Some(&saved), |_| false).active_version
            && version(selected) < version(&current)
        {
            return Err(Error::new(
                "CODEX_DOWNGRADE",
                "当前版本高于更新源版本。需要回退时，请在已安装版本中选择启用。",
            ));
        }
        let destination = self.root.join("versions").join(selected);
        if destination.try_exists()? {
            return self.validate_installed(run, selected).await;
        }
        let (staging, release, mut installation) = self.stage(run, candidate).await?;
        write_json(&staging.path().join("relay-release.json"), &release)?;
        run.check_cancelled()?;
        std::fs::rename(staging.path(), &destination)?;
        installation.app_server_executable = destination.join(&release.executable);
        installation.prepared_at = release.installed_at.into();
        let mut state = self.runtime.lock().unwrap();
        state.releases.retain(|r| r.version != release.version);
        state.invalid_binaries.remove(&release.version);
        state.releases.push(release);
        Ok(installation)
    }

    async fn stage(
        &self,
        run: &Run,
        candidate: Candidate,
    ) -> Result<(tempfile::TempDir, Release, Installation)> {
        let selected = candidate.version.as_str();
        let target = target::supported(self.target)?;
        let staging = staging::create(&self.root)?;
        let (package, archive) = self
            .registry
            .fetch(selected, candidate.source, target, staging.path(), run)
            .await?;
        run.phase("extracting", "校验通过，正在解压运行文件…");
        let cancel = run.cancel.clone();
        let single = package.single_binary();
        // Dropping the async operation does not stop a blocking extraction.
        let lock = run.lock.clone();
        let (staging, executable) = tokio::task::spawn_blocking(move || {
            let _lock = lock;
            if single {
                archive::decompress(archive.path(), staging.path(), target, &cancel)?;
            } else {
                archive::extract(archive.path(), staging.path(), target, &cancel)?;
            }
            // Only publish the extracted program, never the downloaded archive.
            archive.close()?;
            let executable = archive::executable(staging.path(), target)?;
            Ok::<_, Error>((staging, executable))
        })
        .await
        .map_err(|_| Error::new("CODEX_EXTRACT", "解压任务异常退出。"))??;
        run.check_cancelled()?;
        run.phase("starting", "正在隔离启动 Codex，校验版本和协议…");
        // Let validation finish even on cancellation so it can confirm process exit.
        let mut files = ProbeFiles::default();
        let path = files.staging.insert(staging).path().join(&executable);
        let installation = inspect_checked_paths(
            InstallationPaths {
                desktop_executable: None,
                archive: None,
                app_server_executable: path,
            },
            true,
            None,
            &mut files,
        )
        .await?;
        run.check_cancelled()?;
        if installation.app_server_version.as_deref()
            != Some(format!("codex-cli {selected}").as_str())
        {
            return Err(Error::new(
                "CODEX_VERSION",
                "下载程序的实际版本与官方发布记录不一致。",
            ));
        }
        let release = Release {
            version: selected.into(),
            installed_at: crate::now_ms(),
            executable,
            sha256: installation.app_server_sha256.clone(),
            integrity: package.integrity,
        };
        Ok((files.staging.take().unwrap(), release, installation))
    }

    pub(crate) async fn validate_installed(
        &self,
        run: &Run,
        selected: &str,
    ) -> Result<Installation> {
        run.phase("starting", "正在校验并启动已安装的 Codex…");
        let release = read_release(&self.root, selected)?;
        let directory = self.root.join("versions").join(selected);
        let executable = directory.join(&release.executable);
        let installation = inspect_checked_paths(
            InstallationPaths {
                desktop_executable: None,
                archive: None,
                app_server_executable: executable,
            },
            true,
            Some(&release.sha256),
            &mut ProbeFiles::default(),
        )
        .await
        .inspect_err(|error| {
            if error.code == "CODEX_INTEGRITY" {
                self.mark_invalid(selected);
            }
        })?;
        run.check_cancelled()?;
        if installation.app_server_version.as_deref()
            != Some(format!("codex-cli {selected}").as_str())
        {
            return Err(Error::new("CODEX_VERSION", "已安装程序的版本不匹配。"));
        }
        // Use the current validation time, not the original download date.
        self.runtime
            .lock()
            .unwrap()
            .invalid_binaries
            .remove(selected);
        Ok(installation)
    }

    fn mark_invalid(&self, selected: &str) {
        self.runtime
            .lock()
            .unwrap()
            .invalid_binaries
            .insert(selected.to_owned());
    }

    // Metadata checks bracket the switch. A delayed upgrade additionally hashes
    // the executable after reaching idle, without holding the scheduling mutex.
    pub(crate) fn candidate_stamp(&self, installation: &Installation) -> Result<super::Stamp> {
        let selected = installation
            .app_server_version
            .as_deref()
            .and_then(|v| v.strip_prefix("codex-cli "))
            .ok_or_else(|| Error::new("CODEX_VERSION", "托管版本号无效。"))?;
        let record = read_release(&self.root, selected)?;
        let executable = self
            .root
            .join("versions")
            .join(selected)
            .join(record.executable);
        if executable != installation.app_server_executable
            || installation.app_server_sha256 != record.sha256
        {
            return Err(Error::new("CODEX_CHANGED", "版本记录已变化，未切换版本。"));
        }
        super::stamp(&executable).ok_or_else(super::validation::missing_error)
    }

    pub(crate) async fn verify_digest(&self, installation: &Installation) -> Result<()> {
        if super::backend_digest(&installation.app_server_executable).await?
            != installation.app_server_sha256
        {
            if let Some(selected) = installation
                .app_server_version
                .as_deref()
                .and_then(|v| v.strip_prefix("codex-cli "))
            {
                self.mark_invalid(selected);
            }
            return Err(Error::new(
                "CODEX_INTEGRITY",
                "托管程序的校验值不一致，请修复此版本。",
            ));
        }
        Ok(())
    }

    /// Check before interrupting any account, then again just before committing.
    pub(crate) fn check_activation(&self, run: &Run) -> Result<()> {
        run.check_cancelled()?;
        if config_bytes(&self.config)? != run.original_config {
            return Err(Error::new(
                "CONFIG_CONFLICT",
                "安装期间原生路径已被修改；新版已保留，请重新选择启用。",
            ));
        }
        Ok(())
    }

    pub(crate) fn activate(&self, run: &Run, installation: &Installation) -> Result<()> {
        self.check_activation(run)?;
        std::fs::create_dir_all(self.config.parent().unwrap())?;
        save_installation(installation, &self.config)
    }

    pub(crate) fn version_directory(&self, selected: &str) -> Result<PathBuf> {
        read_record(&self.root, selected)?;
        Ok(self.root.join("versions").join(selected))
    }

    /// Rename while admission is locked; the slower recursive removal follows outside it.
    pub(crate) fn detach(&self, cancel: &CancellationToken, selected: &str) -> Result<PathBuf> {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        let directory = self.version_directory(selected)?;
        if let Some(bytes) = config_bytes(&self.config)? {
            let installation: Installation = serde_json::from_slice(&bytes)?;
            let selected = installation
                .app_server_executable
                .canonicalize()
                .unwrap_or(installation.app_server_executable);
            if selected.starts_with(&directory) || selected.starts_with(directory.canonicalize()?) {
                return Err(Error::new(
                    "CODEX_CURRENT_VERSION",
                    "当前启用的版本不能删除，请先启用其他版本。",
                ));
            }
        }
        let trash = staging::retire(&self.root, &directory)?;
        let mut state = self.runtime.lock().unwrap();
        state.releases.retain(|release| release.version != selected);
        state.invalid_binaries.remove(selected);
        state.pending_cleanup.retain(|v| v != selected);
        Ok(trash)
    }
}

impl Run {
    pub(crate) fn id(&self) -> Uuid {
        self.id
    }

    fn original_installation(&self) -> Option<Installation> {
        serde_json::from_slice(self.original_config.as_deref()?).ok()
    }

    // A standalone symlink pointing into the managed directory is still external.
    fn matches_release(&self, saved: &Installation, selected: &str) -> Result<bool> {
        let root = &self.manager.root;
        let directory = root.join("versions").join(selected);
        if saved.format != 1
            || !saved.manually_configured
            || saved.desktop_executable.is_some()
            || saved.archive.is_some()
            || !saved.app_server_executable.starts_with(&directory)
        {
            return Ok(false);
        }
        let release = read_release(root, selected)?;
        Ok(
            saved.app_server_executable == directory.join(release.executable)
                && saved.app_server_sha256 == release.sha256,
        )
    }

    /// An unchanged selection needs neither an isolated launch nor an account pause.
    pub(crate) async fn already_active(&self, selected: &str) -> Result<bool> {
        let Some(saved) = self.original_installation() else {
            return Ok(false);
        };
        let version = format!("codex-cli {selected}");
        if saved.app_server_version.as_deref() != Some(&version)
            || !saved.source_files.is_empty()
            || saved.native_client_info != Some(super::standalone_client_info(&version)?)
            || !self.matches_release(&saved, selected)?
        {
            return Ok(false);
        }
        self.manager.check_activation(self)?;
        let before = self.manager.candidate_stamp(&saved)?;
        self.manager.verify_digest(&saved).await?;
        self.manager.check_activation(self)?;
        if self.manager.candidate_stamp(&saved)? != before {
            return Err(Error::new(
                "CODEX_CHANGED",
                "校验期间托管程序已变化，请重试。",
            ));
        }
        self.manager
            .runtime
            .lock()
            .unwrap()
            .invalid_binaries
            .remove(selected);
        Ok(true)
    }

    /// Continue the scheduled check under the same lock, task id and cancellation token.
    pub(crate) fn start_auto_upgrade(&self, latest: &str) -> Result<bool> {
        self.check_cancelled()?;
        if !self.manager.runtime.lock().unwrap().cache.auto_upgrade {
            return Ok(false);
        }
        let Some(saved) = self.original_installation() else {
            return Ok(false);
        };
        let Some(current) = saved
            .app_server_version
            .as_deref()
            .and_then(|v| v.strip_prefix("codex-cli "))
        else {
            return Ok(false);
        };
        let (Some(installed), Some(candidate)) = (version(current), version(latest)) else {
            return Ok(false);
        };
        if candidate <= installed
            || !self.matches_release(&saved, current)?
            || retention::rolled_back(&self.manager.root, current, candidate)?
        {
            return Ok(false);
        }
        let mut state = self.manager.runtime.lock().unwrap();
        if let Some(op) = state.operation.as_mut().filter(|op| op.id == self.id) {
            op.action = Action::Install;
            return Ok(true);
        }
        Ok(false)
    }

    pub(crate) fn phase(&self, phase: &str, message: &str) {
        if let Some(op) = self
            .manager
            .runtime
            .lock()
            .unwrap()
            .operation
            .as_mut()
            .filter(|op| op.id == self.id)
        {
            op.phase = phase.into();
            op.message = message.into();
        }
    }
    fn progress(&self, downloaded: u64, total: Option<u64>) {
        if let Some(op) = self
            .manager
            .runtime
            .lock()
            .unwrap()
            .operation
            .as_mut()
            .filter(|op| op.id == self.id)
        {
            op.downloaded_bytes = downloaded;
            op.total_bytes = total;
        }
    }
    pub(crate) fn check_cancelled(&self) -> Result<()> {
        if self.cancel.is_cancelled() {
            Err(cancelled())
        } else {
            Ok(())
        }
    }
    pub(crate) fn finish(mut self, result: Result<String>) {
        self.complete(result);
        self.finished = true;
    }
    fn complete(&self, result: Result<String>) {
        let mut state = self.manager.runtime.lock().unwrap();
        let Some(op) = state.operation.as_mut().filter(|op| op.id == self.id) else {
            return;
        };
        op.finished_at = Some(crate::now_ms());
        match &result {
            Ok(message) => {
                op.phase = "completed".into();
                op.message = message.clone();
            }
            Err(error) => {
                op.phase = if error.code == "CODEX_CANCELLED" {
                    "cancelled"
                } else {
                    "failed"
                }
                .into();
                op.message = error.message.clone();
            }
        }
        state.error = result.err().filter(|error| error.code != "CODEX_CANCELLED");
        state.cancel = None;
    }
}
impl Drop for Run {
    fn drop(&mut self) {
        if !self.finished {
            self.cancel.cancel();
            self.complete(Err(cancelled()));
        }
    }
}

fn cancelled() -> Error {
    Error::new("CODEX_CANCELLED", "操作已取消，当前运行版本未改变。")
}

fn version(value: &str) -> Option<[u64; 3]> {
    if value.len() > 48 {
        return None;
    }
    let parts: Vec<_> = value.split('.').collect();
    if parts.len() != 3
        || parts.iter().any(|p| {
            p.is_empty()
                || (p.len() > 1 && p.starts_with('0'))
                || !p.bytes().all(|b| b.is_ascii_digit())
        })
    {
        return None;
    }
    Some([
        parts[0].parse().ok()?,
        parts[1].parse().ok()?,
        parts[2].parse().ok()?,
    ])
}

fn config_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.len() <= 64 * 1024 => Ok(Some(std::fs::read(path)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        _ => Err(Error::new("CODEX_STATE", "原生安装配置无法读取或过大。")),
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    config_bytes(path)?
        .map(|bytes| serde_json::from_slice(&bytes).map_err(Error::from))
        .transpose()
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    serde_json::to_writer_pretty(&mut file, value)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn read_release(root: &Path, selected: &str) -> Result<Release> {
    let release = read_record(root, selected)?;
    if !root
        .join("versions")
        .join(selected)
        .join(&release.executable)
        .is_file()
    {
        return Err(Error::new(
            "INSTALLATION_MISSING",
            "托管程序缺失，请在已安装版本中修复。",
        ));
    }
    Ok(release)
}

// Keep a valid record visible even if its executable has been removed. Never
// follow a link when repairing or removing an incomplete installation.
fn read_record(root: &Path, selected: &str) -> Result<Release> {
    if version(selected).is_none() {
        return Err(Error::new("INVALID_INPUT", "版本号无效。"));
    }
    let directory = root.join("versions").join(selected);
    let metadata = std::fs::symlink_metadata(&directory)
        .map_err(|_| Error::new("NOT_FOUND", "此版本尚未安装。"))?;
    if !metadata.is_dir() || metadata.is_symlink() {
        return Err(Error::new("CODEX_STATE", "版本目录必须是普通目录。"));
    }
    let record = directory.join("relay-release.json");
    if !record.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
        return Err(Error::new("CODEX_STATE", "版本记录必须是普通文件。"));
    }
    let release: Release =
        read_json(&record)?.ok_or_else(|| Error::new("CODEX_STATE", "缺少版本记录。"))?;
    if release.version != selected
        || !target::supported(Target::host())?
            .executable_paths()
            .contains(&release.executable.as_str())
        || release.sha256.len() != 64
        || !release.sha256.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(Error::new("CODEX_STATE", "版本记录无效。"));
    }
    let executable = directory.join(&release.executable);
    let parent = executable.parent().unwrap();
    let canonical = directory.canonicalize()?;
    for (path, is_dir) in [(parent, true), (executable.as_path(), false)] {
        match path.symlink_metadata() {
            Ok(m)
                if (is_dir && m.is_dir() || !is_dir && m.is_file())
                    && !m.is_symlink()
                    && path.canonicalize()?.starts_with(&canonical) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            _ => return Err(Error::new("CODEX_STATE", "托管版本文件路径无效。")),
        }
    }
    Ok(release)
}
