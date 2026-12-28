//! Reuse bounded native metadata while refreshing it outside the inference path.
use crate::installation::Installation;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const MAX_BYTES: u64 = 4 * 1024 * 1024;
// Native discovery has a five-second deadline, including the response body.
// Allow a bounded stale snapshot during discovery outages, without changing its
// original timestamp. Refresh is scheduled after successful inference below.
const MAX_AGE_SECONDS: i64 = 24 * 3600;
const REFRESH_AGE_SECONDS: i64 = 60 * 60;

mod refresh;
pub(crate) use refresh::Refreshes;

pub(crate) struct ResponseCatalog {
    pub path: PathBuf,
    pub models: std::collections::HashMap<String, ResponseDefaults>,
}

// Keep only the settings needed by the worker using this exact catalog. A
// later catalog refresh must not change the defaults of a running thread.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ResponseDefaults {
    pub use_responses_lite: bool,
    pub openai_item_metadata: bool,
    pub summary: Option<String>,
    pub context_window: Option<u64>,
    pub remote_compaction: bool,
}

impl ResponseDefaults {
    fn summary(value: &Value) -> Option<String> {
        match value.as_str()? {
            s @ ("auto" | "concise" | "detailed" | "none") => Some(s.to_owned()),
            _ => None,
        }
    }

    fn from_model(model: &Value) -> Self {
        Self {
            use_responses_lite: model["use_responses_lite"] == true,
            openai_item_metadata: false,
            context_window: model["context_window"]
                .as_u64()
                .or_else(|| model["max_context_window"].as_u64()),
            remote_compaction: false,
            // The native ReasoningSummary enum defaults to Auto only when the
            // catalog omits this field. An unknown value cannot be restored.
            summary: match model.get("default_reasoning_summary") {
                Some(value) => Self::summary(value),
                None => Some("auto".into()),
            },
        }
    }

    pub fn with_config(mut self, config: &Value) -> Self {
        if !config["model_context_window"].is_null() {
            self.context_window = config["model_context_window"].as_u64();
        }
        let provider = config["model_provider"].as_str().unwrap_or("openai");
        // Codex gates per-item attribution on the resolved provider name,
        // independently of the URL, credentials and compaction capability.
        self.openai_item_metadata = config["model_providers"][provider]["name"]
            .as_str()
            .map_or(provider == "openai", |name| name == "OpenAI");
        self.remote_compaction =
            match config["model_providers"][provider]["capabilities"]["remote_compaction"].as_str()
            {
                Some(version) => version == "v2",
                None => provider == "openai",
            };
        if !config["model_reasoning_summary"].is_null() {
            self.summary = Self::summary(&config["model_reasoning_summary"]);
        }
        self
    }
}

/// 为中转进程派生工具策略，不改写原生缓存、账号配置或模型能力参数。
/// 模型目录的 tool_mode 优先于 features.code_mode；仅关闭 feature 会泄露 exec。
fn client_tools_only(catalog: &mut Value) -> crate::error::Result<()> {
    let invalid = || {
        crate::error::Error::new(
            "NATIVE_TOOL_POLICY",
            "无法读取原生模型目录，未启动工具中转。请检查原生版本与模型配置。",
        )
    };
    let models = catalog["models"]
        .as_array_mut()
        .filter(|v| !v.is_empty() && v.len() <= 512)
        .ok_or_else(invalid)?;
    for model in models {
        let object = model.as_object_mut().ok_or_else(invalid)?;
        object.insert("tool_mode".into(), json!("direct"));
        object.insert("multi_agent_version".into(), json!("disabled"));
        object.insert("apply_patch_tool_type".into(), Value::Null);
        object.insert("experimental_supported_tools".into(), json!([]));
    }
    Ok(())
}

