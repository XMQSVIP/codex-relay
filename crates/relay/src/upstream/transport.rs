mod idle;

use super::{Config, Transport, bindings::Binding, passthrough::Payload};
use crate::{
    error::{Error, Result},
    operations::{ClientAccess, Operations},
};
use axum::{
    body::Bytes,
    http::{HeaderMap, Method, StatusCode, header},
};
use futures_util::{FutureExt, SinkExt, Stream, StreamExt};
use serde_json::Value;
use std::{
    collections::HashMap,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        handshake::derive_accept_key,
        protocol::{Role, WebSocketConfig},
    },
};
use uuid::Uuid;

pub(super) struct Socket<S = reqwest::Upgraded> {
    stream: WebSocketStream<S>,
    turns: super::wire::Turns,
    trailers: usize,
}
impl<S> Socket<S> {
    fn new(stream: WebSocketStream<S>) -> Self {
        Self {
            stream,
            turns: Default::default(),
            trailers: 0,
        }
    }
}
struct Reading<S = reqwest::Upgraded> {
    socket: OwnedMutexGuard<Option<Socket<S>>>,
    completed: bool,
}
impl<S> Drop for Reading<S> {
    fn drop(&mut self) {
        if !self.completed {
            *self.socket = None;
        }
    }
}

async fn submit<S>(
    socket: OwnedMutexGuard<Option<Socket<S>>>,
    frame: String,
    reused: bool,
) -> Result<Reading<S>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    // A cancelled write has an unknown outcome, just like an interrupted read.
    let mut reading = Reading {
        socket,
        completed: false,
    };
    let socket = reading.socket.as_mut().unwrap();
    // No request is in flight under this lock. Discard buffered trailers,
    // including untagged errors, without waiting for an idle connection.
    // Frames racing the write are checked by response ID on the read side.
    if reused {
        let mut drained = std::mem::take(&mut socket.trailers);
        while let Some(message) = socket.stream.next().now_or_never() {
            if !matches!(
                message,
                Some(Ok(Message::Text(_)
                    | Message::Binary(_)
                    | Message::Ping(_)
                    | Message::Pong(_)))
            ) {
                return Err(Error::new(
                    "UPSTREAM_CONNECTION_FAILED",
                    "上游 WebSocket 已关闭，未提交请求。",
                ));
            }
            drained += 1;
            if drained > 32 {
                return Err(Error::new(
                    "UPSTREAM_INVALID_RESPONSE",
                    "上游 WebSocket 残留事件过多，未提交请求。",
                ));
            }
        }
    }
    if socket
        .stream
        .send(Message::Text(frame.into()))
        .await
        .is_err()
    {
        return Err(Error::new(
            "UPSTREAM_CONNECTION_FAILED",
            "上游 WebSocket 发送失败；请求未重放。",
        ));
    }
    Ok(reading)
}

pub(super) type Link = Arc<idle::Session>;
type Key = (Uuid, Uuid, Uuid, String, String);
struct HttpClient {
    route: String,
    proxy: String,
    client: reqwest::Client,
    last_used: Instant,
}

