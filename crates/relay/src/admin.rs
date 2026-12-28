//! Shared management state and route composition.
//!
//! All protected routes pass through the same authorization/body-limit layers.
//! Domain handlers remain private; public entry points keep their original paths.

use crate::{desktop, error::Result, operations::Operations, profiles::Profiles};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, HeaderValue},
    middleware,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
};
use tokio::sync::{Mutex, OwnedMutexGuard, Semaphore, SemaphorePermit};
use tokio_util::task::TaskTracker;
use tower_http::{services::ServeDir, set_header::SetResponseHeaderLayer};
use uuid::Uuid;

mod access;
mod accounts;
mod activation;
mod api_keys;
mod batch;
mod chat_test;
mod diagnostics;
mod local_connection;
mod location;
mod logs;
mod model_trace;
mod native_runtime;
mod operations;
mod proxy;
mod quota;
mod route_loop;
mod routing;
mod server;
mod setup;
mod subscription;
mod transport;

pub use access::authorize;
pub use diagnostics::{Job, ModelCatalog, run_job};
pub use server::{RestartMode, serve, serve_configured, serve_with_network};

use access::session;
use accounts::{
    cancel_login, create_account, delete_account, import_token, link_desktop_credentials,
    login_account, login_callback, login_status, logout_credentials, restart_account,
    start_account, stop_account,
};
use activation::set_activation;
use api_keys::{
    api_keys, create_api_key, delete_api_key, export_api_keys, import_api_keys,
    set_api_key_concurrency, set_api_key_group, update_api_key,
};
use diagnostics::{overview, start_desktop, start_job, stop_desktop};
use operations::{
    account_policy, cancel_request, clear_request_history, create_group, delete_group, operations,
    queue, request_content, set_concurrency, set_model_mappings, set_native_affinity, set_queue,
    set_request_body_limit, set_retention, statistics, update_group,
};
use routing::{capabilities, check_account, check_group, set_features, set_route, verify_feature};
use server::{restart_service, stop_service};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevisionInput {
    revision: u64,
}

// The management router still authenticates every read and sets no-store.
// Validators are kept by mounted views only, never by shared HTTP caches.
fn tag(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("W/\"{}\"", hex::encode(Sha256::digest(bytes)))
}
fn unchanged(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get(axum::http::header::IF_NONE_MATCH)
        .is_some_and(|value| value == etag)
}
fn not_modified(etag: String) -> axum::response::Response {
    use axum::{
        http::{StatusCode, header},
        response::IntoResponse,
    };
    (StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response()
}

fn tagged(
    headers: &HeaderMap,
    etag: String,
    body: impl FnOnce() -> Result<Vec<u8>>,
) -> Result<axum::response::Response> {
    use axum::{http::header, response::IntoResponse};
    if unchanged(headers, &etag) {
        Ok(not_modified(etag))
    } else {
        Ok((
            [
                (header::ETAG, etag),
                (header::CONTENT_TYPE, "application/json".into()),
            ],
            body()?,
        )
            .into_response())
    }
}

fn conditional(headers: &HeaderMap, value: Value) -> Result<axum::response::Response> {
    let bytes = serde_json::to_vec(&value)?;
    tagged(headers, tag(&bytes), || Ok(bytes))
}

// Quota and subscription refreshes have independent cooldowns and capacity.
struct Refreshes {
    slots: Mutex<HashMap<Uuid, Arc<Mutex<u64>>>>,
    permits: Semaphore,
    shutdown_code: &'static str,
}

impl Refreshes {
    fn new(shutdown_code: &'static str) -> Self {
        Self {
            slots: Mutex::new(HashMap::new()),
            permits: Semaphore::new(2),
            shutdown_code,
        }
    }

    async fn lock_account(&self, id: Uuid) -> OwnedMutexGuard<u64> {
        let slot = self.slots.lock().await.entry(id).or_default().clone();
        slot.lock_owned().await
    }

    async fn acquire(&self) -> Result<SemaphorePermit<'_>> {
        self.permits
            .acquire()
            .await
            .map_err(|_| crate::error::Error::new(self.shutdown_code, "服务正在退出。"))
    }
}

