//! Desktop debugging, overview reports and tracked diagnostic jobs.

use super::AdminState;
use crate::{
    desktop,
    error::{Error, Result},
    installation,
    operations::ConsoleView,
    probe,
};
use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::{Arc, atomic::Ordering};

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub id: uuid::Uuid,
    pub kind: String,
    pub state: String,
    pub created_at: u64,
    pub finished_at: Option<u64>,
    pub report: Option<Value>,
    pub error: Option<Error>,
}
pub(super) async fn start_desktop(State(state): State<Arc<AdminState>>) -> Result<Json<Value>> {
    Ok(Json(state.desktop_control.start(&state.shutdown).await?))
}
pub(super) async fn stop_desktop(State(state): State<Arc<AdminState>>) -> Json<Value> {
    Json(state.desktop_control.stop().await)
}
#[derive(Deserialize)]
pub(super) struct OverviewQuery {
    view: Option<ConsoleView>,
    #[serde(rename = "accountId")]
    account_id: Option<uuid::Uuid>,
}

pub(super) async fn overview(
    State(state): State<Arc<AdminState>>,
    Query(query): Query<OverviewQuery>,
    headers: axum::http::HeaderMap,
) -> Result<axum::response::Response> {
    let view = query.view;
    let selected = query
        .account_id
        .filter(|_| view == Some(ConsoleView::Accounts));
    let mut result = json!({"version":env!("CARGO_PKG_VERSION")});
    if let Some(view) = view {
        result["view"] = json!(view);
    }
    if view.is_none() || view == Some(ConsoleView::Accounts) {
        let ((count, accounts), automatic_proxy) = tokio::join!(
            state.profiles.list_selected(selected),
            crate::app_server_proxy::ProxyConfig::automatic_view()
        );
        if view.is_some() {
            result["accountCount"] = count.into();
        }
        result["accounts"] = json!(accounts);
        result["automaticProxy"] = json!(automatic_proxy);
    } else {
        result["accountCount"] = state.profiles.account_count().await.into();
    }
    if view == Some(ConsoleView::Accounts) {
        result["installationReady"] = installation::read().await.is_ok().into();
    }
    if view == Some(ConsoleView::Diagnostics) {
        result["clients"] = json!(state.profiles.diagnostic_clients().await);
    }
    let reports = if view.is_none() || view == Some(ConsoleView::Diagnostics) {
        Some(add_diagnostics(&state, &mut result).await)
    } else {
        None
    };
    if let Some(view) = view {
        result["operations"] = tokio::task::spawn_blocking(move || {
            let mut snapshot = state.operations.console_snapshot(view, selected);
            if view == ConsoleView::History {
                snapshot["responseBindings"] = state.responses.snapshot();
            }
            snapshot
        })
        .await
        .map_err(|_| Error::new("OPERATIONS_STORAGE", "管理快照读取任务失败。"))?;
    } else {
        // The unfiltered endpoint is also used by external management clients.
        result["implementation"] = json!("rust");
        result["inferenceEnabled"] = state.operations.has_inference_routes().into();
        result["operations"] = state.read_operations_snapshot().await?;
    }
    if let Some(reports) = reports {
        // Fingerprint small report identities before cloning large documents.
        let etag = super::tag(&serde_json::to_vec(&result)?);
        return super::tagged(&headers, etag, || {
            result["reports"] = Value::Object(
                reports
                    .into_iter()
                    .map(|(k, v)| (k, v.value.clone()))
                    .collect(),
            );
            Ok(serde_json::to_vec(&result)?)
        });
    }
    if view == Some(ConsoleView::Accounts) {
        // Window "to" is the sampling instant. It changes even if the
        // rendered usage, boundaries and every policy field are identical.
        let times: Vec<_> = sample_times(&mut result).map(Value::take).collect();
        if !times.is_empty() {
            let etag = super::tag(&serde_json::to_vec(&result)?);
            return super::tagged(&headers, etag, || {
                for (field, time) in sample_times(&mut result).zip(times) {
                    *field = time;
                }
                Ok(serde_json::to_vec(&result)?)
            });
        }
    }
    super::conditional(&headers, result)
}

fn sample_times(result: &mut Value) -> impl Iterator<Item = &mut Value> {
    result["operations"]["accounts"]
        .as_array_mut()
        .into_iter()
        .flatten()
        .flat_map(|account| {
            account
                .pointer_mut("/quota/windows")
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
        })
        .filter_map(|window| window.pointer_mut("/usage/to"))
}

