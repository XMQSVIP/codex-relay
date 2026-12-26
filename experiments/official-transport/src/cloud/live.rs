//! Media travels over WebRTC. Signalling and control remain pinned to the creator.
use super::*;
use axum::extract::{
    Path, Query,
    ws::{Message as Down, WebSocket, WebSocketUpgrade},
};
use codex_client::{HttpClientFactory, OutboundProxyPolicy};
use codex_websocket_client::{WebSocketConnection, WebSocketConnector};
use codex_ws::tungstenite::{Message as Up, client::IntoClientRequest};
use futures_util::SinkExt;

fn public_api() -> String {
    #[cfg(not(test))]
    {
        "https://api.openai.com/v1".into()
    }
    #[cfg(test)]
    {
        tests::base_url()
    }
}
pub(super) fn select(v: &mut Value) -> Result<Selection> {
    if !allowed(v, &["sdp", "model", "session"])
        || !string(v, "sdp")?.trim_start().starts_with("v=0")
        || !(v["session"].is_object() || v["session"].is_null())
    {
        return Err(bad());
    }
    let mut model = None;
    for field in [v.get("model"), v["session"].get("model")]
        .into_iter()
        .flatten()
    {
        let name = field.as_str().ok_or_else(bad)?;
        let name = if name == "gpt-realtime" || name.starts_with("gpt-realtime-") {
            "gpt-live-1-codex"
        } else {
            name
        };
        if model.is_some_and(|m| m != name) {
            return Err(bad());
        }
        model = Some(name);
    }
    let model = model.unwrap_or("gpt-live-1-codex").to_string();
    if !crate::provider::valid_model_id(&model) {
        return Err(bad());
    }
    v.as_object_mut().unwrap().remove("model");
    if let Some(session) = v["session"].as_object_mut() {
        session.remove("id");
    }
    v["session"]["model"] = json!(model);
    Ok(Selection {
        kind: Kind::Live,
        model: Some(model),
        owner: None,
    })
}
fn call_id(location: &str) -> Result<&str> {
    location
        .split('?')
        .next()
        .unwrap_or_default()
        .rsplit('/')
        .find(|s| s.starts_with("rtc_") && valid(s))
        .ok_or_else(protocol_error)
}
pub(super) async fn process(
    conn: &Connection<'_>,
    p: &str,
    v: Value,
    query: &str,
) -> Result<Response> {
    if let Some(id) = hangup_id(p) {
        if !allowed(&v, &[]) {
            return Err(bad());
        }
        let response = conn
            .client
            .post(format!("{}/realtime/calls/{id}/hangup", public_api()))
            .headers(conn.headers.clone())
            .send()
            .await
            .map_err(crate::upstream::http_error)?;
        if response.status().is_success() || response.status() == StatusCode::NOT_FOUND {
            conn.store.remove_call(id, conn.job);
        }
        return Ok(checked(Ok(response))?.status().into_response());
    }
    let response = conn
        .post(&format!("/codex/realtime/calls{query}"), &v)
        .await?;
    let location = response
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(protocol_error)?;
    let id = call_id(location)?.to_owned();
    let status = response.status();
    let sdp = crate::codex_http::read_limited(response, 1024 * 1024).await?;
    if !sdp.starts_with(b"v=0") {
        return Err(protocol_error());
    }
    conn.store.add(Kind::Live, &id, conn.job)?;
    Ok((
        status,
        [
            (header::LOCATION, format!("/v1/realtime/calls/{id}")),
            (header::CONTENT_TYPE, "application/sdp".into()),
        ],
        sdp,
    )
        .into_response())
}
#[derive(serde::Deserialize)]
pub(super) struct Params {
    call_id: String,
}
pub(super) async fn query(
    State(state): State<Arc<AdminState>>,
    Extension(access): Extension<ClientAccess>,
    Query(q): Query<Params>,
    ws: WebSocketUpgrade,
) -> Response {
    connect(state, access, q.call_id, ws, "realtime")
        .await
        .unwrap_or_else(crate::client_api::client_error)
}
pub(super) async fn sideband(
    State(state): State<Arc<AdminState>>,
    Extension(access): Extension<ClientAccess>,
    Path(id): Path<String>,
    uri: axum::http::Uri,
    ws: WebSocketUpgrade,
) -> Response {
    let style = if path(uri.path()).starts_with("/live/") {
        "live"
    } else {
        "calls"
    };
    connect(state, access, id, ws, style)
        .await
        .unwrap_or_else(crate::client_api::client_error)
}
async fn connect(
    state: Arc<AdminState>,
    access: ClientAccess,
    id: String,
    ws: WebSocketUpgrade,
    style: &str,
) -> Result<Response> {
    let owner = state
        .profiles
        .official_pool
        .resources
        .get(Kind::Live, &id, access.key_id)?;
    let permit = owner
        .side
        .clone()
        .try_acquire_owned()
        .map_err(|_| Error::new("CONCURRENCY_LIMIT", "此通话已有控制连接。"))?;
    let provider = state
        .operations
        .configured_provider(owner.account)
        .ok_or_else(unavailable)?;
    let job = RequestJob {
        request_id: Uuid::new_v4(),
        model: owner.model.clone(),
        account: owner.account,
        provider,
        access,
    };
    if !owner.matches(&job) {
        return Err(unavailable());
    }
    let settings = settings_for(&state.profiles, &job)
        .await?
        .ok_or_else(denied)?;
    let cancel = state.shutdown.child_token();
    let registration = state
        .profiles
        .register_inference(job.account, cancel.clone())?;
    let work = async {
        state.operations.check_inference_route(
            job.account,
            &job.access,
            &job.provider,
            &job.model,
        )?;
        let (_, api) = standalone::prepare(&state.profiles, &job, &settings, &cancel).await?;
        let proxy = state.profiles.account_proxy(job.account).resolved().await?;
        let origin = public_api().replacen("http", "ws", 1);
        let url = match style {
            "live" => format!("{origin}/live/{id}"),
            "calls" => format!("{origin}/realtime/calls/{id}"),
            _ => format!("{origin}/realtime?intent=quicksilver&call_id={id}"),
        };
        let mut req = url.into_client_request().map_err(|_| protocol_error())?;
        req.headers_mut().extend(api.headers);
        let factory = HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault);
        let connector = WebSocketConnector::new(&factory).map_err(|_| protocol_error())?;
        let mut config = codex_api::websocket_config();
        config.max_message_size = Some(1024 * 1024);
        let (socket, _) = connector
            .connect_with_route(
                req,
                config,
                std::future::ready(Ok(websocket::route(&proxy))),
                false,
            )
            .await
            .map_err(|_| Error::new("UPSTREAM_CONNECTION_FAILED", "语音控制连接失败。"))?;
        Ok::<_, Error>(socket)
    };
    let upstream = tokio::select! {biased;
        _=cancel.cancelled()=>return Err(cancelled()),
        _=owner.call.cancelled()=>return Err(unavailable()),
        result=tokio::time::timeout(Duration::from_secs(20),work)=>result.map_err(|_|timeout())??,
    };
    Ok(ws.max_message_size(1024*1024).on_upgrade(move|socket|async move {
        let _guards=(registration,permit);
        let relay=bridge(socket,upstream,&job.model);tokio::pin!(relay);
        let mut checks=tokio::time::interval(Duration::from_secs(1));
        loop{tokio::select!{biased;
            _=cancel.cancelled()=>break,
            _=owner.call.cancelled()=>break,
            _=checks.tick()=>{
                let settings=state.profiles.transport.settings.borrow();
                if !settings.enabled||!settings.account_ids.contains(&job.account)||owner.expires<=Instant::now()||state.operations.check_retained_inference_route(job.account,job.access.key_id,&job.provider,&job.model).is_err(){break;}
            }
            _=&mut relay=>break,
        }}
    }))
}
async fn bridge(mut downstream: WebSocket, mut upstream: WebSocketConnection, model: &str) {
    loop {
        tokio::select! {
            down=downstream.recv()=>{
                let frame=match down{
                    Some(Ok(Down::Text(text)))=>{
                        let Ok(v)=serde_json::from_str::<Value>(&text) else{break};
                        if [v.get("model"),v["session"].get("model"),v["response"].get("model")].into_iter().flatten().any(|m|m!=model){break;}
                        Up::Text(text.to_string().into())
                    },
                    Some(Ok(Down::Ping(_)|Down::Pong(_)))=>continue,
                    _=>break,
                };
                if !matches!(tokio::time::timeout(Duration::from_secs(10),upstream.send(frame)).await,Ok(Ok(()))){break;}
            }
            up=upstream.next()=>{
                let frame=match up {
                    Some(Ok(Up::Text(text)))=>Down::Text(text.to_string().into()),
                    Some(Ok(Up::Binary(b)))=>Down::Binary(b),
                    Some(Ok(Up::Ping(_)|Up::Pong(_)))=>continue,
                    _=>break,
                };
                if !matches!(tokio::time::timeout(Duration::from_secs(10),downstream.send(frame)).await,Ok(Ok(()))){break;}
            }
        }
    }
}