pub struct AdminState {
    logs: Mutex<crate::service_log::Settings>,
    pub responses: crate::responses::Store,
    pub(crate) files: Arc<crate::attachments::Files>,
    pub(crate) request_memory: crate::responses::RequestMemory,
    pub(crate) upstream_connections: crate::upstream::Connections,
    pub profiles: Profiles,
    pub(crate) desktop_control: desktop::Controller,
    pub(crate) native_runtime: Arc<crate::installation::managed::Manager>,
    pub operations: Arc<Operations>,
    pub(crate) access: Arc<crate::admin_access::Access>,
    token: Option<String>,
    origin: String,
    network_endpoints: Vec<crate::network::Endpoint>,
    local_policy: crate::network::AccessPolicy,
    pub jobs: Mutex<Vec<Job>>,
    reports: Mutex<diagnostics::Reports>,
    key_validator: std::sync::Mutex<Option<api_keys::Validator>>,
    account_setup: setup::Setup,
    account_stops: std::sync::Mutex<activation::PendingStops>,
    local_inspections: Mutex<local_connection::Inspections>,
    local_detection: Mutex<()>,
    quota_refreshes: Refreshes,
    subscription_refreshes: Refreshes,
    batch_lock: Mutex<()>,
    installation_check: std::sync::Mutex<Option<(serde_json::Value, u64)>>,
    busy: AtomicBool,
    pub(crate) tasks: TaskTracker,
    restart_pipe: Mutex<Option<tokio::process::ChildStdin>>,
    service_action: tokio::sync::watch::Sender<Option<server::ServiceAction>>,
    pub(crate) shutdown: tokio_util::sync::CancellationToken,
}
impl AdminState {
    pub(crate) fn management_allows(&self, headers: &HeaderMap) -> bool {
        self.local_policy
            .allows_with_public(headers, self.access.public())
    }
    async fn read_operations_snapshot(self: &Arc<Self>) -> Result<Value> {
        let state = self.clone();
        tokio::task::spawn_blocking(move || state.operations_snapshot())
            .await
            .map_err(|_| crate::error::Error::new("OPERATIONS_STORAGE", "管理快照读取任务失败。"))
    }

    fn operations_snapshot(&self) -> Value {
        let mut snapshot = self.operations.snapshot();
        snapshot["responseBindings"] = self.responses.snapshot();
        snapshot
    }

