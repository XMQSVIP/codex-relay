//! Wire settings for a single remote compaction. Never copy caller credentials,
//! raw thread identifiers, installation metadata or internal routing headers.
use crate::{
    app_server_proxy::ResolvedProxy,
    error::{Error, Result},
    inference::RequestJob,
    responses::Request,
};
use reqwest::header::{ACCEPT, ACCEPT_ENCODING, CONTENT_TYPE, HeaderMap, HeaderValue};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

pub(in crate::profiles) async fn client(proxy: &ResolvedProxy) -> Result<reqwest::Client> {
    let ca = ["CODEX_CA_CERTIFICATE", "SSL_CERT_FILE"]
        .into_iter()
        .filter_map(std::env::var_os)
        .find(|path| !path.is_empty());
    client_with_ca(proxy, ca.as_deref()).await
}

async fn client_with_ca(
    proxy: &ResolvedProxy,
    ca: Option<&std::ffi::OsStr>,
) -> Result<reqwest::Client> {
    let mut builder = proxy
        .negotiating_client_builder()?
        .retry(reqwest::retry::never());
    // Codex selects rustls for an explicit CA bundle, including on macOS.
    #[cfg(target_os = "macos")]
    if ca.is_none() {
        builder = builder.use_native_tls();
    }
    if let Some(path) = ca {
        let invalid = || Error::new("PROVIDER_CONFIG", "无法加载显式压缩使用的 CA 证书。");
        let file = tokio::fs::File::open(path).await.map_err(|_| invalid())?;
        const MAX_CA_BYTES: usize = 1024 * 1024;
        let mut pem = Vec::new();
        file.take(MAX_CA_BYTES as u64 + 1)
            .read_to_end(&mut pem)
            .await
            .map_err(|_| invalid())?;
        if pem.len() > MAX_CA_BYTES {
            return Err(invalid());
        }
        let certs = reqwest::Certificate::from_pem_bundle(&pem).map_err(|_| invalid())?;
        if certs.is_empty() {
            return Err(invalid());
        }
        for cert in certs {
            builder = builder.add_root_certificate(cert);
        }
    }
    builder
        .build()
        .map_err(|_| Error::new("PROVIDER_CONFIG", "无法创建显式压缩连接。"))
}

// This is an upstream correlation scope only. It grants no thread reuse or
// response access. Ambiguous identities and anonymous subagents have no scope.
fn session(job: &RequestJob, request: &Request) -> Result<Option<String>> {
    let Some(identity) = request.client_session.filter(|_| request.reuse_allowed) else {
        return Ok(None);
    };
    let digest = crate::profiles::warm::digest(&(
        "compaction-session-v1",
        job.access.key_id,
        job.access.group_id,
        job.account,
        job.provider.route_identity(),
        &job.model,
        identity,
    ))?;
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    Ok(Some(
        uuid::Builder::from_custom_bytes(bytes)
            .into_uuid()
            .to_string(),
    ))
}

fn compaction_metadata(request: &Request) -> Option<Value> {
    let raw = request.compaction_body.as_ref()?["client_metadata"]["x-codex-turn-metadata"]
        .as_str()
        .filter(|s| s.len() <= 16 * 1024)?;
    let value: Value = serde_json::from_str(raw).ok()?;
    (value["request_kind"] == "compaction").then_some(value)
}

