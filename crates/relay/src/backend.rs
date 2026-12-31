use crate::{
    error::{Error, Result},
    installation::Installation,
    platform,
    rpc::Rpc,
};
use sha2::{Digest, Sha256};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{process::Command, sync::Mutex};

mod activity;
pub(crate) use activity::Lease as ActivityLease;
mod logs;
mod process;
pub(crate) use logs::maintain as maintain_log_directories;
use process::ProcessGuard;

enum LaunchMode<'a> {
    Normal,
    Private,
    Siwc(&'a crate::profiles::siwc::Access),
    // The caller owns temporary files and may be dropped during an await.
    InstallationProbe { in_use: &'a mut bool },
}

// Snapshot the isolated app-server's identity at initialization. A later worker
// (or a replacement installation_id file) need not represent the same turn.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct NativeIdentity {
    pub(crate) ua: reqwest::header::HeaderValue,
    pub(crate) installation: uuid::Uuid,
}

impl NativeIdentity {
    pub(crate) async fn read(home: &Path, ua: &str) -> Option<Self> {
        let ua = reqwest::header::HeaderValue::from_str(ua.trim()).ok()?;
        if ua.is_empty() {
            return None;
        }
        let home = home.to_owned();
        tokio::task::spawn_blocking(move || {
            use std::io::Read;
            let path = home.join("installation_id");
            if !home.symlink_metadata().ok()?.is_dir() || !path.symlink_metadata().ok()?.is_file() {
                return None;
            }
            let mut text = String::new();
            std::fs::File::open(path)
                .ok()?
                .take(129)
                .read_to_string(&mut text)
                .ok()?;
            if text.len() > 128 {
                return None;
            }
            let installation = uuid::Uuid::parse_str(text.trim()).ok()?;
            Some(Self { ua, installation })
        })
        .await
        .ok()?
    }
}

pub struct Backend {
    pub rpc: Rpc,
    pub pid: u32,
    pub endpoint: Option<String>,
    pub token: Option<String>,
    pub user_agent: Option<String>,
    pub(crate) native_identity: Option<NativeIdentity>,
    pub client_info: crate::installation::NativeClientInfo,
    pub(crate) executable: std::path::PathBuf,
    pub(crate) installation: crate::installation::Installation,
    process: Mutex<ProcessGuard>,
    cached_catalog: bool,
    response_models: std::collections::HashMap<String, crate::native_catalog::ResponseDefaults>,
    pub(crate) response_worker: std::sync::Mutex<Option<crate::profiles::warm::Worker>>,
    // Shared Responses hold a read lease until their thread has stopped. Process
    // teardown takes the write lease, so retiring a worker never kills a sibling.
    pub(crate) response_activity: activity::ActivityLock,
    pub(crate) siwc_provider: Option<crate::provider::Provider>,
    external_credential: Mutex<Option<[u8; 32]>>,
    pub(crate) auth_cache: crate::oauth::cache::AuthCache,
    #[cfg(test)]
    pub(crate) stop_failure: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    _test_peer: Option<tokio::io::DuplexStream>,
}

pub fn clean_env(command: &mut Command, isolated: bool) {
    for (key, _) in std::env::vars_os() {
        let upper = key.to_string_lossy().to_uppercase();
        if (upper.starts_with("CODEX_")
            && upper != "CODEX_HOME"
            && upper != "CODEX_CA_CERTIFICATE"
            && !(!isolated && upper == "CODEX_API_KEY"))
            || (isolated
                && ["OPENAI_", "CHATGPT_", "AZURE_OPENAI_", "ANTHROPIC_"]
                    .iter()
                    .any(|p| upper.starts_with(p)))
        {
            command.env_remove(&key);
        }
    }
    let no_proxy = std::env::vars()
        .filter(|(k, _)| k.eq_ignore_ascii_case("NO_PROXY"))
        .map(|(_, v)| v)
        .collect::<Vec<_>>()
        .join(",");
    command.env_remove("no_proxy");
    command.env("NO_PROXY", format!("{no_proxy},127.0.0.1,localhost,::1"));
}

