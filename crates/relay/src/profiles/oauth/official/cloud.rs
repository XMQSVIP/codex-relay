//! Account-bound Codex media. Only fixed operations, no arbitrary URLs or MCP servers.
use super::*;
use crate::{
    admin::AdminState,
    execution::RequestContext,
    operations::{ClientAccess, RequestClass, RoutingRequest},
};
use axum::{
    Json, Router,
    body::to_bytes,
    extract::{Extension, Request as HttpRequest, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::json;
use std::{collections::HashMap, sync::Mutex, time::Instant};
mod live;
mod mcp;
const FILES: &str = "/openai/backend-api/files";
const MCP: &str = "/openai/backend-api/ps/mcp";
const LIVE: &str = "/realtime/calls";
const LIMIT: usize = 64 * 1024 * 1024;
const VIDEO: &str = "connector_openai_video_tool";
const SOUND: &str = "connector_openai_audiogen";
const TTL: Duration = Duration::from_secs(3600);

pub(crate) fn routes() -> Router<Arc<AdminState>> {
    Router::new()
        .route(FILES, post(handle))
        .route("/openai/backend-api/files/{id}/uploaded", post(handle))
        .route(MCP, post(handle))
        .route(LIVE, post(handle))
        .route("/live", post(handle))
        .route("/realtime", post(handle).get(live::query))
        .route("/live/{id}", get(live::sideband))
        .route("/realtime/calls/{id}", get(live::sideband))
        .route("/realtime/calls/{id}/hangup", post(handle))
}
fn path(p: &str) -> &str {
    p.strip_prefix("/v1").unwrap_or(p)
}
pub(crate) fn endpoint(p: &str) -> bool {
    let p = path(p);
    ["/openai/backend-api/", "/realtime/", "/live/"]
        .iter()
        .any(|prefix| p.starts_with(prefix))
        || matches!(p, "/live" | "/realtime")
}
pub(crate) fn preflight(p: &str) -> bool {
    let p = path(p);
    matches!(p, FILES | MCP | LIVE | "/live" | "/realtime")
        || upload_id(p).is_some()
        || hangup_id(p).is_some()
}
fn valid(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}
fn upload_id(p: &str) -> Option<&str> {
    p.strip_prefix("/openai/backend-api/files/")?
        .strip_suffix("/uploaded")
        .filter(|s| valid(s))
}
fn hangup_id(p: &str) -> Option<&str> {
    p.strip_prefix("/realtime/calls/")?
        .strip_suffix("/hangup")
        .filter(|s| valid(s))
}
fn bad() -> Error {
    Error::new("INVALID_INPUT", "媒体请求格式、资源引用或工具类型无效。")
}
fn unavailable() -> Error {
    Error::new("INVALID_INPUT", "资源不存在、已过期或不属于当前调用方。")
}
fn denied() -> Error {
    Error::new(
        "UPSTREAM_PERMISSION_DENIED",
        "当前分组没有可用的 B 方案媒体账户。",
    )
}
fn protocol_error() -> Error {
    Error::new("UPSTREAM_INVALID_RESPONSE", "上游媒体响应无效。")
}
fn cancelled() -> Error {
    Error::new("REQUEST_CANCELLED", "媒体请求已取消。")
}
fn allowed(v: &Value, fields: &[&str]) -> bool {
    v.as_object()
        .is_some_and(|m| m.keys().all(|k| fields.contains(&k.as_str())))
}
fn string<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().filter(|s| !s.is_empty()).ok_or_else(bad)
}
fn secure_url(v: &Value, k: &str) -> Result<[u8; 32]> {
    let s = string(v, k)?;
    if s.len() > 16384
        || !url::Url::parse(s).is_ok_and(|u| {
            u.scheme() == "https"
                && u.host_str().is_some()
                && u.username().is_empty()
                && u.password().is_none()
        })
    {
        return Err(bad());
    }
    crate::profiles::warm::digest(&s)
}
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Kind {
    Video,
    Sound,
    Task,
    Live,
}
#[derive(Clone)]
struct Owner {
    key: Uuid,
    account: Uuid,
    route: String,
    model: String,
    expires: Instant,
    download: Option<[u8; 32]>,
    call: CancellationToken,
    side: Arc<tokio::sync::Semaphore>,
}
impl Owner {
    fn new(job: &RequestJob) -> Self {
        Self {
            key: job.access.key_id,
            account: job.account,
            route: crate::operations::runtime::fingerprint(&job.provider),
            model: job.model.clone(),
            expires: Instant::now() + TTL,
            download: None,
            call: CancellationToken::new(),
            side: Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }
    fn matches(&self, job: &RequestJob) -> bool {
        self.key == job.access.key_id
            && self.account == job.account
            && self.model == job.model
            && self.route == crate::operations::runtime::fingerprint(&job.provider)
    }
}
#[derive(Default)]
pub(super) struct Resources(Mutex<HashMap<(Kind, String), Owner>>);
impl Resources {
    fn retain(&self, f: impl Fn(&Owner) -> bool) {
        self.0.lock().unwrap().retain(|_, v| {
            if f(v) {
                true
            } else {
                v.call.cancel();
                false
            }
        });
    }
    pub(super) fn retire(&self, id: Uuid) {
        self.retain(|v| v.account != id);
    }
    pub(super) fn prune(&self) {
        let now = Instant::now();
        self.retain(|v| v.expires > now);
    }
    fn get(&self, kind: Kind, id: &str, key: Uuid) -> Result<Owner> {
        if !valid(id) {
            return Err(unavailable());
        }
        self.0
            .lock()
            .unwrap()
            .get(&(kind, id.to_string()))
            .filter(|v| v.key == key && v.expires > Instant::now() && !v.call.is_cancelled())
            .cloned()
            .ok_or_else(unavailable)
    }
    fn add(&self, kind: Kind, id: &str, job: &RequestJob) -> Result<()> {
        if !valid(id) {
            return Err(protocol_error());
        }
        self.prune();
        let mut map = self.0.lock().unwrap();
        let k = (kind, id.to_string());
        if let Some(existing) = map.get(&k) {
            return if kind == Kind::Task && existing.matches(job) {
                Ok(())
            } else {
                Err(unavailable())
            };
        }
        if map.len() >= 4096 || map.values().filter(|v| v.key == job.access.key_id).count() >= 256 {
            return Err(Error::new("CONCURRENCY_LIMIT", "临时媒体资源已满。"));
        }
        map.insert(k, Owner::new(job));
        Ok(())
    }
    fn confirm(&self, kind: Kind, id: &str, job: &RequestJob, url: [u8; 32]) -> Result<()> {
        let mut map = self.0.lock().unwrap();
        let owner = map
            .get_mut(&(kind, id.to_owned()))
            .filter(|v| v.matches(job) && v.expires > Instant::now())
            .ok_or_else(unavailable)?;
        owner.download = Some(url);
        owner.expires = Instant::now() + TTL;
        Ok(())
    }
    fn remove_call(&self, id: &str, job: &RequestJob) {
        let mut m = self.0.lock().unwrap();
        let k = (Kind::Live, id.to_owned());
        if m.get(&k).is_some_and(|o| o.matches(job))
            && let Some(owner) = m.remove(&k)
        {
            owner.call.cancel();
        }
    }
}
struct Selection {
    model: Option<String>,
    owner: Option<Owner>,
    kind: Kind,
}
impl Selection {
    fn pinned(owner: Owner, kind: Kind) -> Self {
        Self {
            model: Some(owner.model.clone()),
            owner: Some(owner),
            kind,
        }
    }
    fn new(kind: Kind) -> Self {
        Self {
            model: None,
            owner: None,
            kind,
        }
    }
}
fn select(p: &str, v: &mut Value, store: &Resources, key: Uuid) -> Result<Selection> {
    if let Some(id) = upload_id(p) {
        if !allowed(v, &[]) {
            return Err(bad());
        }
        for kind in [Kind::Video, Kind::Sound] {
            if let Ok(o) = store.get(kind, id, key) {
                return Ok(Selection::pinned(o, kind));
            }
        }
        return Err(unavailable());
    }
    if let Some(id) = hangup_id(p) {
        return Ok(Selection::pinned(
            store.get(Kind::Live, id, key)?,
            Kind::Live,
        ));
    }
    if p == MCP {
        return mcp::select(v, store, key);
    }
    if p == FILES {
        if !allowed(
            v,
            &[
                "file_name",
                "file_size",
                "use_case",
                "codex_connector_id",
                "codex_action_name",
                "codex_model",
            ],
        ) || v["use_case"] != "codex"
            || v["file_size"].as_u64().is_none_or(|n| n == 0)
            || string(v, "file_name")?.len() > 512
            || string(v, "file_name")?.contains(['/', '\\'])
            || string(v, "file_name")?.chars().any(char::is_control)
        {
            return Err(bad());
        }
        let connector = v
            .get("codex_connector_id")
            .map(|_| string(v, "codex_connector_id"))
            .transpose()?
            .unwrap_or(VIDEO);
        let action = v
            .get("codex_action_name")
            .map(|_| string(v, "codex_action_name"))
            .transpose()?;
        let kind = match (connector, action) {
            (VIDEO, None | Some("get_metadata" | "video_view")) => Kind::Video,
            (SOUND, Some("extend_audio")) => Kind::Sound,
            _ => return Err(bad()),
        };
        let model = v
            .get("codex_model")
            .map(|_| string(v, "codex_model").map(String::from))
            .transpose()?;
        if model
            .as_deref()
            .is_some_and(|m| !crate::provider::valid_model_id(m))
        {
            return Err(bad());
        }
        // File ownership uses the provider's file ID, never the local basename.
        let suffix = string(v, "file_name")?
            .rsplit_once('.')
            .map(|(_, ext)| ext.to_ascii_lowercase());
        v["file_name"] = match suffix.as_deref() {
            Some(
                ext @ ("mp4" | "webm" | "mov" | "mkv" | "avi" | "mpeg" | "mpg" | "m4v" | "mp3"
                | "flac" | "aac" | "m4a" | "wav" | "ogg" | "opus" | "aiff"),
            ) => json!(format!("media.{ext}")),
            _ => json!("media"),
        };
        return Ok(Selection {
            kind,
            owner: None,
            model,
        });
    }
    if matches!(p, LIVE | "/realtime" | "/live") {
        return live::select(v);
    }
    Err(bad())
}
// The subscription snapshot can be newer than the access token. This is a
// routing hint only: the provider still authorizes every operation.
async fn plan(state: &AdminState, id: Uuid) -> Result<codex_protocol::account::PlanType> {
    use codex_protocol::account::PlanType;
    let sub = state.operations.subscription(id)?;
    if sub["status"] == "stale" {
        return Ok(PlanType::Unknown);
    }
    let plan = match sub["planType"].as_str() {
        Some(value) => value.to_owned(),
        None => state
            .profiles
            .credential_plan_type(id)
            .await?
            .unwrap_or_default(),
    };
    let name = plan.trim().to_ascii_lowercase();
    let name = match name.as_str() {
        "pro_lite" => "prolite",
        "pro_max" => "promax",
        v => v,
    };
    Ok(serde_json::from_value(json!(name)).unwrap_or(PlanType::Unknown))
}
fn paid(plan: codex_protocol::account::PlanType) -> bool {
    use codex_protocol::account::PlanType;
    !matches!(plan, PlanType::Free | PlanType::Unknown)
}
async fn admit(
    state: &AdminState,
    access: ClientAccess,
    ctx: RequestContext,
    sel: &Selection,
    size: usize,
) -> Result<(RequestJob, crate::operations::Lease, Arc<Settings>)> {
    let settings = state.profiles.transport.settings.borrow().clone();
    if !settings.enabled {
        return Err(denied());
    }
    let ops = &state.operations;
    let mut candidates =
        ops.transport_accounts(&access, &settings.account_ids, sel.model.as_deref());
    candidates.sort_by_key(|(id, _)| settings.account_ids.iter().position(|i| i == id));
    for (id, provider) in candidates {
        if !eligible(&provider)
            || sel.owner.as_ref().is_some_and(|o| {
                o.account != id || o.route != crate::operations::runtime::fingerprint(&provider)
            })
        {
            continue;
        }
        if !matches!(state.profiles.credential_source(id).await,Ok(Some(mode)) if matches!(mode.as_str(),"managed"|"external"))
        {
            continue;
        }
        if sel.kind == Kind::Sound && !paid(plan(state, id).await?) {
            continue;
        }
        if sel.kind == Kind::Live
            && sel.owner.is_none()
            && plan(state, id).await? == codex_protocol::account::PlanType::Free
        {
            continue;
        }
        let model = sel.model.clone().unwrap_or_else(|| provider.model.clone());
        let lease = ops
            .acquire_sized(
                &access,
                RoutingRequest {
                    id: ctx.id,
                    endpoint: ctx.endpoint.clone(),
                    client_transport: Some("http".into()),
                    model: model.clone(),
                    class: RequestClass::Multimodal,
                    user_agent: ctx.user_agent.clone(),
                    ..Default::default()
                },
                Some(id),
                size,
            )
            .await?;
        let job = RequestJob {
            request_id: lease.request_id(),
            account: id,
            access: lease.dispatched_access(access),
            provider,
            model,
        };
        if lease.account_id != Some(id)
            || lease
                .provider
                .as_ref()
                .is_none_or(|r| !r.same_route(&job.provider))
            || sel.owner.as_ref().is_some_and(|o| {
                !o.matches(&job) || o.expires <= Instant::now() || o.call.is_cancelled()
            })
        {
            return lease.complete(Err(denied()));
        }
        return Ok((job, lease, settings));
    }
    Err(denied())
}
async fn handle(
    State(state): State<Arc<AdminState>>,
    Extension(access): Extension<ClientAccess>,
    Extension(ctx): Extension<RequestContext>,
    request: HttpRequest,
) -> Response {
    let mut result = run(&state, access, ctx, request)
        .await
        .unwrap_or_else(crate::client_api::client_error);
    result
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    result
}
async fn run(
    state: &AdminState,
    access: ClientAccess,
    mut ctx: RequestContext,
    request: HttpRequest,
) -> Result<Response> {
    let p = path(request.uri().path()).to_string();
    if !preflight(&p) {
        return Err(bad());
    }
    let query = match request.uri().query() {
        None => "",
        Some("intent=quicksilver&architecture=avas" | "architecture=avas&intent=quicksilver")
            if matches!(p.as_str(), LIVE | "/live" | "/realtime") =>
        {
            "?intent=quicksilver&architecture=avas"
        }
        _ => return Err(bad()),
    };
    let ct = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let bytes = to_bytes(request.into_body(), 1024 * 1024)
        .await
        .map_err(|_| Error::new("PAYLOAD_TOO_LARGE", "媒体控制请求不得超过 1 MiB。"))?;
    let mut v = if hangup_id(&p).is_some() && bytes.is_empty() {
        json!({})
    } else if matches!(p.as_str(), LIVE | "/live" | "/realtime")
        && ["application/sdp", "text/plain"]
            .iter()
            .any(|t| crate::http_media::is_type(&ct, t))
    {
        json!({"sdp":std::str::from_utf8(&bytes).map_err(|_|bad())?})
    } else {
        if !crate::http_media::is_type(&ct, "application/json") {
            return Err(bad());
        }
        serde_json::from_slice(&bytes).map_err(|_| bad())?
    };
    if !v.is_object() {
        return Err(bad());
    }
    let store = &state.profiles.official_pool.resources;
    let selection = select(&p, &mut v, store, access.key_id)?;
    ctx.endpoint = Some(format!(
        "/v1{}",
        if upload_id(&p).is_some() {
            "/openai/backend-api/files/{id}/uploaded"
        } else if hangup_id(&p).is_some() {
            "/realtime/calls/{id}/hangup"
        } else {
            &p
        }
    ));
    let (job, lease, settings) = admit(state, access, ctx, &selection, bytes.len()).await?;
    let cancel = state.shutdown.child_token();
    let _guard = crate::inference::CancelOnDrop(cancel.clone());
    let _registration = match state
        .profiles
        .register_inference(job.account, cancel.clone())
    {
        Ok(r) => r,
        Err(e) => return lease.complete(Err(e)),
    };
    let upstream = async {
        let (client, api) = standalone::prepare(&state.profiles, &job, &settings, &cancel).await?;
        job.revalidate(&state.operations)?;
        state
            .operations
            .record_upstream_transport(job.request_id, "http")?;
        let conn = Connection {
            client,
            headers: api.headers,
            job: &job,
            store,
            ops: &state.operations,
        };
        if p == MCP {
            let paid = paid(plan(state, job.account).await?);
            if selection.kind == Kind::Sound && !paid {
                return Err(denied());
            }
            return mcp::process(&conn, v, paid).await;
        }
        if selection.kind == Kind::Live {
            return live::process(&conn, &p, v, query).await;
        }
        let suffix =
            upload_id(&p).map_or_else(|| "/files".to_owned(), |s| format!("/files/{s}/uploaded"));
        let response = conn.post(&suffix, &v).await?;
        let result = read_json(response).await?;
        if let Some(id) = upload_id(&p) {
            if result["status"] == "success" {
                store.confirm(
                    selection.kind,
                    id,
                    &job,
                    secure_url(&result, "download_url").map_err(|_| protocol_error())?,
                )?;
            } else if result["status"] != "retry" {
                return Err(protocol_error());
            }
        } else {
            secure_url(&result, "upload_url").map_err(|_| protocol_error())?;
            store.add(
                selection.kind,
                string(&result, "file_id").map_err(|_| protocol_error())?,
                &job,
            )?;
        }
        Ok(Json(result).into_response())
    };
    let result = tokio::select! {biased;
        _=cancel.cancelled()=>Err(cancelled()),
        _=tokio::time::sleep(Duration::from_secs(300))=>Err(timeout()),
        error=state.operations.active_route_lost(&job, None)=>Err(error),
        result=upstream=>result.and_then(|r|{job.revalidate(&state.operations)?;Ok(r)}),
    };
    lease.complete(result)
}
struct Connection<'a> {
    client: reqwest::Client,
    headers: HeaderMap,
    job: &'a RequestJob,
    store: &'a Resources,
    ops: &'a Operations,
}
fn base() -> String {
    #[cfg(not(test))]
    {
        ORIGIN.into()
    }
    #[cfg(test)]
    {
        tests::base_url()
    }
}
impl Connection<'_> {
    async fn post(&self, path: &str, v: &Value) -> Result<reqwest::Response> {
        self.job.revalidate(self.ops)?;
        checked(
            self.client
                .post(format!("{}{path}", base()))
                .timeout(crate::app_server_proxy::ResolvedProxy::DEFAULT_HTTP_TIMEOUT)
                .headers(self.headers.clone())
                .json(v)
                .send()
                .await,
        )
    }
}
fn checked(response: reqwest::Result<reqwest::Response>) -> Result<reqwest::Response> {
    let r = response.map_err(crate::upstream::http_error)?;
    if !r.status().is_success() {
        return Err(crate::upstream::status_error(r.status()));
    }
    Ok(r)
}
async fn read_json(r: reqwest::Response) -> Result<Value> {
    let body = crate::codex_http::read_limited(r, LIMIT).await?;
    serde_json::from_slice(&body).map_err(|_| protocol_error())
}