struct Report {
    tag: String,
    value: Value,
}

#[derive(Default)]
pub(super) struct Reports(
    std::collections::HashMap<&'static str, (std::time::SystemTime, u64, Arc<Report>)>,
);

impl Reports {
    async fn get(&mut self, kind: &'static str) -> Option<Arc<Report>> {
        use tokio::io::AsyncReadExt;
        const MAX: u64 = 1024 * 1024;
        let path = format!(".cache/rust-{kind}-probe.json");
        let meta = tokio::fs::metadata(&path).await.ok()?;
        if !meta.is_file() || meta.len() > MAX {
            self.0.remove(kind);
            return None;
        }
        let modified = meta.modified().ok();
        if let Some((time, size, value)) = self.0.get(kind)
            && Some(*time) == modified
            && *size == meta.len()
        {
            return Some(value.clone());
        }
        self.0.remove(kind);
        let file = tokio::fs::File::open(path).await.ok()?;
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.take(MAX + 1).read_to_end(&mut bytes).await.ok()?;
        if bytes.len() as u64 > MAX {
            return None;
        }
        let value = Arc::new(Report {
            tag: super::tag(&bytes),
            value: serde_json::from_slice(&bytes).ok()?,
        });
        if let Some(time) = modified {
            self.0.insert(kind, (time, meta.len(), value.clone()));
        }
        Some(value)
    }
}

async fn add_diagnostics(state: &AdminState, result: &mut Value) -> Vec<(String, Arc<Report>)> {
    let installation = installation::read().await;
    let desktop = state.desktop_control.status();
    let mut reports = Vec::new();
    {
        let mut cache = state.reports.lock().await;
        for kind in ["shared", "inspect-provider", "doctor"] {
            if let Some(value) = cache.get(kind).await {
                reports.push((kind.to_string(), value));
            }
        }
    }
    let managed_codex = state
        .native_runtime
        .snapshot(installation.as_ref().ok(), |directory| {
            state.profiles.native_path_in_use(directory)
        });
    let installation_error = match &installation {
        Ok(install) => installation::validation_error(install).map(|mut error| {
            if installation::reuse_only(install) {
                error
                    .message
                    .push_str(" 临时故障期间仅复用已验证的可用实例，最长 30 分钟。");
            }
            error
        }),
        Err(error) if error.code != "LAUNCH_CONFIG" => Some(error.clone()),
        Err(_) => None,
    };
    let checked_at = installation.as_ref().ok().and_then(|install| {
        state
            .installation_check
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(generation, _)| *generation == install.prepared_at)
            .map(|(_, at)| *at)
            .or_else(|| install.prepared_at.as_u64())
    });
    result["installation"] = json!(installation.ok());
    result["installationCheckedAt"] = json!(checked_at);
    result["installationError"] = json!(installation_error);
    result["managedCodex"] = json!(managed_codex);
    result["desktop"] = desktop;
    result["jobs"] = json!(*state.jobs.lock().await);
    result["reports"] = Value::Object(
        reports
            .iter()
            .map(|(k, v)| (k.clone(), json!(v.tag)))
            .collect(),
    );
    result["busy"] = state.busy.load(Ordering::SeqCst).into();
    reports
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NewJob {
    kind: String,
    paths: Option<installation::CodexPath>,
}
struct BusyGuard(Arc<AdminState>);
impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::SeqCst);
    }
}

// Keep native model fields intact, but never export the enclosing cache metadata.
#[derive(Serialize)]
pub struct ModelCatalog {
    models: Vec<Value>,
}

impl TryFrom<Value> for ModelCatalog {
    type Error = Error;

    fn try_from(mut value: Value) -> Result<Self> {
        let invalid = || {
            Error::new(
                "INVALID_MODEL_CATALOG",
                "Codex 返回的模型目录为空或格式无效。",
            )
        };
        let Some(Value::Array(models)) = value.get_mut("models").map(Value::take) else {
            return Err(invalid());
        };
        if !(1..=512).contains(&models.len())
            || models.iter().any(|model| {
                ["slug", "display_name", "base_instructions"]
                    .iter()
                    .any(|field| {
                        model[*field]
                            .as_str()
                            .is_none_or(|value| value.trim().is_empty())
                    })
            })
        {
            return Err(invalid());
        }
        Ok(Self { models })
    }
}