async fn read_models(mut command: tokio::process::Command) -> crate::error::Result<Value> {
    use std::{process::Stdio, time::Duration};
    use tokio::io::AsyncReadExt;

    crate::platform::hide(&mut command);
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdout = child.stdout.take().unwrap().take(MAX_BYTES + 1);
    let mut bytes = vec![];
    let result = tokio::time::timeout(Duration::from_secs(20), async {
        stdout.read_to_end(&mut bytes).await?;
        if bytes.len() as u64 > MAX_BYTES {
            return Ok(false);
        }
        Ok::<_, std::io::Error>(child.wait().await?.success())
    })
    .await;
    if !matches!(result, Ok(Ok(true))) {
        let _ = child.kill().await;
        return Err(crate::error::Error::new(
            "NATIVE_TOOL_POLICY",
            "原生模型目录导出失败或超时，未启动工具中转。请检查原生版本与模型配置。",
        ));
    }
    Ok(serde_json::from_slice(&bytes)?)
}

pub(crate) fn local_home() -> Option<PathBuf> {
    std::env::var_os("CODEX_HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".codex")))
}

fn export_command(installation: &Installation, directory: &Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(&installation.app_server_executable);
    crate::backend::clean_env(&mut command, true);
    command
        .args(["debug", "models"])
        .env("CODEX_HOME", directory)
        .current_dir(directory);
    command
}

/// 由原生 CLI 补齐缓存中省略的字段（如 base_instructions）。不加载本机配置、
/// 登录信息或工作进程的工具策略，也不把缓存身份字段写进临时目录。
pub(crate) async fn cached_export(installation: &Installation, home: &Path) -> Option<Value> {
    let cache = read_cache(home).await?;
    let catalog = cached_catalog(cache, installation, chrono::Utc::now().timestamp())?;
    let directory = tempfile::tempdir().ok()?;
    tokio::fs::write(
        directory.path().join("models.json"),
        serde_json::to_vec(&catalog).ok()?,
    )
    .await
    .ok()?;
    tokio::fs::write(
        directory.path().join("config.toml"),
        "model_catalog_json = \"models.json\"\n",
    )
    .await
    .ok()?;
    let result = read_models(export_command(installation, directory.path()))
        .await
        .ok()?;
    // Reject a partial catalog or a CLI that silently substituted its own models.
    fn slugs(value: &Value) -> Option<std::collections::HashSet<&str>> {
        value["models"]
            .as_array()?
            .iter()
            .map(|m| m["slug"].as_str())
            .collect()
    }
    (slugs(&result)? == slugs(&catalog)?).then_some(result)
}

pub(crate) async fn bundled(installation: &Installation) -> crate::error::Result<Value> {
    let directory = tempfile::tempdir()?;
    let mut command = export_command(installation, directory.path());
    command.arg("--bundled");
    read_models(command).await.map_err(|_| {
        crate::error::Error::new(
            "MODEL_CATALOG_UNAVAILABLE",
            "无法导出内置模型目录，请确认服务端 Codex 支持 debug models --bundled。",
        )
    })
}

// Only isolated OAuth accounts pass a home here. Local providers and SIWC
// must keep their own defaults, even when they use the same model names.
async fn uses_official_catalog(home: &Path) -> bool {
    match tokio::fs::read_to_string(home.join("config.toml")).await {
        // As with cache refresh, even a commented custom catalog opts out.
        Ok(config) => !config.contains("model_catalog_json") && !config.contains("openai_base_url"),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

// Change only the worker's per-model defaults. A thread-wide override would
// follow the first model across switches and could override a lower setting.
fn use_max_context_windows(catalog: &mut Value) {
    let Some(models) = catalog.get_mut("models").and_then(Value::as_array_mut) else {
        return;
    };
    for model in models {
        if let (Some(window), Some(max)) = (
            model["context_window"].as_i64(),
            model["max_context_window"].as_i64(),
        ) && window > 0
            && max > window
            // Codex computes its default auto-compact limit as window * 9 / 10.
            && max.checked_mul(9).is_some()
        {
            model["context_window"] = json!(max);
        }
    }
}

pub(crate) async fn response_snapshot(
    installation: &Installation,
    home: Option<&Path>,
    cwd: &Path,
    model: &str,
    proxy: &crate::app_server_proxy::ProxyConfig,
) -> crate::error::Result<ResponseCatalog> {
    let (cached, official) = match home {
        Some(home) if uses_official_catalog(home).await => {
            (snapshot(installation, home, cwd, model).await, true)
        }
        _ => (None, false),
    };
    let mut catalog: Value = if let Some(path) = &cached {
        serde_json::from_slice(&tokio::fs::read(path).await?)?
    } else {
        // 由同一个原生程序解析用户模型目录（包括自定义目录），避免内置默认值
        // 或目录缺失时悄悄回退到带宿主工具的会话。此命令只发现模型，不发起推理。
        let mut command = tokio::process::Command::new(&installation.app_server_executable);
        command.args(["debug", "models"]).current_dir(cwd);
        crate::backend::clean_env(&mut command, home.is_some());
        if let Some(home) = home {
            command.env("CODEX_HOME", home);
        }
        proxy.apply(&mut command).await?;
        read_models(command).await?
    };
    if official {
        use_max_context_windows(&mut catalog);
    }
    write_snapshot(catalog, cwd, model).await
}

pub(crate) async fn write_snapshot(
    mut catalog: Value,
    cwd: &Path,
    model: &str,
) -> crate::error::Result<ResponseCatalog> {
    client_tools_only(&mut catalog)?;
    // 未知模型会触发原生的 fallback metadata；不能让 fallback 恢复宿主工具。
    let models: std::collections::HashMap<_, _> = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| {
            Some((
                m["slug"].as_str()?.to_owned(),
                ResponseDefaults::from_model(m),
            ))
        })
        .collect();
    if !models.contains_key(model) {
        return Err(crate::error::Error::new(
            "NATIVE_TOOL_POLICY",
            "请求模型不在原生模型目录中，无法保证客户端工具隔离。请刷新模型目录。",
        ));
    }
    let path = cwd.join("client-tool-model-catalog.json");
    tokio::fs::write(&path, serde_json::to_vec(&catalog)?).await?;
    Ok(ResponseCatalog { path, models })
}

async fn read_cache(home: &Path) -> Option<Value> {
    let source = home.join("models_cache.json");
    let metadata = tokio::fs::metadata(&source).await.ok()?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES {
        return None;
    }
    let bytes = tokio::fs::read(&source).await.ok()?;
    if bytes.len() as u64 > MAX_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn age(cache: &Value, now: i64) -> Option<i64> {
    Some(
        now - chrono::DateTime::parse_from_rfc3339(cache["fetched_at"].as_str()?)
            .ok()?
            .timestamp(),
    )
}

pub(crate) async fn invalidate(home: &Path) -> crate::error::Result<()> {
    match tokio::fs::remove_file(home.join("models_cache.json")).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn cached_catalog(mut cache: Value, installation: &Installation, now: i64) -> Option<Value> {
    let version = installation
        .app_server_version
        .as_deref()?
        .strip_prefix("codex-cli ")?
        .split('-')
        .next()?;
    if cache["client_version"].as_str()? != version {
        return None;
    }
    if !(-300..=MAX_AGE_SECONDS).contains(&age(&cache, now)?) {
        return None;
    }
    let models = cache["models"].as_array()?;
    if models.is_empty() || models.len() > 512 {
        return None;
    }
    // Keep the native model definitions unchanged. Auth and cache identity are
    // not part of a catalog, and never become configuration overrides here.
    Some(json!({"models":cache["models"].take()}))
}

fn catalog(cache: Value, installation: &Installation, model: &str, now: i64) -> Option<Value> {
    let catalog = cached_catalog(cache, installation, now)?;
    catalog["models"]
        .as_array()?
        .iter()
        .any(|m| m["slug"] == model)
        .then_some(catalog)
}

async fn snapshot(
    installation: &Installation,
    home: &Path,
    cwd: &Path,
    model: &str,
) -> Option<PathBuf> {
    let cache = read_cache(home).await?;
    let catalog = catalog(cache, installation, model, chrono::Utc::now().timestamp())?;
    let path = cwd.join("native-model-catalog.json");
    tokio::fs::write(&path, serde_json::to_vec(&catalog).ok()?)
        .await
        .ok()?;
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebuild_uses_worker_window_and_remote_capability() {
        let model = ResponseDefaults::from_model(
            &json!({"context_window":272000,"max_context_window":872000}),
        );
        assert_eq!(model.context_window, Some(272000));
        let local = model
            .clone()
            .with_config(&json!({"model_provider":"synthetic"}));
        assert!(!local.remote_compaction);
        let explicit = model.clone().with_config(
            &json!({"model_context_window":372000,"model_provider":"synthetic",
            "model_providers":{"synthetic":{"capabilities":{"remote_compaction":"v2"}}}}),
        );
        assert!(explicit.remote_compaction);
        assert!(!explicit.openai_item_metadata);
        assert!(
            model
                .clone()
                .with_config(&json!({"model_provider":"synthetic",
            "model_providers":{"synthetic":{"name":"OpenAI"}}}))
                .openai_item_metadata
        );
        assert!(model.clone().with_config(&json!({})).openai_item_metadata);
        assert_eq!(explicit.context_window, Some(372000));
        assert!(model.with_config(&json!({})).remote_compaction);
    }

    #[test]
    fn response_defaults_follow_the_worker_catalog_and_explicit_config() {
        let model = ResponseDefaults::from_model(&json!({
            "use_responses_lite":true, "default_reasoning_summary":"none"
        }));
        assert!(model.use_responses_lite);
        for (config, expected) in [
            (json!({}), Some("none")),
            (json!({"model_reasoning_summary":null}), Some("none")),
            (
                json!({"model_reasoning_summary":"concise"}),
                Some("concise"),
            ),
            (json!({"model_reasoning_summary":"auto"}), Some("auto")),
            (json!({"model_reasoning_summary":"future-unknown"}), None),
        ] {
            let effective = model.clone().with_config(&config);
            assert_eq!(effective.summary.as_deref(), expected);
            assert!(effective.use_responses_lite);
        }
        let legacy = ResponseDefaults::from_model(&json!({}));
        assert_eq!(legacy.summary.as_deref(), Some("auto"));
        assert!(!legacy.use_responses_lite);
        let unknown = ResponseDefaults::from_model(&json!({
            "use_responses_lite":"true", "default_reasoning_summary":"future-unknown"
        }));
        assert!(!unknown.use_responses_lite);
        assert_eq!(unknown.summary, None);
    }

    #[test]
    fn client_catalog_removes_host_tool_selectors_without_changing_model_capabilities() {
        let original = json!({"models":[{"slug":"gpt-6.1-sol","tool_mode":"code_mode_only",
            "multi_agent_version":"v2","apply_patch_tool_type":"freeform",
            "experimental_supported_tools":["clock","request_user_input_async"],
            "context_window":123456,"input_modalities":["text","image"],
            "supported_reasoning_levels":[{"effort":"high","description":"High"}],
            "service_tiers":["priority"],"future_model_field":{"keep":true}}]});
        let mut adapted = original.clone();
        client_tools_only(&mut adapted).unwrap();
        assert_eq!(adapted["models"][0]["tool_mode"], "direct");
        assert_eq!(adapted["models"][0]["multi_agent_version"], "disabled");
        assert!(adapted["models"][0]["apply_patch_tool_type"].is_null());
        assert_eq!(
            adapted["models"][0]["experimental_supported_tools"],
            json!([])
        );
        for field in [
            "slug",
            "context_window",
            "input_modalities",
            "supported_reasoning_levels",
            "service_tiers",
            "future_model_field",
        ] {
            assert_eq!(adapted["models"][0][field], original["models"][0][field]);
        }
        for mut invalid in [
            Value::Null,
            json!({}),
            json!({"models":[]}),
            json!({"models":[null]}),
        ] {
            assert!(client_tools_only(&mut invalid).is_err());
        }
    }

    #[test]
    fn missing_or_invalid_windows_are_not_promoted() {
        let mut catalog = json!({"models":[
            {"context_window":100}, {"max_context_window":200},
            {"context_window":0,"max_context_window":200},
            {"context_window":100,"max_context_window":null},
            {"context_window":100,"max_context_window":"200"},
            {"context_window":100,"max_context_window":-1},
            {"context_window":100,"max_context_window":90},
            {"context_window":100,"max_context_window":100},
            {"context_window":100,"max_context_window":i64::MAX}
        ]});
        let original = catalog.clone();
        use_max_context_windows(&mut catalog);
        assert_eq!(catalog, original);
    }

    fn installation() -> Installation {
        serde_json::from_value(json!({
            "format":1,"preparedAt":0,"desktopExecutable":"desktop",
            "appServerExecutable":"native","appServerSha256":"hash",
            "archive":"app.asar","sourceFiles":[],
            "appServerVersion":"codex-cli 0.163.0-alpha.11.2"
        }))
        .unwrap()
    }
    fn cache() -> Value {
        json!({"client_version":"0.163.0","fetched_at":"2026-10-24T14:00:00Z",
            "identity":"private-account-cache-tag","etag":"native-etag",
            "models":[{"slug":"test-model","default_reasoning_level":"high"}]})
    }
    #[test]
    fn cache_is_bounded_by_version_age_and_requested_model() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-10-24T14:30:00Z")
            .unwrap()
            .timestamp();
        let expected = json!({"models":cache()["models"]});
        assert_eq!(
            catalog(cache(), &installation(), "test-model", now),
            Some(expected)
        );
        for (field, value) in [
            ("client_version", json!("0.162.0")),
            ("fetched_at", json!("2026-10-23T13:00:00Z")),
            ("fetched_at", json!("2026-10-24T15:00:00Z")),
            ("fetched_at", json!("invalid")),
            ("models", json!([])),
        ] {
            let mut cache = cache();
            cache[field] = value;
            assert!(catalog(cache, &installation(), "test-model", now).is_none());
        }
        assert!(catalog(cache(), &installation(), "unknown-model", now).is_none());
        let mut stale = cache();
        stale["fetched_at"] = json!("2026-10-24T12:00:00Z");
        assert!(catalog(stale, &installation(), "test-model", now).is_some());
        let mut unknown = installation();
        unknown.app_server_version = None;
        assert!(catalog(cache(), &unknown, "test-model", now).is_none());
    }
    #[tokio::test]
    async fn response_catalog_covers_every_switchable_model_with_client_only_tools() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let cwd = root.path().join("request");
        tokio::fs::create_dir(&home).await.unwrap();
        tokio::fs::create_dir(&cwd).await.unwrap();
        let mut cache = cache();
        cache["fetched_at"] = json!(chrono::Utc::now().to_rfc3339());
        cache["models"][0]["context_window"] = json!(272000);
        cache["models"][0]["max_context_window"] = json!(872000);
        cache["models"].as_array_mut().unwrap().push(json!({
            "slug":"second-model","tool_mode":"code_mode_only",
            "context_window":123000,"max_context_window":456000,
            "auto_compact_token_limit":90000,"effective_context_window_percent":92,
            "use_responses_lite":true,"default_reasoning_summary":"none",
            "multi_agent_version":"v2","experimental_supported_tools":["shell"]
        }));
        let bytes = serde_json::to_vec(&cache).unwrap();
        tokio::fs::write(home.join("models_cache.json"), &bytes)
            .await
            .unwrap();
        let snapshot = response_snapshot(
            &installation(),
            Some(&home),
            &cwd,
            "test-model",
            &Default::default(),
        )
        .await
        .unwrap();
        assert!(!snapshot.models["test-model"].use_responses_lite);
        assert!(snapshot.models["second-model"].use_responses_lite);
        assert_eq!(
            snapshot.models["second-model"].summary.as_deref(),
            Some("none")
        );
        assert!(!snapshot.models.contains_key("unknown-model"));
        let saved: Value =
            serde_json::from_slice(&tokio::fs::read(snapshot.path).await.unwrap()).unwrap();
        assert_eq!(saved["models"][0]["context_window"], 872000);
        assert_eq!(saved["models"][1]["context_window"], 456000);
        assert_eq!(saved["models"][1]["auto_compact_token_limit"], 90000);
        assert_eq!(saved["models"][1]["effective_context_window_percent"], 92);
        for model in saved["models"].as_array().unwrap() {
            assert_eq!(model["tool_mode"], "direct");
            assert_eq!(model["multi_agent_version"], "disabled");
            assert_eq!(model["experimental_supported_tools"], json!([]));
        }
        assert_eq!(
            tokio::fs::read(home.join("models_cache.json"))
                .await
                .unwrap(),
            bytes
        );
        let raw: Value = serde_json::from_slice(
            &tokio::fs::read(cwd.join("native-model-catalog.json"))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(raw["models"], cache["models"]);
        // SIWC supplies its own catalog directly to the shared writer.
        let siwc = write_snapshot(raw, &cwd, "test-model").await.unwrap();
        let saved: Value =
            serde_json::from_slice(&tokio::fs::read(siwc.path).await.unwrap()).unwrap();
        assert_eq!(saved["models"][0]["context_window"], 272000);
        assert_eq!(saved["models"][1]["context_window"], 123000);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exported_catalog_uses_max_windows_only_for_default_oauth_workers() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let mut installation = installation();
        let exe = home.path().join("mock-codex");
        std::fs::write(
            &exe,
            r#"#!/bin/sh
test "$*" = "debug models" || exit 1
echo '{"models":[{"slug":"example","context_window":10000,"max_context_window":30000}]}'
"#,
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
        installation.app_server_executable = exe;
        for (account, config, expected) in [
            (Some(home.path()), "[features]\napps=false", 30000),
            (None, "", 10000),
            (Some(home.path()), "model_catalog_json='custom.json'", 10000),
            (
                Some(home.path()),
                "openai_base_url='https://example.test'",
                10000,
            ),
        ] {
            std::fs::write(home.path().join("config.toml"), config).unwrap();
            let worker = response_snapshot(
                &installation,
                account,
                cwd.path(),
                "example",
                &Default::default(),
            )
            .await
            .unwrap();
            let saved: Value =
                serde_json::from_slice(&std::fs::read(worker.path).unwrap()).unwrap();
            assert_eq!(saved["models"][0]["context_window"], expected);
            assert_eq!(saved["models"][0]["tool_mode"], "direct");
        }
    }

    #[tokio::test]
    async fn snapshot_is_request_local_and_never_rewrites_native_cache() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let cwd = root.path().join("request");
        tokio::fs::create_dir(&home).await.unwrap();
        tokio::fs::create_dir(&cwd).await.unwrap();
        assert!(
            snapshot(&installation(), &home, &cwd, "test-model")
                .await
                .is_none()
        );
        let source = home.join("models_cache.json");
        tokio::fs::write(&source, b"invalid").await.unwrap();
        assert!(
            snapshot(&installation(), &home, &cwd, "test-model")
                .await
                .is_none()
        );
        let mut cache = cache();
        cache["fetched_at"] = json!(chrono::Utc::now().to_rfc3339());
        let bytes = serde_json::to_vec(&cache).unwrap();
        tokio::fs::write(&source, &bytes).await.unwrap();
        let path = snapshot(&installation(), &home, &cwd, "test-model")
            .await
            .unwrap();
        assert_eq!(path.parent(), Some(cwd.as_path()));
        let saved: Value = serde_json::from_slice(&tokio::fs::read(path).await.unwrap()).unwrap();
        assert_eq!(saved, json!({"models":cache["models"]}));
        assert_eq!(tokio::fs::read(source).await.unwrap(), bytes);
        tokio::fs::write(
            home.join("config.toml"),
            "model_catalog_json = 'custom.json'\n",
        )
        .await
        .unwrap();
        assert!(!uses_official_catalog(&home).await);
    }
}
