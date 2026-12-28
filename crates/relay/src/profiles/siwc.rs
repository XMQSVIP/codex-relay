//! Sign in with ChatGPT uses a separate registration, not Codex auth.json.
use super::{Profiles, RemoteLogout};
use crate::{
    app_server_proxy::ProxyConfig,
    error::{Error, Result},
    oauth,
    provider::Provider,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use uuid::Uuid;
pub(super) mod quota;
mod tokens;
pub(super) use tokens::{Authorization, Callback};
#[cfg(test)]
mod tests;

pub(crate) const NAME: &str = "codex-relay";
pub(crate) const RESOURCE: &str = "https://api.openai.com/v1";
pub(crate) const PROVIDER: &str = "openai_chatgpt_plan";
const ISSUER: &str = "https://auth.openai.com";
const TOKEN: &str = "https://auth.openai.com/api/accounts/oauth/token";
const DYNAMIC: &str = "dynamic_agent_client";
const PLAN: &str = "chatgpt.tokens.use.direct";

#[derive(Default)]
pub(super) struct Controls {
    pub(super) admin: Option<Arc<crate::admin_access::Access>>,
    listeners: bool,
    #[cfg(test)]
    test_url: Option<String>,
    refresh:
        std::sync::Mutex<std::collections::HashMap<Uuid, std::sync::Weak<tokio::sync::Mutex<()>>>>,
}
#[derive(Serialize, Deserialize)]
pub(in crate::profiles) struct Registration {
    client_id: String,
    subject: String,
    host: String,
    pub(in crate::profiles) email: Option<String>,
    session: Option<Session>,
}
#[derive(Serialize, Deserialize)]
struct Session {
    access_token: String,
    refresh_token: String,
    scope: String,
    expires: u64,
    refreshing: bool,
    generation: Uuid,
}

// Never serialize this into route metadata, child arguments, or management responses.
pub(crate) struct Access {
    bearer: String,
    #[cfg(test)]
    pub(super) test_url: Option<String>,
    auth: String,
    generation: Uuid,
}
impl Access {
    pub(super) fn key(access: Option<&Self>, key: [u8; 32]) -> Result<[u8; 32]> {
        match access {
            Some(a) => super::warm::digest(&(key, a.generation)),
            None => Ok(key),
        }
    }
    pub(super) fn endpoint(&self) -> &str {
        #[cfg(test)]
        if let Some(endpoint) = &self.test_url {
            return endpoint;
        }
        RESOURCE
    }
    pub(crate) fn configure(&self, command: &mut tokio::process::Command) {
        let endpoint = self.endpoint();
        command.env("ACCESS_TOKEN", &self.bearer);
        command.args(["-c", &format!("model_provider={PROVIDER:?}")]);
        for setting in [
            "name=\"ChatGPT plan\"",
            &format!("base_url={endpoint:?}"),
            "env_key=\"ACCESS_TOKEN\"",
            "wire_api=\"responses\"",
            "requires_openai_auth=false",
            "supports_websockets=false",
            "request_max_retries=0",
            "stream_max_retries=0",
        ] {
            command.args(["-c", &format!("model_providers.{PROVIDER}.{setting}")]);
        }
        command.args([
            "-c",
            "features.enable_request_compression=false",
            "-c",
            "features.unbounded_connection_retries=false",
        ]);
    }
    pub(crate) fn provider(&self, model: &str) -> Provider {
        Provider {
            execution: Default::default(),
            id: PROVIDER.into(),
            model: model.into(),
            base_url: RESOURCE.into(),
            auth: self.auth.clone(),
            forward_headers: vec!["authorization".into()],
            required_headers: vec!["authorization".into()],
            mcp_servers: vec![],
        }
    }
    pub(super) fn headers(&self) -> Result<reqwest::header::HeaderMap> {
        use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
        let mut headers = HeaderMap::new();
        let mut token =
            HeaderValue::from_str(&format!("Bearer {}", self.bearer)).map_err(|_| invalid())?;
        token.set_sensitive(true);
        headers.insert(AUTHORIZATION, token);
        headers.insert("originator", HeaderValue::from_static(NAME));
        Ok(headers)
    }
    // Never take a destination or authorization headers from the incoming request.
    pub(super) async fn compact_request(
        &self,
        proxy: &ProxyConfig,
    ) -> Result<reqwest::RequestBuilder> {
        Ok(client(proxy)
            .await?
            .post(format!("{}/responses/compact", self.endpoint()))
            .headers(self.headers()?)
            .header(reqwest::header::ACCEPT, "application/json")
            .timeout(Duration::from_secs(300)))
    }
    pub(crate) async fn models(&self, proxy: &ProxyConfig) -> Result<Vec<String>> {
        let body = self.model_catalog(proxy).await?;
        catalog(&body)
    }
    pub(super) async fn model_catalog(&self, proxy: &ProxyConfig) -> Result<Value> {
        let response = client(proxy)
            .await?
            .get(format!("{}/models", self.endpoint()))
            .headers(self.headers()?)
            .send()
            .await
            .map_err(|_| unavailable())?;
        if !response.status().is_success() {
            return Err(unavailable());
        }
        crate::upstream::read_json(response).await
    }
}
fn catalog(body: &Value) -> Result<Vec<String>> {
    let mut ids = vec![];
    for m in body["models"]
        .as_array()
        .filter(|m| m.len() <= 512)
        .ok_or_else(unavailable)?
    {
        if m["visibility"] == "list"
            && let Some(slug) = m["slug"]
                .as_str()
                .filter(|s| crate::provider::valid_model_id(s))
        {
            ids.push(slug.to_owned());
        }
    }
    if ids.is_empty() {
        return Err(unavailable());
    }
    Ok(ids)
}
fn unavailable() -> Error {
    Error::new(
        "SIWC_MODELS",
        "无法读取 SIWC 账户的可用模型，请检查授权及网络。",
    )
}
// A plan limit can be specific to this application. Keep any explicit
// Retry-After, but never infer a subscription reset time or quota block.
pub(crate) fn request_error(error: Error) -> Error {
    if matches!(
        error.code.as_str(),
        "UPSTREAM_QUOTA_EXHAUSTED" | "UPSTREAM_SCOPED_QUOTA_EXHAUSTED" | "UPSTREAM_RATE_LIMITED"
    ) {
        let mut limited = rate_limited();
        limited.retry_after = error.retry_after;
        return limited;
    }
    error
}

fn rate_limited() -> Error {
    Error::new(
        "UPSTREAM_RATE_LIMITED",
        "SIWC 请求受限。请在 ChatGPT 设置的用量页面核对应用和套餐限额。",
    )
}

pub(super) fn usage_error(value: &Value) -> Option<Error> {
    let code = value["error"]["code"]
        .as_str()
        .or_else(|| value["response"]["error"]["code"].as_str())
        .or_else(|| value["code"].as_str())?;
    match code {
        "subscription_sharing_usage_limit_exceeded" => Some(rate_limited()),
        "subscription_sharing_usage_unavailable" => Some(Error::new(
            "UPSTREAM_UNAVAILABLE",
            "上游暂时无法确认用量，请稍后再试。",
        )),
        _ => None,
    }
}

pub(super) fn unsupported() -> Error {
    Error::new(
        "ENDPOINT_NOT_SUPPORTED",
        "SIWC 实验账户支持 Responses 推理与显式压缩，不支持此操作。",
    )
}
fn invalid() -> Error {
    Error::new("SIWC_AUTH", "SIWC 凭据或身份校验失败，请重新授权。")
}
fn expired() -> Error {
    Error::new(
        "OAUTH_NOT_SIGNED_IN",
        "SIWC 未登录或续期未确认，请重新授权。",
    )
}
fn exchange_error() -> Error {
    Error::new(
        "SIWC_EXCHANGE",
        "SIWC 令牌交换未完成，请检查网络并重新授权。",
    )
}
async fn client(proxy: &ProxyConfig) -> Result<reqwest::Client> {
    proxy
        .resolved()
        .await?
        .client_builder()?
        .timeout(Duration::from_secs(20))
        .retry(reqwest::retry::never())
        .build()
        .map_err(|_| exchange_error())
}
async fn read(request: reqwest::RequestBuilder) -> Result<Value> {
    let mut response = request.send().await.map_err(|_| exchange_error())?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(exchange_error());
    }
    let mut bytes = vec![];
    while let Some(chunk) = response.chunk().await.map_err(|_| exchange_error())? {
        if bytes.len() + chunk.len() > 128 * 1024 {
            return Err(invalid());
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| invalid())
}
async fn load(path: &Path) -> Result<Option<Registration>> {
    if !tokio::fs::try_exists(path).await? {
        return Ok(None);
    }
    Ok(Some(serde_json::from_value(oauth::load(path).await?)?))
}
impl Profiles {
    pub(crate) fn configure_siwc(
        &mut self,
        admin: Arc<crate::admin_access::Access>,
        listeners: bool,
    ) {
        self.siwc.admin = Some(admin);
        self.siwc.listeners = listeners;
    }
    pub(crate) fn require_private_siwc(&self) -> Result<()> {
        if self.siwc.listeners || self.siwc.admin.as_ref().is_some_and(|a| a.public()) {
            return Err(Error::new(
                "INVALID_INPUT",
                "SIWC 仅供个人自托管。请先关闭「允许公网用户访问」及额外客户端监听器。",
            ));
        }
        Ok(())
    }
    pub(crate) async fn is_siwc(&self, id: Uuid) -> Result<bool> {
        Ok(self.source(id).await? == "siwc")
    }
    pub(super) fn siwc_path(&self, id: Uuid) -> PathBuf {
        self.root.join(id.to_string()).join("siwc.json")
    }
    pub(super) async fn siwc_signed_in(&self, id: Uuid) -> Result<bool> {
        Ok(load(&self.siwc_path(id))
            .await?
            .and_then(|r| r.session)
            .is_some_and(|s| !s.refreshing))
    }
    pub(crate) async fn require_siwc_session(&self, id: Uuid) -> Result<()> {
        if load(&self.siwc_path(id))
            .await?
            .is_some_and(|r| r.session.is_some())
        {
            Ok(())
        } else {
            Err(Error::new(
                "INVALID_INPUT",
                "此账户没有可退出的 SIWC 会话。",
            ))
        }
    }
    // Account setup and the process-wide login-start lock serialize host creation.
    pub(super) async fn siwc_host(&self) -> Result<String> {
        let path = self.root.join("siwc-host.json");
        if tokio::fs::try_exists(&path).await? {
            let id: Uuid = serde_json::from_value(oauth::load(&path).await?)?;
            return Ok(id.urn().to_string());
        }
        let id = Uuid::new_v4();
        oauth::save(&path, &json!(id)).await?;
        Ok(id.urn().to_string())
    }
    async fn siwc_guard(&self, id: Uuid) -> tokio::sync::OwnedMutexGuard<()> {
        let mutex = {
            let mut map = self.siwc.refresh.lock().unwrap();
            map.retain(|_, v| v.strong_count() > 0);
            let slot = map.entry(id).or_default();
            let mutex = slot.upgrade().unwrap_or_default();
            *slot = Arc::downgrade(&mutex);
            mutex
        };
        mutex.lock_owned().await
    }
    pub(super) async fn siwc_access(&self, id: Uuid) -> Result<Access> {
        self.require_source(id, "siwc").await?;
        self.require_private_siwc()?;
        self.require_no_login(id)?;
        let _guard = self.siwc_guard(id).await;
        let path = self.siwc_path(id);
        let mut record = load(&path).await?.ok_or_else(expired)?;
        if record.host != self.siwc_host().await? {
            return Err(invalid());
        }
        let s = record
            .session
            .as_ref()
            .filter(|s| !s.refreshing)
            .ok_or_else(expired)?;
        if s.expires <= crate::now_ms() / 1000 + 120 {
            let http = client(&self.account_proxy(id)).await?;
            record.refresh(&path, &http, TOKEN).await?;
        }
        let session = record.session.ok_or_else(expired)?;
        tokens::check_scope(&session.scope)?;
        let fingerprint = super::warm::digest(&(record.subject, record.client_id))?;
        Ok(Access {
            #[cfg(test)]
            test_url: self.siwc.test_url.clone(),
            bearer: session.access_token,
            auth: format!("siwc:{}", hex::encode(fingerprint)),
            generation: session.generation,
        })
    }
    pub(super) async fn check_siwc(&self, id: Uuid) -> Result<Value> {
        let access = self.siwc_access(id).await?;
        access.models(&self.account_proxy(id)).await?;
        Ok(json!({"accountId":id,"pid":null,"credentialsLoaded":true,"inferenceDispatched":false}))
    }
    pub(crate) async fn siwc_logout(&self, id: Uuid) -> Result<RemoteLogout> {
        self.require_source(id, "siwc").await?;
        let _stopping = self.stop_for_maintenance(id).await?;
        self.forget_login(id);
        let _guard = self.siwc_guard(id).await;
        let path = self.siwc_path(id);
        if let Some(mut record) = load(&path).await?
            && let Some(session) = record.session.take()
        {
            let remote = tokens::revoke(
                &self.account_proxy(id),
                &record.client_id,
                &session.refresh_token,
            )
            .await;
            oauth::save(&path, &serde_json::to_value(record)?).await?;
            return Ok(if remote.is_ok() {
                RemoteLogout::SiwcRevoked
            } else {
                RemoteLogout::SiwcUnconfirmed
            });
        }
        Err(Error::new(
            "INVALID_INPUT",
            "此账户没有可退出的 SIWC 会话。",
        ))
    }
}

// A bundled catalog is only a source of native model metadata and tool policy.
// Restrict every host (including cold starts) to the visible account catalog.
pub(crate) fn select(
    available: &[String],
    requested: Option<&str>,
    bundled: &mut Value,
) -> Result<String> {
    let models = bundled["models"].as_array_mut().ok_or_else(unavailable)?;
    models.retain(|m| available.iter().any(|slug| m["slug"] == slug.as_str()));
    available
        .iter()
        .find(|slug| {
            requested.is_none_or(|m| m == slug.as_str())
                && models.iter().any(|m| m["slug"] == slug.as_str())
        })
        .cloned()
        .ok_or_else(|| {
            Error::new(
                "SIWC_MODELS",
                "请求模型不在 SIWC 与本机 Codex 的共用目录中。",
            )
        })
}
pub(super) fn filter_models(
    caps: &mut crate::operations::NativeCapabilities,
    backend: &crate::backend::Backend,
) -> Result<()> {
    caps.models.retain_mut(|m| {
        if let Some(inputs) = m["inputModalities"].as_array_mut() {
            inputs.retain(|i| i != "audio");
        }
        m["model"]
            .as_str()
            .is_some_and(|model| backend.supports_response_model(model))
    });
    caps.image_generation = Some(false);
    if caps.models.is_empty() {
        return Err(unavailable());
    }
    Ok(())
}
