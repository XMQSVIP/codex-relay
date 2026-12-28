//! A logical Responses turn owns its checked-out connection. HTTP fallback is possible only
//! while opening an unsupported upgrade, before any response.create is written.
use super::*;
use crate::app_server_proxy::ResolvedProxy;
use codex_ws::tungstenite::{Error as WsError, client::IntoClientRequest};
use dial::WebSocketConnection;
use futures_util::FutureExt;
use pool::Cursor;

pub(super) use crate::profiles::transport::Mode;

// The idle limit belongs to the pool. The upstream connection lifetime must
// survive checkout, active generation and returning a new cursor to the pool.
pub(super) const LIFETIME: Duration = Duration::from_secs(60 * 60);
pub(super) struct Connection {
    pub(super) raw: WebSocketConnection,
    opened: tokio::time::Instant,
}
impl Connection {
    pub(super) fn new(raw: WebSocketConnection) -> Self {
        Self {
            raw,
            opened: tokio::time::Instant::now(),
        }
    }
    pub(super) fn expired(&self) -> bool {
        self.opened.elapsed() >= LIFETIME
    }
    pub(super) fn discarded(&self, reason: &'static str) {
        if crate::service_log::debug_enabled() {
            crate::service_log::debug(format_args!(
                "{}",
                serde_json::json!({
                    "event":"official_ws_discarded", "reason":reason, "ageSeconds":self.opened.elapsed().as_secs()
                })
            ));
        }
    }
    pub(super) fn check_submission(&self) -> Result<()> {
        if self.expired() {
            self.discarded("lifetime");
            return Err(Error::new(
                "UPSTREAM_WS_EXPIRED",
                "上游 WebSocket 已到使用时限，本次输入未提交。请携带完整历史重新请求。",
            ));
        }
        Ok(())
    }
}

fn failed() -> Error {
    Error::new(
        "UPSTREAM_CONNECTION_FAILED",
        "上游 WebSocket 连接失败，请求未重放。",
    )
}

pub(super) async fn connect(
    api: &codex_api::Provider,
    proxy: &ResolvedProxy,
    mode: Mode,
    turn: &mut identity::Turn,
    compact: bool,
) -> Result<Option<Connection>> {
    let url = api
        .websocket_url_for_path(codex_api::RESPONSES_PATH)
        .map_err(|_| failed())?;
    let mut req = url.as_str().into_client_request().map_err(|_| failed())?;
    req.headers_mut().extend(api.headers.clone());
    req.headers_mut().insert(
        "openai-beta",
        HeaderValue::from_static("responses_websockets=2026-02-06"),
    );
    if compact {
        req.headers_mut().insert(
            "x-codex-beta-features",
            HeaderValue::from_static("remote_compaction_v2"),
        );
    }
    let dial = dial::connect(req, proxy, codex_api::MAX_RESPONSE_MESSAGE_BYTES);
    match tokio::time::timeout(Duration::from_secs(20), dial)
        .await
        .map_err(|_| timeout())?
    {
        Ok((socket, response)) => {
            if let Some(state) = response
                .headers()
                .get(identity::TURN_STATE)
                .and_then(|v| v.to_str().ok())
            {
                turn.remember_state(state);
            }
            Ok(Some(Connection::new(socket)))
        }
        Err(WsError::Http(response)) => {
            let status = response.status();
            if mode == Mode::Auto && matches!(status.as_u16(), 404 | 405 | 426 | 501) {
                return Ok(None);
            }
            Err(crate::upstream::http_failure(
                status,
                response.body().as_deref(),
                Some(response.headers()),
                codex_http_client::RetryAfter::from_headers(response.headers()),
            ))
        }
        Err(_) => Err(failed()),
    }
}

pub(super) fn idle(socket: &mut Connection) -> bool {
    if socket.expired() {
        socket.discarded("lifetime");
    } else if socket.raw.next().now_or_never().is_some() {
        socket.discarded("not_idle");
    } else {
        return true;
    }
    false
}

pub(super) fn resume(
    cached: Option<(Connection, Cursor)>,
    history: &[Value],
) -> Result<Option<(Connection, Cursor)>> {
    if let Some((mut socket, cursor)) = cached {
        // Discard any closed, errored or unexpectedly chatty idle connection before submission.
        if !cursor.matches(history)? || !wire::has_input(&history[cursor.end..]) {
            socket.discarded("history_mismatch");
        } else if idle(&mut socket) {
            return Ok(Some((socket, cursor)));
        }
    }
    Ok(None)
}

pub(super) fn metadata_state(event: &Value) -> Option<&str> {
    if event["type"] != "response.metadata" {
        return None;
    }
    let (_, value) = event["headers"]
        .as_object()?
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(identity::TURN_STATE))?;
    value.as_str().or_else(|| value.get(0)?.as_str())
}
