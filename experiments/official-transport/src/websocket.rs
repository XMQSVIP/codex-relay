//! A logical Responses turn owns its checked-out connection. HTTP fallback is possible only
//! while opening an unsupported upgrade, before any response.create is written.
use super::*;
use crate::app_server_proxy::ResolvedProxy;
use codex_client::{HttpClientFactory, OutboundProxyPolicy, OutboundProxyRoute};
use codex_websocket_client::{WebSocketConnection, WebSocketConnector};
use codex_ws::tungstenite::{Error as WsError, client::IntoClientRequest};
use futures_util::FutureExt;
use pool::Cursor;

pub(super) use crate::profiles::transport::Mode;

fn failed() -> Error {
    Error::new(
        "UPSTREAM_CONNECTION_FAILED",
        "上游 WebSocket 连接失败，请求未重放。",
    )
}

pub(super) fn route(proxy: &ResolvedProxy) -> OutboundProxyRoute {
    match proxy.official_proxy() {
        None => OutboundProxyRoute::Direct,
        Some(url) => OutboundProxyRoute::Proxy {
            url: url.to_owned(),
            no_proxy: None,
        },
    }
}
pub(super) async fn connect(
    api: &codex_api::Provider,
    proxy: &ResolvedProxy,
    mode: Mode,
    turn: &mut identity::Turn,
) -> Result<Option<WebSocketConnection>> {
    let url = api
        .websocket_url_for_path(codex_api::RESPONSES_PATH)
        .map_err(|_| failed())?;
    let mut req = url.as_str().into_client_request().map_err(|_| failed())?;
    req.headers_mut().extend(api.headers.clone());
    req.headers_mut().insert(
        "openai-beta",
        HeaderValue::from_static("responses_websockets=2026-02-06"),
    );
    let factory = HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault);
    let connector = WebSocketConnector::new(&factory)
        .map_err(|_| Error::new("PROVIDER_CONFIG", "无法初始化官方 WebSocket TLS 配置。"))?;
    let mut config = codex_api::websocket_config();
    config.max_message_size = Some(codex_api::MAX_RESPONSE_MESSAGE_BYTES);
    let dial =
        connector.connect_with_route(req, config, std::future::ready(Ok(route(proxy))), false);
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
            Ok(Some(socket))
        }
        Err(WsError::Http(response)) => {
            let status = response.status();
            if mode == Mode::Auto && matches!(status.as_u16(), 404 | 405 | 426 | 501) {
                return Ok(None);
            }
            let mut error = crate::upstream::status_error(status);
            error.retry_after = crate::upstream::retry_after(response.headers());
            Err(error)
        }
        Err(_) => Err(failed()),
    }
}

pub(super) fn idle(socket: &mut WebSocketConnection) -> bool {
    socket.next().now_or_never().is_none()
}

pub(super) fn resume(
    cached: Option<(WebSocketConnection, Cursor)>,
    history: &[Value],
) -> Result<Option<(WebSocketConnection, Cursor)>> {
    if let Some((mut socket, cursor)) = cached {
        // Discard any closed, errored or unexpectedly chatty idle connection before submission.
        if cursor.matches(history)? && wire::has_input(&history[cursor.end..]) && idle(&mut socket)
        {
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