#[derive(Default)]
pub(crate) struct Connections {
    clients: Mutex<HashMap<Uuid, HttpClient>>,
    links: idle::Cache,
    catalogs: Mutex<HashMap<Uuid, Instant>>,
}
impl Connections {
    pub(super) async fn client(
        &self,
        account: Uuid,
        provider: &crate::provider::Provider,
        proxy: &crate::app_server_proxy::ResolvedProxy,
    ) -> Result<reqwest::Client> {
        const MAX_CLIENTS: usize = 128;
        let route = crate::operations::runtime::fingerprint(provider);
        let proxy_id = proxy.fingerprint();
        let mut clients = self.clients.lock().await;
        if let Some(entry) = clients.get_mut(&account) {
            if entry.route == route && entry.proxy == proxy_id {
                entry.last_used = Instant::now();
                return Ok(entry.client.clone());
            }
        }
        // No credentials or permission decisions are cached. Headers are
        // attached to individual requests after current route validation.
        let client = proxy
            .client_builder()?
            .pool_idle_timeout(Duration::from_secs(60))
            .pool_max_idle_per_host(4)
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| Error::new("LOCATION_PROXY", "无法创建上游连接。"))?;
        if clients.len() >= MAX_CLIENTS && !clients.contains_key(&account) {
            if let Some(old) = clients
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(id, _)| *id)
            {
                clients.remove(&old);
            }
        }
        clients.insert(
            account,
            HttpClient {
                route,
                proxy: proxy_id,
                client: client.clone(),
                last_used: Instant::now(),
            },
        );
        Ok(client)
    }
    pub(crate) async fn invalidate(&self, account: Uuid) {
        self.clients.lock().await.remove(&account);
        self.links.lock().unwrap().retain(|k, _| k.0 != account);
        self.catalogs.lock().await.remove(&account);
    }
    pub(crate) fn invalidate_owner(&self, owner: Uuid) {
        // Only release cache references. An active transfer owns its own Arc.
        self.links.lock().unwrap().retain(|key, _| key.1 != owner);
    }
    pub(crate) async fn catalog_due(&self, account: Uuid, checked: u64) -> bool {
        if checked > 0 && crate::now_ms().saturating_sub(checked) < 300_000 {
            return false;
        }
        let mut cache = self.catalogs.lock().await;
        if cache
            .get(&account)
            .is_some_and(|t| t.elapsed() < Duration::from_secs(300))
        {
            return false;
        }
        cache.insert(account, Instant::now());
        true
    }
    pub(super) fn remember(
        &self,
        ops: &Operations,
        access: &ClientAccess,
        id: &str,
        binding: &Binding,
        link: Option<&Link>,
    ) -> Result<()> {
        let Some(link) = link else {
            return super::bindings::save(ops, access, id, binding);
        };
        // Serialize publication with owner eviction. Revocation releases the
        // operations lock before evicting, so a late save either fails its
        // owner check or is removed by the pending eviction.
        let mut links = self.links.lock().unwrap();
        super::bindings::save(ops, access, id, binding)?;
        links.retain(|_, (link, at)| !link.closed() && at.elapsed() < idle::TTL);
        if link.closed() {
            return Ok(());
        }
        let key = (
            binding.account,
            access.key_id,
            access.group_id,
            binding.provider.id.clone(),
            id.into(),
        );
        if links.len() >= 4096 && !links.contains_key(&key) {
            if let Some(key) = links
                .iter()
                .min_by_key(|(_, (_, at))| *at)
                .map(|(k, _)| k.clone())
            {
                links.remove(&key);
            }
        }
        links.insert(key, (link.clone(), Instant::now()));
        idle::trim(&mut links, link);
        Ok(())
    }
    fn previous(
        &self,
        account: Uuid,
        access: &ClientAccess,
        provider: &str,
        id: &str,
    ) -> Option<Link> {
        let mut links = self.links.lock().unwrap();
        links.retain(|_, (link, at)| !link.closed() && at.elapsed() < idle::TTL);
        links
            .get_mut(&(
                account,
                access.key_id,
                access.group_id,
                provider.into(),
                id.into(),
            ))
            .map(|(link, at)| {
                *at = Instant::now();
                link.clone()
            })
    }
}
pub(super) struct Transfer {
    pub model_started_at: Option<u64>,
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub chunks: Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>,
    pub link: Option<Link>,
}
pub(crate) fn http_error(e: reqwest::Error) -> Error {
    if e.is_timeout() {
        Error::new("UPSTREAM_TIMEOUT", "上游请求超时。")
    } else {
        Error::new("UPSTREAM_CONNECTION_FAILED", "无法连接上游服务。")
    }
}
pub(crate) fn status_error(status: StatusCode) -> Error {
    Error::new(
        match status.as_u16() {
            401 => "UPSTREAM_AUTH_FAILED",
            403 => "UPSTREAM_PERMISSION_DENIED",
            408 | 504 => "UPSTREAM_TIMEOUT",
            502 | 503 => "UPSTREAM_UNAVAILABLE",
            429 => "UPSTREAM_RATE_LIMITED",
            400..=499 => "UPSTREAM_REQUEST_REJECTED",
            _ => "UPSTREAM_REQUEST_FAILED",
        },
        &format!("上游返回 HTTP {}。", status.as_u16()),
    )
}
// Only trusted response fields are inspected. Never parse human-readable messages.
pub(crate) fn response_error(status: StatusCode, body: &Value) -> Error {
    let event_status = body["status"]
        .as_u64()
        .and_then(|v| u16::try_from(v).ok())
        .and_then(|v| StatusCode::from_u16(v).ok());
    let status = if status.is_success() {
        event_status.unwrap_or(status)
    } else {
        status
    };
    let code = body["error"]["code"]
        .as_str()
        .or_else(|| body["response"]["error"]["code"].as_str())
        .or_else(|| body["code"].as_str());
    if status == StatusCode::TOO_MANY_REQUESTS {
        return status_error(status);
    }
    match code {
        Some("account_deactivated" | "account_disabled" | "account_suspended") => {
            Error::new("UPSTREAM_ACCOUNT_DISABLED", "上游账户已停用。")
        }
        Some("model_not_found" | "model_not_allowed" | "model_access_denied") => {
            Error::new("UPSTREAM_MODEL_DENIED", "该账户无法使用请求的模型。")
        }
        Some("rate_limit_exceeded" | "rate_limit_error") => {
            Error::new("UPSTREAM_RATE_LIMITED", "上游限流。")
        }
        Some("invalid_api_key" | "invalid_token") => {
            Error::new("UPSTREAM_AUTH_FAILED", "上游拒绝凭据。")
        }
        _ if !status.is_success() => status_error(status),
        _ => Error::new("UPSTREAM_REQUEST_FAILED", "上游请求失败。"),
    }
}