    pub(crate) fn local_access_policy(&self) -> crate::network::AccessPolicy {
        self.local_policy.clone()
    }
    pub async fn new(port: u16, root: PathBuf, token: String) -> Result<Arc<Self>> {
        Self::new_with_network(port, root, Some(token), vec![]).await
    }
    pub async fn new_with_network(
        port: u16,
        root: PathBuf,
        token: Option<String>,
        network_endpoints: Vec<crate::network::Endpoint>,
    ) -> Result<Arc<Self>> {
        let mut profiles = Profiles::open(root.clone()).await?;
        let operations = Operations::open(&root.join("operations"))?;
        profiles.use_proxy_settings(operations.clone());
        operations.remove_desktop_route()?;
        for id in operations.pending_account_deletions() {
            match profiles.delete(id).await {
                Ok(()) => operations.finish_account_delete(id)?,
                Err(error) => {
                    crate::service_log::event!("account_delete_pending: {id} {}", error.code)
                }
            }
        }
        operations.register_accounts(&profiles.metadata().await)?;
        let access = crate::admin_access::Access::open(root.join("admin-access.json")).await?;
        profiles.configure_siwc(access.clone(), !network_endpoints.is_empty());
        let state = Arc::new(Self {
            logs: Mutex::new(crate::service_log::Settings::load(
                root.join("service-log.json"),
            )?),
            responses: crate::responses::Store::with_persistent_bindings(operations.clone())?,
            request_memory: Default::default(),
            files: Default::default(),
            upstream_connections: Default::default(),
            profiles,
            desktop_control: desktop::Controller::default(),
            native_runtime: Arc::new(crate::installation::managed::Manager::open(
                root.canonicalize()?
                    .parent()
                    .unwrap_or(&root)
                    .join("native-codex"),
                std::env::current_dir()?.join(".cache/launch-config.json"),
            )),
            operations,
            access,
            token,
            origin: format!("http://127.0.0.1:{port}"),
            local_policy: crate::network::AccessPolicy::local(port),
            network_endpoints,
            jobs: Mutex::new(Vec::new()),
            reports: Default::default(),
            key_validator: Default::default(),
            account_setup: Default::default(),
            account_stops: std::sync::Mutex::new(Default::default()),
            local_inspections: Mutex::new(Default::default()),
            local_detection: Mutex::new(()),
            quota_refreshes: Refreshes::new("SERVICE_DRAINING"),
            subscription_refreshes: Refreshes::new("SERVICE_SHUTDOWN"),
            batch_lock: Mutex::new(()),
            installation_check: Default::default(),
            busy: AtomicBool::new(false),
            tasks: TaskTracker::new(),
            restart_pipe: Mutex::new(None),
            service_action: tokio::sync::watch::Sender::new(None),
            shutdown: tokio_util::sync::CancellationToken::new(),
        });
        Ok(state)
    }
}
pub fn router(state: Arc<AdminState>, web: PathBuf) -> Router {
    let api = Router::new()
        .route(
            "/settings/transport",
            get(transport::read).post(transport::save),
        )
        .route(
            "/settings/access",
            get(crate::admin_access::settings).post(crate::admin_access::update_settings),
        )
        .route("/session/logout", post(crate::admin_access::logout))
        .route("/overview", get(overview))
        .route("/model-catalog", get(diagnostics::model_catalog))
        .route("/native-runtime/actions", post(native_runtime::start))
        .route("/native-runtime/settings", post(native_runtime::settings))
        .route("/native-runtime/cancel", post(native_runtime::cancel))
        .route("/service/stop", post(stop_service))
        .route("/service/restart", post(restart_service))
        .route("/desktop/start", post(start_desktop))
        .route("/desktop/stop", post(stop_desktop))
        .route("/accounts", post(create_account))
        .route("/accounts/{id}/upstream", post(accounts::update_upstream))
        .route("/accounts/{id}/metadata", post(accounts::update_metadata))
        .route("/accounts/metrics", get(operations::account_metrics))
        .route("/accounts/order", post(operations::account_order))
        .route(
            "/accounts/batch",
            post(batch::submit).layer(DefaultBodyLimit::max(4 * 1024 * 1024)),
        )
        .route("/accounts/export", post(batch::export))
        .route("/settings/model-trace", post(model_trace::settings))
        .route("/settings/model-trace/update", post(model_trace::update))
        .route("/accounts/{id}/model-trace", post(model_trace::start))
        .route(
            "/accounts/{id}/model-trace/cancel",
            post(model_trace::cancel),
        )
        .route("/accounts/{id}/quota", get(quota::read))
        .route("/accounts/{id}/subscription", get(subscription::read))
        .route(
            "/accounts/{id}/subscription/refresh",
            post(subscription::refresh),
        )
        .route("/accounts/{id}/quota/refresh", post(quota::refresh))
        .route("/accounts/{id}/quota/reset", post(quota::consume_reset))
        .route(
            "/accounts/{id}/quota/reset/automation",
            get(quota::read_automation).post(quota::update_automation),
        )
        .route("/local-connection/inspect", post(local_connection::inspect))
        .route("/local-connection/connect", post(local_connection::connect))
        .route("/accounts/{id}", axum::routing::delete(delete_account))
        .route("/accounts/{id}/start", post(start_account))
        .route("/accounts/{id}/activation", post(set_activation))
        .route("/accounts/{id}/stop", post(stop_account))
        .route("/accounts/{id}/restart", post(restart_account))
        .route(
            "/accounts/{id}/login",
            post(login_account).get(login_status),
        )
        .route("/accounts/{id}/login/callback", post(login_callback))
        .route("/accounts/{id}/login/cancel", post(cancel_login))
        .route("/accounts/{id}/logout", post(accounts::logout_account))
        .route(
            "/accounts/{id}/credentials",
            post(import_token).delete(logout_credentials),
        )
        .route(
            "/accounts/{id}/credentials/desktop",
            post(link_desktop_credentials),
        )
        .route("/jobs", post(start_job))
        .route("/operations", get(operations))
        .route("/capabilities", get(capabilities))
        .route("/accounts/{id}/features/verify", post(verify_feature))
        .route("/accounts/{id}/features", post(set_features))
        .route("/statistics", get(statistics))
        .route("/api-keys", get(api_keys).post(create_api_key))
        .route("/api-keys/export", get(export_api_keys))
        .route(
            "/api-keys/import",
            post(import_api_keys).layer(axum::extract::DefaultBodyLimit::max(8 * 1024 * 1024)),
        )
        .route(
            "/api-keys/{id}",
            post(update_api_key).delete(delete_api_key),
        )
        .route("/api-keys/{id}/group", post(set_api_key_group))
        .route("/api-keys/{id}/concurrency", post(set_api_key_concurrency))
        .route("/queue", get(queue))
        .route("/requests", axum::routing::delete(clear_request_history))
        .route("/requests/{id}/cancel", post(cancel_request))
        .route("/requests/{id}/content", get(request_content))
        .route("/settings/connection", post(operations::set_connection))
        .route("/settings/concurrency", post(set_concurrency))
        .route("/accounts/{id}/proxy", post(proxy::set_proxy))
        .route("/accounts/{id}/location", post(location::save))
        .route("/accounts/{id}/location/detect", post(location::detect))
        .route("/location/options", get(location::options))
        .route("/settings/queue", post(set_queue))
        .route("/settings/model-mappings", post(set_model_mappings))
        .route("/settings/native-affinity", post(set_native_affinity))
        .route("/settings/request-body-limit", post(set_request_body_limit))
        .route("/settings/service-log", get(logs::get).post(logs::save))
        .route("/settings/service-log/clear", post(logs::clear))
        .route("/settings/retention", post(set_retention))
        .route(
            "/settings/debug",
            get(operations::debug_settings).post(operations::set_debug),
        )
        .route("/groups", post(create_group))
        .route("/groups/{id}", post(update_group).delete(delete_group))
        .route("/groups/{id}/members", post(operations::update_members))
        .route(
            "/groups/{id}/keys/{key}/copy",
            post(api_keys::copy_group_key),
        )
        .route("/groups/{id}/keys", get(api_keys::group_keys))
        .route("/groups/{id}/check", post(check_group))
        .route("/accounts/{id}/policy", post(account_policy))
        .route("/accounts/{id}/check", post(check_account))
        .route("/accounts/{id}/route", post(set_route))
        .route(
            "/accounts/{id}/chat-test",
            post(chat_test::start).layer(DefaultBodyLimit::max(24 * 1024 * 1024)),
        )
        .route_layer(middleware::from_fn_with_state(state.clone(), authorize))
        .layer(DefaultBodyLimit::max(64 * 1024));
    Router::new().nest("/api",api)
        .route("/api/session",get(session))
        .route("/api/session/login",post(crate::admin_access::login).layer(DefaultBodyLimit::max(4096)))
        .route("/healthz",get(|State(state):State<Arc<AdminState>>|async move{Json(json!({"status":"ok","implementation":"rust","inferenceEnabled":state.operations.has_inference_routes()}))}))
        .nest("/v1",crate::client_api::router(state.clone()))
        .fallback_service(ServeDir::new(web).append_index_html_on_directories(true))
        .layer(middleware::from_fn_with_state(state.clone(), crate::network::public_access))
        .layer(SetResponseHeaderLayer::overriding(axum::http::header::CACHE_CONTROL,HeaderValue::from_static("no-store")))
        .layer(SetResponseHeaderLayer::overriding(axum::http::header::X_CONTENT_TYPE_OPTIONS,HeaderValue::from_static("nosniff")))
        .layer(SetResponseHeaderLayer::overriding(axum::http::header::REFERRER_POLICY,HeaderValue::from_static("no-referrer")))
        .layer(SetResponseHeaderLayer::overriding(axum::http::header::CONTENT_SECURITY_POLICY,HeaderValue::from_static("default-src 'self'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' data:; media-src 'self' blob:; frame-ancestors 'none'; base-uri 'none'; form-action 'self'")))
        .with_state(state)
}