async fn download_catalog(
    installation: &installation::Installation,
    home: Option<&std::path::Path>,
) -> Result<ModelCatalog> {
    if let Some(home) = home
        && let Some(value) = crate::native_catalog::cached_export(installation, home).await
        && let Ok(catalog) = ModelCatalog::try_from(value)
    {
        return Ok(catalog);
    }
    ModelCatalog::try_from(crate::native_catalog::bundled(installation).await?)
}

pub(super) async fn model_catalog(
    State(state): State<Arc<AdminState>>,
) -> Result<Json<ModelCatalog>> {
    if state.shutdown.is_cancelled() {
        return Err(Error::new("SERVICE_DRAINING", "服务正在停止。"));
    }
    if state.busy.swap(true, Ordering::SeqCst) {
        return Err(Error::new("BUSY", "已有原生环境操作在运行，请稍后重试。"));
    }
    let busy = BusyGuard(state.clone());
    // Finish reaping the CLI and cleaning its private home even if the browser disconnects.
    state
        .tasks
        .spawn(async move {
            let _busy = busy;
            let installation = installation::read().await?;
            installation::validate(&installation).await.map_err(|_| {
                Error::new(
                    "DESKTOP_INSTALLATION_STALE",
                    "原生安装校验失败，请在“系统设置 → 环境与诊断”重新检测 Codex 后下载。",
                )
            })?;
            let home = crate::native_catalog::local_home();
            download_catalog(&installation, home.as_deref())
                .await
                .map(Json)
        })
        .await
        .map_err(|_| Error::new("MODEL_CATALOG_UNAVAILABLE", "导出模型目录失败。"))?
}

fn validate_job(kind: &str) -> Result<()> {
    match kind {
        "guard" | "provider" | "stream" => probe::require_guard(),
        "shared" | "inspect-provider" | "doctor" | "prepare" => Ok(()),
        _ => Err(Error::new("INVALID_INPUT", "不支持的诊断操作。")),
    }
}

pub(super) async fn start_job(
    State(state): State<Arc<AdminState>>,
    Json(input): Json<NewJob>,
) -> Result<(StatusCode, Json<Value>)> {
    validate_job(&input.kind)?;
    if let Some(paths) = &input.paths {
        if input.kind != "prepare" {
            return Err(Error::new("INVALID_INPUT", "仅检测安装支持指定路径。"));
        }
        paths.validate()?;
    }
    if state.busy.swap(true, Ordering::SeqCst) {
        return Err(Error::new("BUSY", "已有诊断在运行，请等待完成。"));
    }
    let busy = BusyGuard(state.clone());
    let lease = state
        .operations
        .acquire(None, None, "diagnostic", &input.kind)
        .await?;
    let job = Job {
        id: uuid::Uuid::new_v4(),
        kind: input.kind.clone(),
        state: "running".into(),
        created_at: crate::now_ms(),
        finished_at: None,
        report: None,
        error: None,
    };
    let id = job.id;
    {
        let mut jobs = state.jobs.lock().await;
        if jobs.len() >= 20 {
            jobs.remove(0);
        }
        jobs.push(job);
    }
    state.tasks.clone().spawn(async move {
        let _busy = busy;
        let raw = run_job_with_paths(&input.kind, input.paths).await;
        // Rechecking a valid automatic cache leaves preparedAt and the file unchanged.
        if input.kind == "prepare"
            && let Ok(install) = &raw
        {
            *state.installation_check.lock().unwrap() =
                Some((install["preparedAt"].clone(), crate::now_ms()));
        }
        let passed = raw.as_ref().is_ok_and(|value| {
            !value["checks"]
                .as_array()
                .is_some_and(|checks| checks.iter().any(|c| c["state"] == "blocked"))
        });
        let settled = lease.complete(if passed {
            Ok(())
        } else {
            Err(Error::new("DIAGNOSTIC_FAILED", "诊断未通过。"))
        });
        let result = if settled
            .as_ref()
            .err()
            .is_some_and(|e| e.code == "OPERATIONS_STORAGE")
        {
            Err(settled.unwrap_err())
        } else {
            raw
        };
        let mut jobs = state.jobs.lock().await;
        if let Some(job) = jobs.iter_mut().find(|job| job.id == id) {
            job.finished_at = Some(crate::now_ms());
            match result {
                Ok(value) => {
                    let blocked = value["checks"]
                        .as_array()
                        .is_some_and(|checks| checks.iter().any(|c| c["state"] == "blocked"));
                    job.state = if blocked { "failed" } else { "completed" }.into();
                    job.report = Some(value);
                }
                Err(error) => {
                    job.state = "failed".into();
                    job.error = Some(error);
                }
            }
        }
    });
    Ok((StatusCode::ACCEPTED, Json(json!({"id":id}))))
}
pub async fn run_job(kind: &str) -> Result<Value> {
    validate_job(kind)?;
    run_job_with_paths(kind, None).await
}