pub(crate) fn retry_after(headers: &HeaderMap) -> Option<u64> {
    let raw = headers.get(header::RETRY_AFTER)?.to_str().ok()?.trim();
    if raw.bytes().all(|b| b.is_ascii_digit()) {
        return raw.parse::<u64>().ok().filter(|n| *n > 0);
    }
    let at = chrono::DateTime::parse_from_rfc2822(raw).ok()?.timestamp();
    u64::try_from(at - chrono::Utc::now().timestamp())
        .ok()
        .filter(|n| *n > 0)
}

pub(super) fn headers(source: &HeaderMap) -> HeaderMap {
    let dynamic: Vec<_> = source
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|v| v.trim().to_ascii_lowercase())
        .collect();
    source
        .iter()
        .filter(|(name, _)| {
            let n = name.as_str();
            ![
                "host",
                "authorization",
                "x-openai-actor-authorization",
                "x-api-key",
                "api-key",
                "cookie",
                "set-cookie",
                "connection",
                "keep-alive",
                "proxy-authenticate",
                "proxy-authorization",
                "te",
                "trailer",
                "transfer-encoding",
                "upgrade",
                "content-length",
                "origin",
                "referer",
                "forwarded",
            ]
            .contains(&n)
                && !n.starts_with("sec-")
                && !n.starts_with("x-forwarded-")
                && !n.starts_with("x-codex-relay-")
                && n != "chatgpt-account-id"
                && !dynamic.iter().any(|h| h == n)
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}
fn from_http(response: reqwest::Response, model_started_at: Option<u64>) -> Transfer {
    Transfer {
        model_started_at,
        status: response.status(),
        headers: headers(response.headers()),
        chunks: Box::pin(response.bytes_stream().map(|r| r.map_err(http_error))),
        link: None,
    }
}

// reqwest can retain a reusable Bytes body until response headers arrive.
// A one-shot body keeps the exact Content-Length and releases the frame
// as soon as the network stack has finished sending it.
fn upload(body: Bytes) -> reqwest::Body {
    reqwest::Body::wrap(http_body_util::Full::new(body))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn send(
    config: &Config,
    client: &reqwest::Client,
    handshake_client: impl FnOnce() -> Result<reqwest::Client>,
    method: Method,
    path: &str,
    incoming: &HeaderMap,
    mut body: Payload,
    mut value: Value,
    binding: &Binding,
    previous: Option<&Binding>,
    access: &ClientAccess,
    connections: &Connections,
    before_send: impl Fn() -> Result<()>,
) -> Result<Transfer> {
    before_send()?;
    let mut forwarded = headers(incoming);
    forwarded.insert(header::AUTHORIZATION, config.authorization()?);
    forwarded.insert(header::ACCEPT_ENCODING, "identity".parse().unwrap());
    let ws = config.transport == Transport::WebSocket
        && path == "responses"
        && method == Method::POST
        && value["background"] != true;
    if !ws && value["generate"] == false {
        return Err(super::invalid(
            "此上游传输不支持 WebSocket 预热，请使用正常生成请求。",
        ));
    }
    if ws {
        let prior = value["previous_response_id"].as_str();
        let saved = if let Some(id) = prior {
            connections.previous(binding.account, access, &binding.provider.id, id)
        } else {
            None
        };
        if saved.is_none() && previous.is_some_and(|p| p.websocket) {
            return Err(Error::new(
                "RESPONSE_CHAIN_MISMATCH",
                "上游 WebSocket 会话已断开，请提交完整历史开始新会话。",
            ));
        }
        let (link, monitor) = match saved {
            Some(link) => (link, None),
            None => {
                let (link, monitor) = idle::Session::new();
                (link, Some(monitor))
            }
        };
        let mut socket = link.claim().await;
        before_send()?;
        let reused = socket.is_some();
        if socket.is_none() && (monitor.is_none() || previous.is_some_and(|p| p.websocket)) {
            return Err(Error::new(
                "RESPONSE_CHAIN_MISMATCH",
                "上游 WebSocket 会话已断开，请提交完整历史开始新会话。",
            ));
        }
        if socket.is_none() {
            let key = tokio_tungstenite::tungstenite::handshake::client::generate_key();
            // A rejected Upgrade may race with a peer closing that connection.
            // Never lend it to the subsequent model POST or other pool users.
            let response = handshake_client()?
                .get(config.url("responses")?)
                .version(reqwest::Version::HTTP_11)
                .headers(forwarded.clone())
                .header(header::CONNECTION, "Upgrade")
                .header(header::UPGRADE, "websocket")
                .header("sec-websocket-version", "13")
                .header("sec-websocket-key", &key)
                .timeout(Duration::from_secs(15))
                .send()
                .await
                .map_err(http_error)?;
            if response.status() == StatusCode::SWITCHING_PROTOCOLS {
                let valid = response
                    .headers()
                    .get("sec-websocket-accept")
                    .and_then(|v| v.to_str().ok())
                    == Some(derive_accept_key(key.as_bytes()).as_str())
                    && response
                        .headers()
                        .get(header::UPGRADE)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
                if !valid {
                    return Err(Error::new(
                        "UPSTREAM_INVALID_RESPONSE",
                        "上游 WebSocket 握手无效。",
                    ));
                }
                let io = response.upgrade().await.map_err(http_error)?;
                *socket = Some(Socket::new(
                    WebSocketStream::from_raw_socket(
                        io,
                        Role::Client,
                        Some(
                            WebSocketConfig::default()
                                .read_buffer_size(idle::READ_BUFFER)
                                .max_message_size(None)
                                .max_frame_size(None),
                        ),
                    )
                    .await,
                ));
            } else if ![404, 405, 426, 501].contains(&response.status().as_u16()) {
                return Ok(from_http(response, None));
            }
        }
        if socket.is_some() {
            body.materialize(&mut value).await?;
            // Borrow the input and tools. Only the WebSocket envelope differs.
            let mut fields = value
                .as_object()
                .ok_or_else(|| super::invalid("请求必须是 JSON 对象。"))?
                .iter()
                .map(|(key, value)| (key.as_str(), value))
                .collect::<std::collections::BTreeMap<_, _>>();
            fields.remove("stream");
            fields.remove("background");
            let kind = Value::String("response.create".into());
            fields.insert("type", &kind);
            before_send()?;
            let frame = serde_json::to_string(&fields)?;
            drop(fields);
            drop(value);
            let model_started_at = Some(crate::now_ms());
            link.charge(frame.len());
            let reading = submit(socket, frame, reused).await?;
            if let Some(rx) = monitor {
                link.monitor(&connections.links, rx);
            }
            let stream =
                futures_util::stream::unfold(Some(reading), |slot: Option<Reading>| async move {
                    let mut slot = slot?;
                    loop {
                        let socket = slot.socket.as_mut()?;
                        match socket.stream.next().await {
                            Some(Ok(message @ (Message::Text(_) | Message::Binary(_)))) => {
                                match super::wire::websocket_event(
                                    &message.into_data(),
                                    &mut socket.turns,
                                ) {
                                    Ok(None) => continue,
                                    Ok(Some((data, terminal))) => {
                                        slot.completed = terminal;
                                        return Some((Ok(data), (!terminal).then_some(slot)));
                                    }
                                    Err(error) => return Some((Err(error), None)),
                                }
                            }
                            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                            _ => {
                                *slot.socket = None;
                                return Some((
                                    Err(Error::new(
                                        "UPSTREAM_CONNECTION_FAILED",
                                        "上游 WebSocket 提前断开；请求未重放。",
                                    )),
                                    None,
                                ));
                            }
                        }
                    }
                });
            let mut response_headers = HeaderMap::new();
            response_headers.insert(header::CONTENT_TYPE, "text/event-stream".parse().unwrap());
            return Ok(Transfer {
                model_started_at,
                status: StatusCode::OK,
                headers: response_headers,
                chunks: Box::pin(stream),
                link: Some(link),
            });
        }
        if value["generate"] == false {
            return Err(super::invalid(
                "上游不支持 WebSocket 预热；未发送生成请求。",
            ));
        }
    }
    // Defer encoding until after the transport is known, including Upgrade fallback.
    let body = body.encode(&value)?;
    // Large base64 inputs must not stay live while the provider generates a
    // non-streaming response and we wait for the first response headers.
    drop(value);
    before_send()?;
    let request = client
        .request(method, config.url(path)?)
        .headers(forwarded)
        .timeout(Duration::from_secs(1800))
        .body(upload(body));
    let model_started_at = Some(crate::now_ms());
    let response = request.send().await.map_err(http_error)?;
    let mut transfer = from_http(response, model_started_at);
    if transfer.status.is_success() && (path == "responses" || path.starts_with("responses/")) {
        super::wire::normalize_response(&mut transfer).await?;
    }
    Ok(transfer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        extract::ws::{Message as AxumMessage, WebSocketUpgrade},
        routing::get,
    };
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn http_upload_releases_bytes_before_response_headers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let bytes: Arc<[u8]> = vec![b'x'; 1024 * 1024].into();
        let owner = Arc::downgrade(&bytes);
        let app = Router::new().route(
            "/",
            axum::routing::post(move |headers: HeaderMap, body: Bytes| {
                let owner = owner.clone();
                async move {
                    assert_eq!(body.len(), 1024 * 1024);
                    assert!(body.iter().all(|b| *b == b'x'));
                    assert_eq!(headers[header::CONTENT_LENGTH], "1048576");
                    assert!(!headers.contains_key(header::TRANSFER_ENCODING));
                    // No response headers have been produced yet.
                    tokio::time::timeout(Duration::from_secs(2), async {
                        while owner.upgrade().is_some() {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    })
                    .await
                    .expect("client still retains the upload buffer");
                    "released"
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let request = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(url)
            .body(upload(Bytes::from_owner(bytes)))
            .timeout(Duration::from_secs(5));
        assert!(request.try_clone().is_none());
        let response = request.send().await.unwrap();
        assert_eq!(response.text().await.unwrap(), "released");
        server.abort();
    }

    #[tokio::test]
    async fn http_pool_reuses_only_the_current_account_route_and_proxy() {
        use crate::app_server_proxy::{ProxyConfig, ProxyMode, ResolvedProxy};
        use axum::extract::ConnectInfo;
        use std::net::SocketAddr;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/",
            get(|ConnectInfo(addr): ConnectInfo<SocketAddr>| async move { addr.to_string() }),
        );
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let mut provider = super::super::Input {
            base_url: url.clone(),
            api_key: Some("fixture".into()),
            transport: Transport::Http,
        }
        .validate(None)
        .unwrap()
        .provider();
        let proxy = ProxyConfig {
            mode: ProxyMode::Direct,
            url: String::new(),
        }
        .resolved()
        .await
        .unwrap();
        let connections = Connections::default();
        let account = Uuid::new_v4();
        async fn peer(client: reqwest::Client, url: &str) -> String {
            client.get(url).send().await.unwrap().text().await.unwrap()
        }
        let first = peer(
            connections
                .client(account, &provider, &proxy)
                .await
                .unwrap(),
            &url,
        )
        .await;
        assert_eq!(
            first,
            peer(
                connections
                    .client(account, &provider, &proxy)
                    .await
                    .unwrap(),
                &url
            )
            .await
        );
        assert_ne!(
            first,
            peer(
                connections
                    .client(Uuid::new_v4(), &provider, &proxy)
                    .await
                    .unwrap(),
                &url
            )
            .await
        );
        provider.id.push_str("-changed");
        let rotated = peer(
            connections
                .client(account, &provider, &proxy)
                .await
                .unwrap(),
            &url,
        )
        .await;
        assert_ne!(first, rotated);
        let other = ResolvedProxy::default();
        let switched = peer(
            connections
                .client(account, &provider, &other)
                .await
                .unwrap(),
            &url,
        )
        .await;
        assert_ne!(rotated, switched);
        connections.invalidate(account).await;
        assert_ne!(
            switched,
            peer(
                connections
                    .client(account, &provider, &other)
                    .await
                    .unwrap(),
                &url
            )
            .await
        );
        server.abort();
    }

    #[tokio::test]
    async fn idle_socket_trailers_are_drained_before_the_next_submission() {
        let (client, peer) = tokio::io::duplex(1024);
        let mut server = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
        let client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let link = Arc::new(Mutex::new(Some(Socket::new(client))));
        server
            .send(Message::Text(r#"{"type":"error"}"#.into()))
            .await
            .unwrap();
        let mut reading = submit(link.lock_owned().await, "next".into(), true)
            .await
            .unwrap();
        assert_eq!(
            server.next().await.unwrap().unwrap().into_text().unwrap(),
            "next"
        );
        server
            .send(Message::Text("new response".into()))
            .await
            .unwrap();
        let next = reading
            .socket
            .as_mut()
            .unwrap()
            .stream
            .next()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next.into_text().unwrap(), "new response");
    }

    #[tokio::test]
    async fn cancelled_websocket_submission_discards_the_connection_with_unknown_outcome() {
        let (client, _peer) = tokio::io::duplex(64);
        let socket = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let link = Arc::new(Mutex::new(Some(Socket::new(socket))));
        let submitting = submit(link.clone().lock_owned().await, "x".repeat(1024), false);
        assert!(
            submitting.now_or_never().is_none(),
            "the peer must apply backpressure"
        );
        assert!(
            link.lock().await.is_none(),
            "a dropped send must discard the socket before another request can reuse it"
        );
    }

    #[tokio::test]
    async fn waiting_websocket_submission_rechecks_current_key_group_and_account_permissions() {
        use crate::operations::{
            ApiKeyCreate, ApiKeyUpdate, DEFAULT_GROUP, GroupInput, Operations,
        };
        for (change, code) in [
            ("revoke", "INVALID_API_KEY"),
            ("pause_group", "API_KEY_GROUP_DISABLED"),
            ("disable_account", "ROUTE_CHANGED"),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let ops = Operations::open(directory.path()).unwrap();
            let config = super::super::Input {
                base_url: "http://127.0.0.1:1/v1".into(),
                api_key: Some("synthetic".into()),
                transport: Transport::WebSocket,
            }
            .validate(None)
            .unwrap();
            let account = Uuid::new_v4();
            let revision = || ops.snapshot()["revision"].as_u64().unwrap();
            ops.register_accounts(&[(account, "fixture".into())])
                .unwrap();
            ops.set_inference_route(account, revision(), Some(config.provider()))
                .unwrap();
            let key = ops
                .create_api_key(
                    serde_json::from_value::<ApiKeyCreate>(
                        json!({"name":"caller","groupIds":[DEFAULT_GROUP]}),
                    )
                    .unwrap(),
                )
                .unwrap();
            let access = ops.authenticate_api_key(&key.secret).unwrap();
            let binding = Binding {
                pending_request: None,
                native_tools: false,
                search_options: None,
                account,
                model: "test".into(),
                provider: config.provider(),
                websocket: true,
            };
            let connections = Connections::default();
            let (link, _monitor) = idle::Session::new();
            connections
                .remember(&ops, &access, "prior", &binding, Some(&link))
                .unwrap();
            let held = link.socket.lock().await;
            let value = json!({"model":"test","previous_response_id":"prior","input":"x"});
            let headers = HeaderMap::new();
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let pending = send(
                &config,
                &client,
                || Ok(client.clone()),
                Method::POST,
                "responses",
                &headers,
                Payload::Json(0),
                value,
                &binding,
                Some(&binding),
                &access,
                &connections,
                || ops.check_inference_route(account, &access, &binding.provider, "test"),
            );
            tokio::pin!(pending);
            assert!(futures_util::poll!(&mut pending).is_pending());
            match change {
                "revoke" => {
                    ops.update_api_key(
                        key.key.id,
                        ApiKeyUpdate {
                            revision: 1,
                            state: Some("revoked".into()),
                            ..Default::default()
                        },
                    )
                    .unwrap();
                    connections.invalidate_owner(key.key.id);
                    // The socket can still have an active holder. Neither its
                    // old ID nor a late terminal may re-register the socket.
                    assert!(connections.links.lock().unwrap().is_empty());
                    assert_eq!(
                        connections
                            .remember(&ops, &access, "late", &binding, Some(&link))
                            .unwrap_err()
                            .code,
                        "INVALID_API_KEY"
                    );
                    assert!(connections.links.lock().unwrap().is_empty());
                    ops.with_response_db(|db| {
                        let count: i64 = db
                            .query_row("SELECT count(*) FROM response_affinities", [], |row| {
                                row.get(0)
                            })
                            .unwrap();
                        assert_eq!(count, 0);
                        Ok(())
                    })
                    .unwrap();
                }
                "pause_group" => {
                    ops.save_group(
                        Some(DEFAULT_GROUP),
                        GroupInput {
                            models: None,
                            denied_models: None,
                            revision: revision(),
                            name: "默认分组".into(),
                            enabled: false,
                        },
                    )
                    .unwrap();
                }
                _ => {
                    ops.set_account_activation(account, revision(), false, None)
                        .unwrap();
                }
            }
            drop(held);
            assert!(
                matches!(pending.await, Err(error) if error.code == code),
                "change={change}"
            );
        }
    }

    #[tokio::test]
    async fn https_and_websocket_use_the_same_connect_proxy_and_verify_tls() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let cert = rcgen::generate_simple_self_signed(vec!["upstream.invalid".into()]).unwrap();
        let tls = axum_server::tls_rustls::RustlsConfig::from_pem(
            cert.cert.pem().into_bytes(),
            cert.signing_key.serialize_pem().into_bytes(),
        )
        .await
        .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let app=Router::new().route("/v1/responses",get(|ws:WebSocketUpgrade|async {ws.on_upgrade(|mut socket|async move {
            assert!(matches!(socket.recv().await,Some(Ok(AxumMessage::Text(_)))));
            socket.send(AxumMessage::Text(json!({"type":"response.completed","response":{"id":"tls_response","status":"completed","output":[]}}).to_string().into())).await.unwrap();
        })}).post(||async {Json(json!({"id":"http_response","output":[]}))}));
        let server = tokio::spawn(async move {
            axum_server::from_tcp_rustls(listener, tls)
                .unwrap()
                .serve(app.into_make_service())
                .await
                .unwrap();
        });
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
        let tunnels = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = tunnels.clone();
        let proxy_task = tokio::spawn(async move {
            loop {
                let (mut client, _) = proxy.accept().await.unwrap();
                let counter = counter.clone();
                tokio::spawn(async move {
                    let mut header = vec![];
                    loop {
                        let b = client.read_u8().await.unwrap();
                        header.push(b);
                        if header.ends_with(b"\r\n\r\n") {
                            break;
                        }
                        assert!(header.len() < 16384);
                    }
                    assert!(
                        String::from_utf8_lossy(&header)
                            .starts_with(&format!("CONNECT upstream.invalid:{} ", address.port()))
                    );
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let mut upstream = tokio::net::TcpStream::connect(address).await.unwrap();
                    client
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .await
                        .unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                });
            }
        });
        let trusted = reqwest::Certificate::from_pem(cert.cert.pem().as_bytes()).unwrap();
        let proxy = crate::app_server_proxy::ResolvedProxy::default();
        let client = proxy
            .client_builder()
            .unwrap()
            .proxy(reqwest::Proxy::https(&proxy_url).unwrap())
            .add_root_certificate(trusted)
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let access = ClientAccess {
            alternatives: vec![],
            group_models: vec![],
            denied_models: vec![],
            fast_mode: false,
            key_id: Uuid::new_v4(),
            group_id: Uuid::nil(),
            models: vec![],
        };
        let connections = Connections::default();
        for mode in [Transport::Http, Transport::WebSocket] {
            let config = super::super::Input {
                base_url: format!("https://upstream.invalid:{}/v1", address.port()),
                api_key: Some("private".into()),
                transport: mode,
            }
            .validate(None)
            .unwrap();
            let binding = Binding {
                pending_request: None,
                native_tools: false,
                search_options: None,
                account: Uuid::new_v4(),
                model: "test".into(),
                provider: config.provider(),
                websocket: false,
            };
            let value = json!({"model":"test","input":"x"});
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
            let mut result = send(
                &config,
                &client,
                || Ok(client.clone()),
                Method::POST,
                "responses",
                &headers,
                Payload::Json(0),
                value,
                &binding,
                None,
                &access,
                &connections,
                || Ok(()),
            )
            .await
            .unwrap();
            assert_eq!(result.status, StatusCode::OK);
            let mut bytes = vec![];
            while let Some(chunk) = result.chunks.next().await {
                bytes.extend_from_slice(&chunk.unwrap());
            }
            assert!(
                String::from_utf8_lossy(&bytes).contains(if mode == Transport::Http {
                    "http_response"
                } else {
                    "tls_response"
                })
            );
        }
        assert!(tunnels.load(std::sync::atomic::Ordering::SeqCst) >= 1);
        let untrusted = proxy
            .client_builder()
            .unwrap()
            .proxy(reqwest::Proxy::https(&proxy_url).unwrap())
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        assert!(
            untrusted
                .post(format!(
                    "https://upstream.invalid:{}/v1/responses",
                    address.port()
                ))
                .send()
                .await
                .is_err()
        );
        server.abort();
        proxy_task.abort();
    }
}

#[cfg(test)]
mod scheduling_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_structured_status_or_error_fields_classify_limits_and_permissions() {
        for (status, value, expected) in [
            (
                200,
                json!({"type":"error","status":429}),
                "UPSTREAM_RATE_LIMITED",
            ),
            (
                200,
                json!({"response":{"error":{"code":"rate_limit_exceeded"}}}),
                "UPSTREAM_RATE_LIMITED",
            ),
            (
                403,
                json!({"error":{"message":"account_deactivated"}}),
                "UPSTREAM_PERMISSION_DENIED",
            ),
            (
                403,
                json!({"error":{"code":"account_deactivated"}}),
                "UPSTREAM_ACCOUNT_DISABLED",
            ),
            (
                404,
                json!({"error":{"code":"model_not_found"}}),
                "UPSTREAM_MODEL_DENIED",
            ),
            (502, Value::Null, "UPSTREAM_UNAVAILABLE"),
            (503, Value::Null, "UPSTREAM_UNAVAILABLE"),
        ] {
            assert_eq!(
                response_error(StatusCode::from_u16(status).unwrap(), &value).code,
                expected
            );
        }
        let mut headers = HeaderMap::new();
        for raw in ["0", "-4", "1.5", "soon", "Tue, 01 Jan 2019 00:00:00 GMT"] {
            headers.insert(header::RETRY_AFTER, raw.parse().unwrap());
            assert_eq!(retry_after(&headers), None);
        }
        let date = (chrono::Utc::now() + chrono::Duration::seconds(90)).to_rfc2822();
        headers.insert(header::RETRY_AFTER, date.parse().unwrap());
        assert!((88..=90).contains(&retry_after(&headers).unwrap()));
    }
}