fn configure_desktop_environment(command: &mut Command, originator: &str) {
    // A GUI launch has no terminal. Let app-server detect that and generate
    // its own User-Agent, independent of the shell that launched the relay.
    for key in [
        "TERM",
        "TERM_PROGRAM",
        "TERM_PROGRAM_VERSION",
        "COLORTERM",
        "WT_SESSION",
        "ITERM_SESSION_ID",
        "ITERM_PROFILE",
        "KITTY_WINDOW_ID",
        "GHOSTTY_RESOURCES_DIR",
        "GNOME_TERMINAL_SCREEN",
        "KONSOLE_VERSION",
        "VTE_VERSION",
    ] {
        command.env_remove(key);
    }
    command.env("CODEX_INTERNAL_ORIGINATOR_OVERRIDE", originator);
}

impl Backend {
    pub(crate) async fn start_test_chat(
        installation: &Installation,
        cwd: &Path,
        home: Option<&Path>,
        proxy: &crate::app_server_proxy::ProxyConfig,
    ) -> Result<Self> {
        Self::start_inner_with_catalog(
            installation,
            cwd,
            home,
            None,
            home.is_some(),
            true,
            false,
            false,
            proxy,
            None,
            LaunchMode::Private,
        )
        .await
    }
    pub async fn start(
        installation: &Installation,
        cwd: &Path,
        home: Option<&Path>,
        ws_port: Option<u16>,
        isolated: bool,
    ) -> Result<Self> {
        Self::start_inner(
            installation,
            cwd,
            home,
            ws_port,
            isolated,
            false,
            false,
            false,
            &Default::default(),
        )
        .await
    }
    pub async fn start_direct(
        installation: &Installation,
        cwd: &Path,
        home: Option<&Path>,
    ) -> Result<Self> {
        Self::start_direct_features(installation, cwd, home, false).await
    }
    pub(crate) async fn probe_direct(
        installation: &Installation,
        cwd: &Path,
        home: &Path,
        in_use: &mut bool,
    ) -> Result<()> {
        let backend = Self::start_inner_with_catalog(
            installation,
            cwd,
            Some(home),
            None,
            true,
            true,
            false,
            false,
            &Default::default(),
            None,
            LaunchMode::InstallationProbe { in_use },
        )
        .await?;
        backend.stop().await?;
        *in_use = false;
        Ok(())
    }
    pub async fn start_direct_features(
        installation: &Installation,
        cwd: &Path,
        home: Option<&Path>,
        image_generation: bool,
    ) -> Result<Self> {
        Self::start_direct_with_proxy(
            installation,
            cwd,
            home,
            image_generation,
            &Default::default(),
        )
        .await
    }
    pub async fn start_with_proxy(
        installation: &Installation,
        cwd: &Path,
        home: Option<&Path>,
        isolated: bool,
        proxy: &crate::app_server_proxy::ProxyConfig,
    ) -> Result<Self> {
        Self::start_inner(
            installation,
            cwd,
            home,
            None,
            isolated,
            false,
            false,
            false,
            proxy,
        )
        .await
    }
    pub async fn start_direct_with_proxy(
        installation: &Installation,
        cwd: &Path,
        home: Option<&Path>,
        image_generation: bool,
        proxy: &crate::app_server_proxy::ProxyConfig,
    ) -> Result<Self> {
        Self::start_inner(
            installation,
            cwd,
            home,
            None,
            home.is_some(),
            true,
            image_generation,
            false,
            proxy,
        )
        .await
    }
    pub async fn start_response_with_proxy(
        installation: &Installation,
        cwd: &Path,
        home: Option<&Path>,
        image_generation: bool,
        proxy: &crate::app_server_proxy::ProxyConfig,
        model: &str,
    ) -> Result<Self> {
        let catalog =
            crate::native_catalog::response_snapshot(installation, home, cwd, model, proxy).await?;
        // 工具策略是会话边界。目录被拒绝时不能降级到原生默认宿主工具。
        let mut backend = Self::start_inner_with_catalog(
            installation,
            cwd,
            home,
            None,
            home.is_some(),
            true,
            image_generation,
            false,
            proxy,
            Some(&catalog.path),
            LaunchMode::Normal,
        )
        .await?;
        backend.response_models = catalog.models;
        Ok(backend)
    }
    pub(crate) async fn start_siwc(
        installation: &Installation,
        cwd: &Path,
        proxy: &crate::app_server_proxy::ProxyConfig,
        access: &crate::profiles::siwc::Access,
        requested: Option<&str>,
    ) -> Result<Self> {
        let home = cwd.join("siwc-home");
        tokio::fs::create_dir(&home).await?;
        crate::platform::protect_directory(&home).await?;
        let available = access.models(proxy).await?;
        let mut bundled = crate::native_catalog::bundled(installation).await?;
        let model = crate::profiles::siwc::select(&available, requested, &mut bundled)?;
        let catalog = crate::native_catalog::write_snapshot(bundled, cwd, &model).await?;
        let mut backend = Self::start_inner_with_catalog(
            installation,
            cwd,
            Some(&home),
            None,
            true,
            true,
            false,
            false,
            proxy,
            Some(&catalog.path),
            LaunchMode::Siwc(access),
        )
        .await?;
        backend.response_models = catalog.models;
        backend.siwc_provider = Some(access.provider(&model));
        Ok(backend)
    }
    pub(crate) fn supports_response_model(&self, model: &str) -> bool {
        self.response_models.contains_key(model)
    }
    pub(crate) fn response_defaults(&self, model: &str) -> crate::native_catalog::ResponseDefaults {
        self.response_models.get(model).cloned().unwrap_or_default()
    }
    pub fn uses_cached_catalog(&self) -> bool {
        self.cached_catalog
    }
    pub async fn start_auth_reader(installation: &Installation, cwd: &Path) -> Result<Self> {
        Self::start_auth_reader_with_proxy(installation, cwd, &Default::default()).await
    }
    pub async fn start_auth_reader_with_proxy(
        installation: &Installation,
        cwd: &Path,
        proxy: &crate::app_server_proxy::ProxyConfig,
    ) -> Result<Self> {
        Self::start_inner(
            installation,
            cwd,
            None,
            None,
            false,
            false,
            false,
            true,
            proxy,
        )
        .await
    }
    #[allow(clippy::too_many_arguments)]
    async fn start_inner(
        installation: &Installation,
        cwd: &Path,
        home: Option<&Path>,
        ws_port: Option<u16>,
        isolated: bool,
        direct: bool,
        image_generation: bool,
        auth_reader: bool,
        proxy: &crate::app_server_proxy::ProxyConfig,
    ) -> Result<Self> {
        Self::start_inner_with_catalog(
            installation,
            cwd,
            home,
            ws_port,
            isolated,
            direct,
            image_generation,
            auth_reader,
            proxy,
            None,
            LaunchMode::Normal,
        )
        .await
    }
    #[allow(clippy::too_many_arguments)]
    async fn start_inner_with_catalog(
        installation: &Installation,
        cwd: &Path,
        home: Option<&Path>,
        ws_port: Option<u16>,
        isolated: bool,
        direct: bool,
        image_generation: bool,
        auth_reader: bool,
        proxy: &crate::app_server_proxy::ProxyConfig,
        catalog: Option<&Path>,
        mut mode: LaunchMode<'_>,
    ) -> Result<Self> {
        let client_info = if matches!(mode, LaunchMode::Siwc(_)) {
            crate::installation::NativeClientInfo {
                name: crate::profiles::siwc::NAME.into(),
                title: "Codex Relay".into(),
                version: env!("CARGO_PKG_VERSION").into(),
            }
        } else {
            installation.runtime_client_info()?
        };
        let executable = installation
            .app_server_executable
            .canonicalize()
            .unwrap_or_else(|_| installation.app_server_executable.clone());
        let mut command = Command::new(&installation.app_server_executable);
        command
            .arg("app-server")
            .current_dir(cwd)
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let logs = logs::Directory::create(&mut command).await?;
        if matches!(mode, LaunchMode::Private | LaunchMode::Siwc(_)) {
            for override_value in [
                "history.persistence=\"none\"",
                "otel.log_user_prompt=false",
                "otel.exporter=\"none\"",
                "otel.trace_exporter=\"none\"",
            ] {
                command.args(["-c", override_value]);
            }
            command.env("RUST_LOG", "off");
        }
        if auth_reader {
            command.args(["-c", "model_provider=\"openai\""]);
        }
        if let Some(catalog) = catalog {
            command.args([
                "-c",
                &format!("model_catalog_json={}", serde_json::to_string(catalog)?),
            ]);
        }
        if direct || auth_reader {
            for feature in [
                "apps",
                "plugins",
                "hooks",
                "shell_tool",
                "unified_exec",
                "multi_agent",
                "browser_use",
                "computer_use",
                "image_generation",
                "goals",
                "memories",
                "skill_search",
                "workspace_dependencies",
                "view_image",
                "sleep_tool",
                "tool_suggest",
                "browser_use_external",
                "in_app_browser",
                "code_mode_host",
                "request_permissions_tool",
            ] {
                let enabled = feature == "image_generation" && image_generation;
                command.args(["-c", &format!("features.{feature}={enabled}")]);
            }
        }
        let token = ws_port.map(|_| crate::secret());
        let endpoint = ws_port.map(|port| format!("ws://127.0.0.1:{port}"));
        if let (Some(endpoint), Some(token)) = (&endpoint, &token) {
            command
                .args([
                    "--listen",
                    endpoint,
                    "--ws-auth",
                    "capability-token",
                    "--ws-token-sha256",
                    &hex::encode(Sha256::digest(token.as_bytes())),
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null());
        } else {
            command
                .args(["--listen", "stdio://"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped());
        }
        if isolated {
            command.args([
                "-c",
                "cli_auth_credentials_store=\"file\"",
                "-c",
                "features.secret_auth_storage=false",
            ]);
        }
        clean_env(&mut command, isolated);
        if let LaunchMode::Siwc(access) = &mode {
            access.configure(&mut command);
        } else {
            configure_desktop_environment(&mut command, &client_info.name);
        }
        proxy.apply(&mut command).await?;
        if let Some(home) = home {
            command.env("CODEX_HOME", home);
        }
        platform::hide(&mut command);
        let response_worker = catalog.is_some() && matches!(mode, LaunchMode::Normal);
        if response_worker
            && std::env::var("BRIDGE_NATIVE_WS_TOOL_DIAGNOSTICS").as_deref() == Ok("1")
        {
            crate::rpc::native_progress::configure(&mut command);
        }
        crate::process_tree::ProcessTree::configure(&mut command);
        // Preparation may have overlapped a failed installation check.
        crate::installation::check_worker(installation, None)?;
        let child = command.spawn().map_err(|e| {
            crate::desktop_process::io_error("BACKEND_SPAWN", "启动原生 app-server", e)
        })?;
        if let LaunchMode::InstallationProbe { in_use } = &mut mode {
            **in_use = true;
        }
        let native_log_dir = response_worker.then(|| std::sync::Arc::from(logs.path()));
        let mut process = ProcessGuard::attach(child, logs).await?;
        let child = process.child().unwrap();
        let native_progress = child
            .stderr
            .take()
            .map(crate::rpc::native_progress::Monitor::start);
        let pid = child
            .id()
            .ok_or_else(|| Error::new("BACKEND_START", "原生进程未启动。"))?;
        let mut rpc = if let (Some(endpoint), Some(token)) = (&endpoint, &token) {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
            loop {
                if child.try_wait()?.is_some() || tokio::time::Instant::now() > deadline {
                    return Err(Error::new("BACKEND_START", "原生后端未完成启动。"));
                }
                if let Ok(rpc) = Rpc::connect(endpoint, token).await {
                    break rpc;
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        } else {
            let reader = child.stdout.take().unwrap();
            let writer = child.stdin.take().unwrap();
            if catalog.is_some() {
                Rpc::from_io(reader, writer)
            } else {
                Rpc::from_io_with_limit(reader, writer, crate::rpc::MAX_BYTES)
            }
        };
        rpc.native_log_dir = native_log_dir;
        rpc.native_progress = native_progress;
        let handshake = if endpoint.is_some() {
            rpc.initialize(&client_info).await
        } else {
            rpc.initialize_on_start(&client_info).await
        };
        let initialized = match handshake {
            Ok(value) => value,
            Err(error) => {
                let stopped = process.stop(&rpc).await;
                if let (Ok(()), LaunchMode::InstallationProbe { in_use }) = (stopped, mode) {
                    *in_use = false;
                }
                return Err(error);
            }
        };
        let user_agent = initialized["userAgent"].as_str().map(str::to_owned);
        let native_identity = match (home, user_agent.as_deref()) {
            (Some(home), Some(ua)) if isolated && matches!(mode, LaunchMode::Normal) => {
                NativeIdentity::read(home, ua).await
            }
            _ => None,
        };
        Ok(Self {
            rpc,
            pid,
            endpoint,
            token,
            user_agent,
            native_identity,
            client_info,
            installation: installation.clone(),
            executable,
            process: Mutex::new(process),
            cached_catalog: catalog.is_some(),
            response_models: Default::default(),
            response_worker: std::sync::Mutex::new(None),
            response_activity: Default::default(),
            siwc_provider: None,
            external_credential: Mutex::new(None),
            auth_cache: Default::default(),
            #[cfg(test)]
            stop_failure: Default::default(),
            #[cfg(test)]
            _test_peer: None,
        })
    }
    pub(crate) async fn install_external_credential(
        &self,
        credential: &crate::oauth::Credential,
    ) -> Result<crate::oauth::Identity> {
        let digest: [u8; 32] =
            Sha256::digest(serde_json::to_vec(&credential.login_params())?).into();
        let mut installed = self.external_credential.lock().await;
        if installed.as_ref() != Some(&digest) {
            crate::oauth::install_external_credential(&self.rpc, credential).await?;
            *installed = Some(digest);
        }
        Ok(credential.identity.clone())
    }
    pub async fn alive(&self) -> bool {
        let Some(status) = self
            .process
            .lock()
            .await
            .child()
            .map(|child| child.try_wait())
        else {
            return false;
        };
        match status {
            Ok(None) => !self.rpc.is_closed(),
            Ok(Some(exit)) => {
                if !exit.success() {
                    crate::service_log::event!("native_process_exited: {} {exit}", self.pid);
                }
                false
            }
            Err(error) => {
                crate::service_log::event!(
                    "native_process_check_failed: {} {:?}",
                    self.pid,
                    error.kind()
                );
                false
            }
        }
    }
    pub async fn stop(&self) -> Result<()> {
        #[cfg(test)]
        if self.stop_failure.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(Error::new("BACKEND_STOP", "Injected cleanup failure"));
        }
        let _idle = self.response_activity.write().await;
        self.process.lock().await.stop(&self.rpc).await?;
        if let Some(worker) = self.response_worker.lock().unwrap().take() {
            worker.close()?;
        }
        Ok(())
    }

    #[cfg(all(test, any(unix, windows)))]
    pub(crate) fn test_backend() -> Self {
        #[cfg(unix)]
        let (executable, arguments) = ("sh", ["-c", "read value"]);
        #[cfg(windows)]
        let (executable, arguments) = ("cmd.exe", ["/C", "set /p fixture="]);
        let mut command = Command::new(executable);
        #[cfg(windows)]
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        command
            .args(arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        crate::process_tree::ProcessTree::configure(&mut command);
        let child = command.spawn().unwrap();
        let (client, peer) = tokio::io::duplex(4096);
        let (read, write) = tokio::io::split(client);
        Self {
            pid: child.id().unwrap(),
            rpc: Rpc::from_io(read, write),
            endpoint: None,
            token: None,
            user_agent: None,
            native_identity: None,
            client_info: crate::installation::NativeClientInfo {
                name: "relay-test".into(),
                title: "Relay test".into(),
                version: "0".into(),
            },
            installation: crate::installation::Installation {
                format: 1,
                manually_configured: true,
                prepared_at: 1.into(),
                desktop_executable: None,
                app_server_executable: executable.into(),
                app_server_sha256: "fixture".into(),
                archive: None,
                source_files: vec![],
                app_server_version: Some("codex-cli 0".into()),
                native_client_info: None,
            },
            executable: executable.into(),
            process: Mutex::new(ProcessGuard::test(child)),
            cached_catalog: false,
            response_models: Default::default(),
            response_worker: Default::default(),
            response_activity: Default::default(),
            siwc_provider: None,
            external_credential: Mutex::new(None),
            auth_cache: Default::default(),
            stop_failure: Default::default(),
            _test_peer: Some(peer),
        }
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        let worker = self
            .response_worker
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        self.process.get_mut().retire(worker.map(|w| w.directory));
        self.rpc.close();
    }
}

pub async fn unused_port() -> Result<u16> {
    Ok(tokio::net::TcpListener::bind("127.0.0.1:0")
        .await?
        .local_addr()?
        .port())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn native_identity_is_read_only_and_bound_to_the_isolated_home() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("installation_id");
        let read = |ua| NativeIdentity::read(home.path(), ua);
        assert!(read("Native/1").await.is_none());
        assert!(!path.exists());
        std::fs::write(&path, "broken").unwrap();
        assert!(read("Native/1").await.is_none());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "broken");
        let id = uuid::Uuid::new_v4();
        std::fs::write(&path, format!("{id}\n")).unwrap();
        assert!(read(" ").await.is_none());
        assert!(read("invalid\nheader").await.is_none());
        let identity = read("Native/1").await.unwrap();
        assert_eq!(identity.ua, "Native/1");
        assert_eq!(identity.installation, id);
        #[cfg(unix)]
        {
            let other = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(path, other.path().join("installation_id")).unwrap();
            assert!(
                NativeIdentity::read(other.path(), "Native/1")
                    .await
                    .is_none()
            );
        }
    }

    #[test]
    fn desktop_environment_replaces_shell_identity_for_native_children() {
        let mut command = Command::new("unused");
        command.env("CODEX_INTERNAL_ORIGINATOR_OVERRIDE", "other");
        command.env("TERM", "dumb").env("TERM_PROGRAM", "iTerm.app");
        configure_desktop_environment(&mut command, "Codex Desktop");
        let env: std::collections::HashMap<_, _> = command.as_std().get_envs().collect();
        assert_eq!(
            env[std::ffi::OsStr::new("CODEX_INTERNAL_ORIGINATOR_OVERRIDE")],
            Some(std::ffi::OsStr::new("Codex Desktop"))
        );
        for key in ["TERM", "TERM_PROGRAM", "WT_SESSION", "VTE_VERSION"] {
            assert_eq!(env[std::ffi::OsStr::new(key)], None);
        }
    }

    #[test]
    fn child_proxy_bypass_survives_case_insensitive_windows_environment() {
        let mut command = Command::new("unused");
        clean_env(&mut command, true);
        let bypass = command
            .as_std()
            .get_envs()
            .find_map(|(key, value)| {
                key.to_string_lossy()
                    .eq_ignore_ascii_case("NO_PROXY")
                    .then_some(value)
            })
            .flatten()
            .expect("NO_PROXY must be set, not removed by its lowercase alias");
        for host in ["127.0.0.1", "localhost", "::1"] {
            assert!(
                bypass
                    .to_string_lossy()
                    .split(',')
                    .any(|entry| entry == host)
            );
        }
        for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
            assert!(!command.as_std().get_envs().any(|(key, _)| key == name));
        }
    }
}
