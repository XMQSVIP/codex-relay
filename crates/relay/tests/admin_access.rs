use axum::{
    Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, StatusCode},
};
use codex_relay::{
    admin::{AdminState, router},
    network::{AccessPolicy, client_router},
    operations::{ApiKeyCreate, DEFAULT_GROUP},
};
use serde_json::{Value, json};
use std::net::SocketAddr;
use tower::ServiceExt;

#[path = "admin_access/network_access.rs"]
mod network_access;
#[path = "admin_access/sessions.rs"]
mod sessions;
#[path = "admin_access/user_agent.rs"]
mod user_agent;

async fn call(
    app: &Router,
    method: &str,
    path: &str,
    body: Value,
    cookie: Option<&str>,
    host: &str,
    remote: bool,
) -> (StatusCode, Value, Option<String>) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", host)
        .header("content-type", "application/json");
    if let Some(cookie) = cookie {
        request = request.header("cookie", cookie);
    }
    if remote {
        request = request.extension(ConnectInfo(
            "203.0.113.4:45678".parse::<SocketAddr>().unwrap(),
        ));
    }
    let response = app
        .clone()
        .oneshot(
            request
                .body(if body.is_null() {
                    Body::empty()
                } else {
                    Body::from(body.to_string())
                })
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let cookie = response
        .headers()
        .get("set-cookie")
        .map(|v| v.to_str().unwrap().to_owned());
    let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        cookie,
    )
}
const LOCAL: &str = "127.0.0.1:4317";
const PUBLIC: &str = "bridge.example.com:4317";