async fn run_job_with_paths(kind: &str, paths: Option<installation::CodexPath>) -> Result<Value> {
    let value = match kind {
        "doctor" => desktop::doctor().await?,
        "prepare" => serde_json::to_value(match paths {
            Some(paths) => installation::prepare_codex(paths).await?,
            None => installation::prepare(None).await?,
        })?,
        _ => {
            let install = installation::read().await?;
            installation::validate(&install).await?;
            match kind {
                "shared" => serde_json::to_value(probe::shared(&install).await?)?,
                #[cfg(feature = "guard-diagnostics")]
                "guard" | "provider" => serde_json::to_value(probe::guard(&install).await?)?,
                #[cfg(feature = "guard-diagnostics")]
                "stream" => serde_json::to_value(probe::stream(&install).await?)?,
                "inspect-provider" => probe::inspect_provider(&install).await?,
                _ => return Err(Error::new("INVALID_INPUT", "诊断类型无效。")),
            }
        }
    };
    tokio::fs::create_dir_all(".cache").await?;
    tokio::fs::write(
        format!(".cache/rust-{kind}-probe.json"),
        serde_json::to_vec_pretty(&value)?,
    )
    .await?;
    Ok(value)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn native_catalog_prefers_local_cache_and_falls_back_on_invalid_exports() {
        let home = tempfile::tempdir().unwrap();
        let executable = home.path().join("mock-codex");
        std::fs::write(&executable, r#"#!/bin/sh
set -eu
case "$*" in
  'debug models --bundled')
    test ! -e models.json
    echo '{"models":[{"slug":"bundled","display_name":"Default","base_instructions":"Default"}]}'
    ;;
  'debug models')
    test ! -e "$CODEX_HOME/auth.json"
    grep -q 'model_catalog_json = "models.json"' "$CODEX_HOME/config.toml"
    if grep -q 'private-tag' models.json; then exit 1; fi
    if grep -q 'unreadable' models.json; then exit 1; fi
    if grep -q 'incomplete' models.json; then cat models.json; exit 0; fi
    echo '{"models":[{"slug":"new-model","display_name":"New","base_instructions":"Resolved","tool_mode":"code_mode_only"}]}'
    ;;
  *) exit 1 ;;
esac
"#).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let installation = serde_json::from_value(json!({
            "format":1,"preparedAt":0,"appServerExecutable":executable,
            "appServerSha256":"fixture","sourceFiles":[],"appServerVersion":"codex-cli 0.177.1"
        }))
        .unwrap();
        let load = || download_catalog(&installation, Some(home.path()));
        assert_eq!(load().await.unwrap().models[0]["slug"], "bundled");
        let path = home.path().join("models_cache.json");
        let cache = json!({"client_version":"0.177.1","fetched_at":chrono::Utc::now().to_rfc3339(),
            "identity":"private-tag","models":[{"slug":"new-model","display_name":"New"}]});
        std::fs::write(home.path().join("auth.json"), "private-tag").unwrap();
        std::fs::write(
            home.path().join("config.toml"),
            "model_catalog_json='other.json'",
        )
        .unwrap();
        std::fs::write(&path, cache.to_string()).unwrap();
        let result = load().await.unwrap();
        assert_eq!(result.models[0]["slug"], "new-model");
        assert_eq!(result.models[0]["base_instructions"], "Resolved");
        assert_eq!(result.models[0]["tool_mode"], "code_mode_only");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), cache.to_string());

        for (field, value) in [
            ("client_version", json!("0.100.0")),
            ("fetched_at", json!("2000-01-01T00:00:00Z")),
            ("models", json!([])),
            ("models", json!([{"slug":"unreadable"}])),
            (
                "models",
                json!([{"slug":"incomplete","display_name":"Incomplete"}]),
            ),
            ("models", json!([{"slug":"unexpected"}])),
        ] {
            let mut invalid = cache.clone();
            invalid[field] = value;
            std::fs::write(&path, invalid.to_string()).unwrap();
            assert_eq!(load().await.unwrap().models[0]["slug"], "bundled");
        }
        std::fs::write(&path, "not JSON").unwrap();
        assert_eq!(load().await.unwrap().models[0]["slug"], "bundled");
    }
}
