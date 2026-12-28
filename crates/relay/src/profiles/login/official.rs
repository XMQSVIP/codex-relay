//! B-only OAuth entry points. Reuse the existing session IDs, callback validator,
//! account locks and status views. The authorization code never enters the view.
use super::*;
use crate::profiles::{
    oauth::official::account::{self, CLIENT_ID, ISSUER},
    transport::Settings,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;
const REDIRECT: &str = "http://127.0.0.1:1455/auth/callback";

fn failed() -> Error {
    Error::new(
        "LOGIN_AUTH_FAILED",
        "授权未完成，请检查网络、代理和授权状态后重新发起。",
    )
}
fn secret() -> Result<String> {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut bytes = [0u8; 32];
    SystemRandom::new().fill(&mut bytes).map_err(|_| failed())?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}
fn authorize(state: &str, verifier: &str) -> Result<String> {
    let mut url = url::Url::parse(&format!("{ISSUER}/oauth/authorize")).map_err(|_| failed())?;
    url.query_pairs_mut().extend_pairs([
        ("response_type", "code"),
        ("client_id", CLIENT_ID),
        ("redirect_uri", REDIRECT),
        (
            "scope",
            "openid profile email offline_access api.connectors.read api.connectors.invoke",
        ),
        ("state", state),
        (
            "code_challenge",
            &URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())),
        ),
        ("code_challenge_method", "S256"),
        ("id_token_add_organizations", "true"),
        ("codex_cli_simplified_flow", "true"),
    ]);
    Ok(url.into())
}
struct Grant {
    code: String,
    verifier: String,
    redirect: String,
}
enum Flow {
    Browser {
        listener: tokio::net::TcpListener,
        callback: callback::Callback,
        verifier: String,
    },
    Device {
        device: String,
        code: String,
        interval: Duration,
    },
}
fn field(v: &Value) -> Result<String> {
    v.as_str()
        .filter(|s| !s.is_empty() && s.len() <= 16384 && !s.chars().any(char::is_control))
        .map(str::to_owned)
        .ok_or_else(failed)
}
async fn begin(client: &reqwest::Client, kind: &str) -> Result<(Session, Flow)> {
    let id = Uuid::new_v4();
    let (raw, flow) = if kind == "chatgpt" {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 1455))
            .await
            .map_err(|_| Error::new("LOGIN_PORT_BUSY", "本地回调端口被占用，请改用设备码登录。"))?;
        let verifier = secret()?;
        let url = authorize(&secret()?, &verifier)?;
        let callback = callback::Callback::from_auth(&url)?;
        (
            json!({"loginId":id,"type":kind,"authUrl":url}),
            Flow::Browser {
                listener,
                callback,
                verifier,
            },
        )
    } else {
        let response = client
            .post(account::auth_url("api/accounts/deviceauth/usercode"))
            .json(&json!({"client_id":CLIENT_ID}))
            .send()
            .await
            .map_err(|_| failed())?;
        let raw = account::json_body(response, 64 * 1024)
            .await
            .map_err(|_| failed())?;
        let device = field(&raw["device_auth_id"])?;
        let code = field(raw.get("user_code").unwrap_or(&raw["usercode"]))?;
        let interval = raw["interval"]
            .as_u64()
            .or_else(|| raw["interval"].as_str()?.parse().ok())
            .unwrap_or(5)
            .max(1);
        (
            json!({"loginId":id,"type":kind,"verificationUrl":format!("{ISSUER}/codex/device"),"userCode":code}),
            Flow::Device {
                device,
                code,
                interval: Duration::from_secs(interval.min(600)),
            },
        )
    };
    Ok((login_session(&raw, kind, None)?, flow))
}
async fn browser(
    listener: tokio::net::TcpListener,
    callback: callback::Callback,
    verifier: String,
) -> Result<Grant> {
    use axum::{
        Router,
        http::{StatusCode, Uri},
        routing::get,
    };
    let (tx, rx) = oneshot::channel();
    let tx = Arc::new(Mutex::new(Some(tx)));
    let callback = Arc::new(callback);
    let app = Router::new().route(
        "/auth/callback",
        get(move |uri: Uri| {
            let callback = callback.clone();
            let tx = tx.clone();
            async move {
                let Ok(target) =
                    callback.validate(&format!("{REDIRECT}?{}", uri.query().unwrap_or_default()))
                else {
                    return (StatusCode::BAD_REQUEST, "Invalid callback.");
                };
                let code = target
                    .query_pairs()
                    .find(|(key, _)| key == "code")
                    .map(|(_, s)| s.into_owned());
                if let Some(tx) = tx.lock().unwrap().take() {
                    let _ = tx.send(code);
                }
                (
                    StatusCode::OK,
                    "Authorization received. Return to the account page to check the result.",
                )
            }
        }),
    );
    let stop = CancellationToken::new();
    let _guard = stop.clone().drop_guard();
    let server = axum::serve(listener, app).with_graceful_shutdown(stop.clone().cancelled_owned());
    let mut serve = Box::pin(std::future::IntoFuture::into_future(server));
    let code =
        tokio::select! {code=rx=>code.map_err(|_|failed())?, _=&mut serve=>return Err(failed())};
    stop.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(1), serve).await;
    Ok(Grant {
        code: code.ok_or_else(failed)?,
        verifier,
        redirect: REDIRECT.into(),
    })
}
async fn complete(client: reqwest::Client, flow: Flow) -> Result<oauth::Credential> {
    let grant = match flow {
        Flow::Browser {
            listener,
            callback,
            verifier,
        } => browser(listener, callback, verifier).await?,
        Flow::Device {
            device,
            code,
            interval,
        } => loop {
            let response = client
                .post(account::auth_url("api/accounts/deviceauth/token"))
                .json(&json!({"device_auth_id":device,"user_code":code}))
                .send()
                .await
                .map_err(|_| failed())?;
            if matches!(response.status().as_u16(), 403 | 404) {
                tokio::time::sleep(interval).await;
                continue;
            }
            let raw = account::json_body(response, 64 * 1024)
                .await
                .map_err(|_| failed())?;
            break Grant {
                code: field(&raw["authorization_code"])?,
                verifier: field(&raw["code_verifier"])?,
                redirect: format!("{ISSUER}/deviceauth/callback"),
            };
        },
    };
    let response = client
        .post(account::auth_url("oauth/token"))
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", CLIENT_ID),
            ("code", grant.code.as_str()),
            ("redirect_uri", &grant.redirect),
            ("code_verifier", &grant.verifier),
        ])
        .send()
        .await
        .map_err(|_| failed())?;
    let raw = account::json_body(response, 128 * 1024)
        .await
        .map_err(|_| failed())?;
    let c=oauth::parse(&json!({"access_token":raw["access_token"],"id_token":raw["id_token"],"refresh_token":raw["refresh_token"],"oauth_provenance":{"issuer":ISSUER,"client_id":CLIENT_ID}})).map_err(|_|failed())?;
    if c.refresh_token.is_none()
        || c.identity
            .expires_at
            .is_none_or(|v| v <= crate::now_ms() / 1000 + 60)
    {
        return Err(failed());
    }
    Ok(c)
}
async fn store(
    target: LoginTarget,
    sessions: &Sessions,
    id: Uuid,
    login: &str,
    c: oauth::Credential,
) -> Result<()> {
    // Claim the exact session before writing. Cancellation or expiry of an older
    // attempt must never change the credentials of a later login.
    {
        let mut all = sessions.lock().unwrap();
        let s = all
            .get_mut(&id)
            .filter(|s| s.active() && s.matches(login) && !s.cancel.is_cancelled())
            .ok_or_else(session::expired)?;
        s.view["status"] = json!("completing");
        s.callback = None;
    }
    let email = c
        .id_token
        .as_deref()
        .and_then(|t| t.split('.').nth(1))
        .and_then(|p| URL_SAFE_NO_PAD.decode(p).ok())
        .and_then(|v| serde_json::from_slice::<Value>(&v).ok())
        .map(|v| v["email"].clone());
    account::save_login(&target.home, c).await?;
    if let Some(email) = email {
        let _ = target
            .metadata
            .name_from_account(id, &json!({"type":"chatgpt","email":email}))
            .await;
    }
    Ok(())
}
pub(super) async fn start(
    profiles: &Profiles,
    id: Uuid,
    kind: &str,
    settings: &Settings,
) -> Result<Value> {
    let slot = profiles.slot(id).await?;
    let client = account::auth_client(profiles, id, settings).await?;
    let (pending, flow) = begin(&client, kind).await?;
    let view = pending.view.clone();
    let login = field(&view["loginId"])?;
    let sessions = profiles.logins.sessions.clone();
    let cancel = pending.cancel.clone();
    let target = LoginTarget {
        home: profiles.home(id),
        metadata: profiles.metadata_store(),
    };
    profiles.invalidate_subscription(id);
    {
        let mut all = sessions.lock().unwrap();
        session::prune(&mut all);
        all.insert(id, pending);
    }
    tokio::spawn(async move {
        let result = tokio::select! {biased;
            _=cancel.cancelled()=>return,
            _=tokio::time::sleep(Duration::from_millis(TTL_MS))=>{session::finish(&sessions,id,&login,"expired",None);return;},
            result=complete(client,flow)=>result,
        };
        let result = match result {
            Ok(c) => {
                // stop(), deletion and credential replacement wait for this slot.
                let _worker = slot.lock().await;
                store(target, &sessions, id, &login, c).await
            }
            Err(error) => Err(error),
        };
        session::finish(
            &sessions,
            id,
            &login,
            if result.is_ok() {
                "succeeded"
            } else {
                "failed"
            },
            result.err(),
        );
    });
    Ok(view)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn loopback_ignores_invalid_state_and_handles_one_authorization() {
        let verifier = secret().unwrap();
        let state = secret().unwrap();
        let url = authorize(&state, &verifier).unwrap();
        assert!(url.contains("code_challenge_method=S256"));
        assert!(!url.contains(&verifier));
        let callback = callback::Callback::from_auth(&url).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        let task = tokio::spawn(browser(listener, callback, verifier.clone()));
        let base = format!("http://{address}/auth/callback?code=abc&state=");
        let invalid = client.get(format!("{base}other")).send().await.unwrap();
        assert_eq!(invalid.status(), 400);
        assert!(!task.is_finished());
        let ok = client.get(format!("{base}{state}")).send().await.unwrap();
        assert_eq!(ok.status(), 200);
        let grant = task.await.unwrap().unwrap();
        assert_eq!(grant.verifier, verifier);
        assert_eq!(grant.code, "abc");
    }
}
