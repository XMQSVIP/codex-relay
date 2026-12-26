//! 独立工具的共用原生认证、账户槽位与清理边界；不负责各接口的请求语义。
use super::Profiles;
use crate::{
    backend::Backend,
    error::{Error, Result},
    inference::RequestJob,
    operations::Operations,
};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub(super) struct HttpAuth {
    pub backend: Arc<Backend>,
    pub cwd: std::path::PathBuf,
    pub oauth: bool,
    pub proxy: crate::app_server_proxy::ProxyConfig,
    // A borrowed process is needed only while resolving the authenticated route.
    pub activity: Option<tokio::sync::OwnedRwLockReadGuard<()>>,
}

impl Profiles {
    pub(super) async fn standalone_request<T, F, Fut>(
        &self,
        job: &RequestJob,
        ops: &Operations,
        path: &str,
        cancel: CancellationToken,
        send: F,
    ) -> Result<T>
    where
        F: FnOnce(reqwest::Client, url::Url, reqwest::header::HeaderMap) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        if job.provider.is_siwc() {
            return Err(super::siwc::unsupported());
        }
        let installation = crate::installation::read_with_refresh().await?;
        crate::installation::check_worker(&installation, None)?;
        // A temporary auth process needs an exclusive slot. Prefer an empty
        // slot or grow within the account limit before displacing an idle host.
        let (_slot, mut worker) = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(cancelled()),
            slot = self.response_slot(job.account, ops.account_concurrency(job.account)?, |_| Ok(false)) => slot?,
        };
        if worker.is_some() {
            crate::installation::check_replacement(&installation).await?;
            super::warm::stop_owned(&mut worker).await?;
        }
        let directory = tempfile::Builder::new()
            .prefix("standalone-")
            .tempdir_in(self.root.join(job.account.to_string()).join("workspace"))?;
        let cwd = directory.path().to_path_buf();
        let oauth = self.is_oauth(job.account).await?;
        let home = self.home(job.account);
        let proxy = self.account_proxy(job.account);
        let backend = Arc::new(
            Backend::start_direct_with_proxy(
                &installation,
                directory.path(),
                if oauth { Some(&home) } else { None },
                false,
                &proxy,
            )
            .await?,
        );
        self.track_client(job.account, &backend);
        *backend.response_worker.lock().unwrap() =
            Some(super::warm::Worker::new([0; 32], directory));
        *worker = Some(backend.clone());
        let auth = HttpAuth {
            backend,
            cwd,
            oauth,
            proxy,
            activity: None,
        };
        let result = self
            .authenticated_http(job, ops, path, auth, cancel, send)
            .await;
        // The HTTP future is dropped before releasing capacity or stopping auth.
        super::warm::stop_owned(&mut worker).await?;
        result
    }

    pub(super) async fn authenticated_http<T, F, Fut>(
        &self,
        job: &RequestJob,
        ops: &Operations,
        path: &str,
        auth: HttpAuth,
        cancel: CancellationToken,
        send: F,
    ) -> Result<T>
    where
        F: FnOnce(reqwest::Client, url::Url, reqwest::header::HeaderMap) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        let HttpAuth {
            backend,
            cwd,
            oauth,
            proxy,
            activity,
        } = auth;
        let work = async {
            let (provider, credential, config) = self
                .read_route_with_config(
                    job.account,
                    &backend,
                    &cwd,
                    if oauth {
                        Some(&job.provider.model)
                    } else {
                        None
                    },
                )
                .await?;
            job.check_route(ops, &provider, &job.model)?;
            let selected = &config["model_providers"][&provider.id];
            let openai_auth = provider.id == "openai" || selected["requires_openai_auth"] == true;
            let status = if credential.is_none() && openai_auth {
                backend
                    .rpc
                    .request(
                        "getAuthStatus",
                        json!({"includeToken":true,"refreshToken":false}),
                    )
                    .await?
            } else {
                Value::Null
            };
            let (url, mut headers) = transport(
                &config,
                &provider,
                &status,
                credential.as_ref(),
                path,
                &backend.client_info.name,
                backend.user_agent.as_deref(),
            )?;
            native_headers(
                &mut headers,
                path,
                job.request_id,
                &provider.id,
                backend.installation.app_server_version.as_deref(),
            )?;
            drop(activity);
            let proxy = proxy.resolved().await?;
            let client = crate::codex_http::build(&proxy).await?;
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            job.revalidate(ops)?;
            send(client, url, headers).await
        };
        tokio::pin!(work);
        let mut checks = tokio::time::interval(std::time::Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break Err(cancelled()),
                result = &mut work => break result,
                _ = checks.tick() => if let Err(error) = job.revalidate(ops) { break Err(error); }
            }
        }
    }
}
fn cancelled() -> Error {
    Error::new("REQUEST_CANCELLED", "独立工具请求已取消。")
}
fn invalid() -> Error {
    Error::new(
        "PROVIDER_CONFIG",
        "独立工具接口无法使用当前提供方认证配置。",
    )
}