pub(super) fn prepare(
    job: &RequestJob,
    request: &Request,
    options: &mut Value,
    account: HeaderMap,
    native_hint: Option<uuid::Uuid>,
) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-codex-exclude-stream-fields",
        HeaderValue::from_static("delta.sequence_number,reasoning.added.encrypted_content"),
    );
    headers.insert("x-codex-exclude", HeaderValue::from_static("tools"));
    headers.insert(
        "x-codex-beta-features",
        HeaderValue::from_static("remote_compaction_v2"),
    );

    let source = compaction_metadata(request).unwrap_or_default();
    let mut turn = json!({"request_kind":"compaction", "turn_id":job.request_id});
    let mut metadata = json!({"turn_id":job.request_id});
    if let Some(originator) = account.get("originator").and_then(|v| v.to_str().ok()) {
        metadata["originator"] = json!(originator);
    }
    // Only keep known protocol values. In particular never infer a manual
    // trigger for a client's automatic compaction.
    let mut details = json!({"implementation":"responses_compaction_v2"});
    for (key, allowed) in [
        ("trigger", &["manual", "auto"][..]),
        ("reason", &["user_requested", "context_window_exceeded"][..]),
        (
            "phase",
            &["standalone_turn", "pre_turn", "mid_turn", "post_turn"][..],
        ),
        ("strategy", &["memento"][..]),
    ] {
        if let Some(value) = source["compaction"][key]
            .as_str()
            .filter(|v| allowed.contains(v))
        {
            details[key] = json!(value);
        }
    }
    turn["compaction"] = details;
    let scoped = session(job, request)?;
    if let Some(id) = &scoped {
        for key in ["session_id", "thread_id"] {
            turn[key] = json!(id);
            metadata[key] = json!(id);
        }
        if let Some(number) = source["window_number"]
            .as_u64()
            .filter(|n| *n <= u32::MAX as u64)
        {
            let window = format!("{id}:{number}");
            headers.insert("x-codex-window-id", window.parse().unwrap());
            metadata["x-codex-window-id"] = json!(window);
            turn["window_id"] = json!(window);
            turn["window_number"] = json!(number);
        }
        if request.session_cache_hint() {
            // Only prompt routing may follow the exact native transcript. The
            // independent HTTP call keeps its scoped session and window IDs.
            options["prompt_cache_key"] = match native_hint {
                Some(thread) => json!(thread),
                None => json!(id),
            };
        }
    }
    let turn = turn.to_string();
    headers.insert("x-codex-turn-metadata", turn.parse().unwrap());
    metadata["x-codex-turn-metadata"] = json!(turn);
    options["client_metadata"] = metadata;
    headers.insert(
        "x-client-request-id",
        job.request_id.to_string().parse().unwrap(),
    );
    if let Some(id) = scoped {
        headers.insert("session-id", id.parse().unwrap());
        headers.insert("thread-id", id.parse().unwrap());
    }
    headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.extend(account);
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("zstd,gzip"));
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{operations::ClientAccess, provider::Provider, responses::affinity};
    use uuid::Uuid;

    #[tokio::test]
    async fn custom_ca_negotiates_http2_without_changing_other_account_connections() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let tls = axum_server::tls_rustls::RustlsConfig::from_pem(
            cert.cert.pem().into_bytes(),
            cert.signing_key.serialize_pem().into_bytes(),
        )
        .await
        .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("https://{}/responses", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let app =
                axum::Router::new().route("/responses", axum::routing::post(|| async { "ok" }));
            axum_server::from_tcp_rustls(listener, tls)
                .unwrap()
                .serve(app.into_make_service())
                .await
                .unwrap();
        });
        let proxy = ResolvedProxy::default();
        let ca = tempfile::NamedTempFile::new().unwrap();
        let path = ca.path().as_os_str();
        assert!(client_with_ca(&proxy, Some(path)).await.is_err());
        std::fs::write(path, cert.cert.pem()).unwrap();
        let client = client_with_ca(&proxy, Some(path)).await.unwrap();
        let response = client.post(&url).send().await.unwrap();
        assert_eq!(response.version(), reqwest::Version::HTTP_2);
        assert!(
            client_with_ca(&proxy, None)
                .await
                .unwrap()
                .post(&url)
                .send()
                .await
                .is_err()
        );
        let other = proxy
            .client_builder()
            .unwrap()
            .add_root_certificate(
                reqwest::Certificate::from_pem(cert.cert.pem().as_bytes()).unwrap(),
            )
            .build()
            .unwrap();
        assert_eq!(
            other.post(&url).send().await.unwrap().version(),
            reqwest::Version::HTTP_11
        );
        server.abort();
    }

    fn job() -> RequestJob {
        RequestJob {
            request_id: Uuid::new_v4(),
            account: Uuid::new_v4(),
            access: ClientAccess {
                key_id: Uuid::new_v4(),
                group_id: Uuid::new_v4(),
                models: vec![],
                alternatives: vec![],
                group_models: vec![],
                denied_models: vec![],
                fast_mode: false,
            },
            provider: Provider {
                execution: Default::default(),
                id: "local".into(),
                model: "m".into(),
                base_url: "https://example.test/v1".into(),
                auth: "none".into(),
                forward_headers: vec![],
                required_headers: vec![],
                mcp_servers: vec![],
            },
            model: "m".into(),
        }
    }

    #[test]
    fn compaction_scope_is_bound_to_authorized_route_and_unambiguous_identity() {
        let mut request = Request::parse(json!({
            "model":"m", "input":[{"type":"compaction_trigger"}],
            "client_metadata":{"thread_id":"client-thread"},
            "prompt_cache_key":"unrelated-hint",
            "instructions":"", "tools":[]
        }))
        .unwrap();
        affinity::apply(&mut request, Default::default());
        let mut job = job();
        let id = session(&job, &request).unwrap().unwrap();
        let mut body = super::super::payload(&request, &request.input);
        let headers = prepare(
            &job,
            &request,
            &mut body.options,
            HeaderMap::new(),
            Some(Uuid::new_v4()),
        )
        .unwrap();
        assert_eq!(headers["thread-id"], id);
        assert_ne!(id, "client-thread");
        assert_eq!(body.options["tools"], json!([]));
        assert_eq!(body.options["instructions"], "");
        assert!(body.options.get("prompt_cache_key").is_none());
        job.request_id = Uuid::new_v4();
        assert_eq!(session(&job, &request).unwrap().unwrap(), id);
        let mut scopes = std::collections::HashSet::from([id]);
        for change in 0..5 {
            match change {
                0 => job.access.key_id = Uuid::new_v4(),
                1 => job.access.group_id = Uuid::new_v4(),
                2 => job.account = Uuid::new_v4(),
                3 => job.provider.base_url.push_str("/other"),
                _ => job.model = "another-model".into(),
            }
            assert!(scopes.insert(session(&job, &request).unwrap().unwrap()));
        }
        request.reuse_allowed = false;
        assert!(session(&job, &request).unwrap().is_none());
    }

    #[test]
    fn anonymous_compaction_ignores_foreign_metadata_and_preserves_account_auth() {
        let request = Request::parse(json!({
            "model":"m","input":[{"type":"compaction_trigger"}],"prompt_cache_key":"private",
            "client_metadata":{
                "originator":"private","x-codex-routing-hint":"private",
                "x-codex-turn-metadata":json!({"request_kind":"compaction",
                    "installation_id":"private", "window_number":12,
                    "compaction":{"trigger":"private", "reason":"private","extra":"private"}
                }).to_string()
            }
        }))
        .unwrap();
        let mut account = HeaderMap::new();
        account.insert(
            "authorization",
            HeaderValue::from_static("Bearer synthetic"),
        );
        account.insert("originator", HeaderValue::from_static("app-server"));
        let mut options = json!({});
        let headers = prepare(
            &job(),
            &request,
            &mut options,
            account,
            Some(Uuid::new_v4()),
        )
        .unwrap();
        assert_eq!(headers["authorization"], "Bearer synthetic");
        assert_eq!(options["client_metadata"]["originator"], "app-server");
        assert!(!options.to_string().contains("private"));
        assert!(options.get("prompt_cache_key").is_none());
        for name in [
            "session-id",
            "thread-id",
            "x-codex-window-id",
            "x-codex-routing-hint",
        ] {
            assert!(!headers.contains_key(name));
        }
    }
}
