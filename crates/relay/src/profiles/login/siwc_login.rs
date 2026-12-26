//! Browser callbacks terminate only on a fresh IPv4 loopback listener.
use super::*;
use crate::profiles::siwc::{Authorization, Callback};
use axum::{
    Router,
    extract::Query,
    http::{HeaderMap, StatusCode},
    routing::get,
};
use std::sync::Arc;

pub(super) async fn start(profiles: &Profiles, id: Uuid) -> Result<Value> {
    let _start = profiles.logins.starts.lock().await;
    profiles.check_login_start(id, "siwc").await?;
    profiles.stop(id).await?;
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let host = listener.local_addr()?.to_string();
    let path = profiles.siwc_path(id);
    let flow = Authorization::new(
        &path,
        profiles.siwc_host().await?,
        format!("http://{host}/auth/callback"),
    )
    .await?;
    let now = crate::now_ms();
    let login = Uuid::new_v4().to_string();
    let view = json!({"type":"siwc","loginId":login,"authUrl":flow.url(),"manualCallbackAvailable":false,"status":"waiting","startedAt":now,"expiresAt":now+TTL_MS,"error":null});
    let cancel = CancellationToken::new();
    let sessions = profiles.logins.sessions.clone();
    {
        let mut all = sessions.lock().unwrap();
        session::prune(&mut all);
        all.insert(
            id,
            Session {
                backend: None,
                rpc: None,
                view: view.clone(),
                callback: None,
                cancel: cancel.clone(),
                submitted: false,
            },
        );
    }
    let privacy = profiles.siwc.admin.clone();
    let proxy = profiles.account_proxy(id);
    let metadata = profiles.metadata_store();
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let expected = Arc::new((host, flow.state.clone()));
    let router = Router::new()
        .route(
            "/auth/callback",
            get(
                move |headers: HeaderMap, Query(callback): Query<Callback>| async move {
                    if headers.get("host").and_then(|h| h.to_str().ok())
                        != Some(expected.0.as_str())
                        || callback.state != expected.1
                        || tx.try_send(callback).is_err()
                    {
                        return (StatusCode::BAD_REQUEST, "Invalid or expired callback.");
                    }
                    (
                        StatusCode::OK,
                        "Authorization received. Return to Codex Relay to check the result.",
                    )
                },
            ),
        )
        .layer(tower_http::set_header::SetResponseHeaderLayer::overriding(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-store"),
        ));
    tokio::spawn(async move {
        let shutdown = cancel.clone();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await;
        });
        let work = async {
            let callback = rx.recv().await.ok_or_else(session::expired)?;
            rx.close();
            {
                let mut all = sessions.lock().unwrap();
                let s = all
                    .get_mut(&id)
                    .filter(|s| s.active() && s.matches(&login))
                    .ok_or_else(session::expired)?;
                s.view["status"] = "completing".into();
                s.view.as_object_mut().unwrap().remove("authUrl");
            }
            if privacy.as_ref().is_some_and(|a| a.public()) {
                return Err(session::expired());
            }
            let record = flow.exchange(callback, &proxy).await?;
            let mut f = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
            serde_json::to_writer(&mut f, &record)?;
            f.as_file().sync_all()?;
            // The only operation racing cancellation is the atomic rename.
            {
                let mut all = sessions.lock().unwrap();
                let s = all
                    .get_mut(&id)
                    .filter(|s| s.active() && s.matches(&login))
                    .ok_or_else(session::expired)?;
                if privacy.as_ref().is_some_and(|a| a.public()) {
                    return Err(session::expired());
                }
                f.persist(path).map_err(|e| e.error)?;
                s.finish("succeeded", None);
            }
            Ok::<_, Error>(record.email)
        };
        let result = tokio::select! {
            biased;
            _=cancel.cancelled()=>return,
            r=tokio::time::timeout(Duration::from_millis(TTL_MS),work)=>r,
        };
        match result {
            Ok(Ok(email)) => {
                let _ = metadata
                    .name_from_account(id, &json!({"type":"chatgpt","email":email}))
                    .await;
            }
            Ok(Err(error)) => session::finish(&sessions, id, &login, "failed", Some(error)),
            Err(_) => session::finish(&sessions, id, &login, "expired", Some(session::expired())),
        }
    });
    Ok(view)
}