fn native_headers(
    headers: &mut reqwest::header::HeaderMap,
    path: &str,
    request_id: uuid::Uuid,
    provider: &str,
    app_server_version: Option<&str>,
) -> Result<()> {
    use reqwest::header::HeaderValue;
    let version = app_server_version
        .and_then(|v| v.strip_prefix("codex-cli "))
        .filter(|v| !v.is_empty());
    if provider == "openai"
        && let Some(version) = version
    {
        headers
            .entry("version")
            .or_insert(HeaderValue::from_str(version).map_err(|_| invalid())?);
    }
    // Compaction has its own session scope and turn metadata.
    if path == "responses" {
        return Ok(());
    }
    // No native turn was started. Use only a local correlation ID and the CLI version.
    let mut metadata = json!({"turn_id":request_id});
    if let Some(version) = version {
        metadata["codex_version"] = json!(version);
    }
    headers.insert(
        "x-codex-turn-metadata",
        HeaderValue::from_str(&metadata.to_string()).map_err(|_| invalid())?,
    );
    if matches!(path, "images/generations" | "images/edits") {
        headers.insert(
            "x-codex-image-turn-id",
            request_id.to_string().parse().unwrap(),
        );
    }
    Ok(())
}

fn transport(
    config: &Value,
    provider: &crate::provider::Provider,
    status: &Value,
    credential: Option<&crate::oauth::Credential>,
    path: &str,
    originator: &str,
    user_agent: Option<&str>,
) -> Result<(url::Url, reqwest::header::HeaderMap)> {
    use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
    let selected = &config["model_providers"][&provider.id];
    if ["auth", "gateway_oauth", "aws"]
        .iter()
        .any(|key| !selected[*key].is_null())
    {
        return Err(Error::new(
            "IMAGE_PROVIDER_AUTH_UNSUPPORTED",
            "此提供方的动态认证尚未接入独立工具接口；支持账号 OAuth、API Key 和静态提供方请求头。",
        ));
    }
    let chatgpt = credential.is_some()
        || matches!(
            status["authMethod"].as_str(),
            Some("chatgpt" | "chatgptAuthTokens")
        );
    let explicit = selected["base_url"].as_str().or_else(|| {
        (provider.id == "openai" && credential.is_none())
            .then(|| config["openai_base_url"].as_str())
            .flatten()
    });
    let env_base =
        (provider.id == "openai" && credential.is_none() && config["openai_base_url"].is_null())
            .then(|| std::env::var("OPENAI_BASE_URL").ok())
            .flatten();
    let base = explicit
        .or(env_base.as_deref())
        .unwrap_or(&provider.base_url);
    let mut url = url::Url::parse(base).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    let mut prefix = url.path().trim_end_matches('/').to_owned();
    if chatgpt
        && provider.id == "openai"
        && explicit.is_none()
        && env_base.is_none()
        && !prefix.ends_with("/codex")
    {
        prefix.push_str("/codex");
    }
    url.set_path(&format!("{prefix}/{path}"));
    // Provider parameters are private to this URL. Never copy the caller's query.
    if provider.id != "openai"
        && let Some(params) = selected["query_params"].as_object()
    {
        for (name, value) in params {
            url.query_pairs_mut()
                .append_pair(name, value.as_str().ok_or_else(invalid)?);
        }
    }
    let mut headers = HeaderMap::new();
    for key in ["http_headers", "env_http_headers"] {
        if let Some(values) = selected[key].as_object() {
            for (name, value) in values {
                let name = crate::provider::header_name(name)?;
                let value = value.as_str().ok_or_else(invalid)?;
                let resolved = if key == "env_http_headers" {
                    std::env::var(value).map_err(|_| invalid())?
                } else {
                    value.to_owned()
                };
                headers.insert(
                    HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid())?,
                    HeaderValue::from_str(&resolved).map_err(|_| invalid())?,
                );
            }
        }
    }
    let token = if let Some(credential) = credential {
        Some(credential.access_token.clone())
    } else if let Some(key) = selected["env_key"].as_str() {
        Some(std::env::var(key).map_err(|_| invalid())?)
    } else if let Some(token) = selected["experimental_bearer_token"].as_str() {
        Some(token.to_owned())
    } else {
        status["authToken"].as_str().map(str::to_owned)
    };
    if let Some(token) = token {
        let mut value = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| invalid())?;
        value.set_sensitive(true);
        headers.insert(AUTHORIZATION, value);
    } else if selected["requires_openai_auth"] == true || provider.id == "openai" {
        return Err(Error::new(
            "PROVIDER_AUTH_MISSING",
            "独立工具接口未能读取选中账号的认证信息。",
        ));
    }
    if chatgpt {
        let identity = if let Some(credential) = credential {
            credential.identity.clone()
        } else {
            crate::oauth::parse(&json!({"accessToken":status["authToken"]}))?.identity
        };
        headers.insert(
            "chatgpt-account-id",
            HeaderValue::from_str(&identity.account_id).map_err(|_| invalid())?,
        );
    }
    headers.extend(crate::codex_http::identity(originator, user_agent)?);
    Ok((url, headers))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn provider(id: &str, base: &str) -> crate::provider::Provider {
        crate::provider::Provider {
            execution: Default::default(),
            id: id.into(),
            model: "text-model".into(),
            base_url: base.into(),
            auth: "none".into(),
            forward_headers: vec![],
            required_headers: vec![],
            mcp_servers: vec![],
        }
    }
    #[test]
    fn tool_headers_use_the_local_request_and_running_cli_version() {
        let id = uuid::Uuid::new_v4();
        for path in [
            "images/edits",
            "images/generations",
            "alpha/search",
            "responses",
        ] {
            let mut headers = reqwest::header::HeaderMap::new();
            native_headers(
                &mut headers,
                path,
                id,
                "openai",
                Some("codex-cli 1.2.3-alpha.4"),
            )
            .unwrap();
            assert_eq!(headers["version"], "1.2.3-alpha.4");
            if path == "responses" {
                assert!(!headers.contains_key("x-codex-turn-metadata"));
                assert!(!headers.contains_key("x-codex-image-turn-id"));
                continue;
            }
            let metadata: Value =
                serde_json::from_slice(headers["x-codex-turn-metadata"].as_bytes()).unwrap();
            assert_eq!(
                metadata,
                json!({"turn_id":id,"codex_version":"1.2.3-alpha.4"})
            );
            if path == "alpha/search" {
                assert!(!headers.contains_key("x-codex-image-turn-id"));
            } else {
                assert_eq!(headers["x-codex-image-turn-id"], id.to_string());
            }
        }
    }

    #[test]
    fn image_transport_uses_configured_account_credentials_and_fixed_endpoint() {
        let config = json!({"model_providers":{"local":{
            "base_url":"http://127.0.0.1:1234/v1?api-version=test",
            "query_params":{"route":"a&b"},
            "experimental_bearer_token":"UPSTREAM_ONLY",
            "http_headers":{"x-route":"image"}
        }}});
        let (url, mut headers) = transport(
            &config,
            &provider("local", "http://127.0.0.1:1234/v1"),
            &Value::Null,
            None,
            "images/edits",
            "codex_desktop",
            Some("native-agent"),
        )
        .unwrap();
        assert_eq!(
            url.as_str(),
            "http://127.0.0.1:1234/v1/images/edits?api-version=test&route=a%26b"
        );
        native_headers(
            &mut headers,
            "images/edits",
            uuid::Uuid::new_v4(),
            "local",
            Some("codex-cli 1.2.3"),
        )
        .unwrap();
        assert!(!headers.contains_key("version"));
        assert_eq!(headers["authorization"], "Bearer UPSTREAM_ONLY");
        assert!(headers["authorization"].is_sensitive());
        assert_eq!(headers["x-route"], "image");
        assert_eq!(headers["user-agent"], "native-agent");
        let (url, _) = transport(
            &json!({}),
            &provider("openai", "https://api.openai.com/v1"),
            &json!({"authMethod":"apiKey","authToken":"API_KEY"}),
            None,
            "images/generations",
            "codex_desktop",
            None,
        )
        .unwrap();
        assert_eq!(url.as_str(), "https://api.openai.com/v1/images/generations");
        assert!(
            transport(
                &json!({"model_providers":{"local":{"aws":{}}}}),
                &provider("local", "http://127.0.0.1:1234/v1"),
                &Value::Null,
                None,
                "images/generations",
                "codex_desktop",
                None
            )
            .is_err()
        );
    }

    #[test]
    fn oauth_image_transport_uses_account_binding_and_codex_path() {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        let token = format!("e30.{}.signature", URL_SAFE_NO_PAD.encode(json!({"exp":crate::now_ms()/1000+3600,"https://api.openai.com/auth":{"chatgpt_account_id":"image-account"}}).to_string()));
        let credential = crate::oauth::parse(&json!({"accessToken":token})).unwrap();
        let (url, headers) = transport(
            &json!({}),
            &provider("openai", "https://chatgpt.com/backend-api"),
            &Value::Null,
            Some(&credential),
            "images/generations",
            "codex_desktop",
            None,
        )
        .unwrap();
        assert_eq!(
            url.as_str(),
            "https://chatgpt.com/backend-api/codex/images/generations"
        );
        assert_eq!(headers["chatgpt-account-id"], "image-account");
        assert_eq!(headers["authorization"], format!("Bearer {token}"));
        let (url, search_headers) = transport(
            &json!({}),
            &provider("openai", "https://chatgpt.com/backend-api"),
            &Value::Null,
            Some(&credential),
            "alpha/search",
            "codex_desktop",
            None,
        )
        .unwrap();
        assert_eq!(
            url.as_str(),
            "https://chatgpt.com/backend-api/codex/alpha/search"
        );
        assert_eq!(search_headers["chatgpt-account-id"], "image-account");
        assert_eq!(search_headers["authorization"], format!("Bearer {token}"));
    }
}
