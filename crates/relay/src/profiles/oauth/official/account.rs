//! Account operations for the in-process transport. No installation discovery,
//! process startup, native RPC or fallback to a different credential source.
use super::*;
use crate::operations::{NativeCapabilities, runtime};
use serde_json::json;
use std::path::Path;
pub(super) mod catalog;
mod checks;
pub(in crate::profiles) mod predictions;
mod quota;

pub(in crate::profiles) const GENERATION: &str =
    concat!("official:", env!("BRIDGE_OFFICIAL_BUILD_VERSION"));
pub(in crate::profiles) const ISSUER: &str = "https://auth.openai.com";
pub(in crate::profiles) const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

impl Profiles {
    pub(in crate::profiles) fn official_settings(&self, id: Uuid) -> Option<Arc<Settings>> {
        let config = self.transport.settings.borrow();
        (config.enabled && config.account_ids.contains(&id)).then(|| config.clone())
    }
}

fn changed() -> Error {
    Error::new(
        "OAUTH_IDENTITY_CHANGED",
        "B 方案账户身份或路由发生变化，请重新检测接入。",
    )
}
fn auth_error() -> Error {
    Error::new(
        "OAUTH_REFRESH_FAILED",
        "令牌续期未完成，请检查账户授权和代理设置。",
    )
}
fn uncertain() -> Error {
    Error::new(
        "OAUTH_REFRESH_UNCERTAIN",
        "无法确认上一次令牌轮换的结果，请重新登录或导入凭据。",
    )
}

// Share the official file lock with a draining worker during a mode switch.
// Never wait on a blocking file lock on a Tokio runtime thread.
async fn auth_lock(home: &Path) -> Result<std::fs::File> {
    let path = home.join("auth.lock");
    let file = tokio::task::spawn_blocking(move || {
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).read(true).write(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        opts.open(path)
    })
    .await
    .map_err(|_| auth_error())??;
    for _ in 0..300 {
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(file),
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.raw_os_error() == fs2::lock_contended_error().raw_os_error() =>
            {
                tokio::time::sleep(Duration::from_millis(100)).await
            }
            Err(err) => return Err(err.into()),
        }
    }
    Err(Error::new("BUSY", "该账户正在更新凭据，请稍后再试。"))
}

pub(in crate::profiles) async fn auth_client(
    profiles: &Profiles,
    id: Uuid,
    settings: &Settings,
) -> Result<reqwest::Client> {
    let proxy = profiles.account_proxy(id).resolved().await?;
    let ua = user_agent::get(profiles, settings).await?;
    let builder = proxy
        .negotiating_client_builder()?
        .user_agent(ua)
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never());
    codex_client::build_reqwest_client_with_custom_ca(builder).map_err(|_| auth_error())
}

pub(in crate::profiles) async fn json_body(
    response: reqwest::Response,
    limit: usize,
) -> Result<Value> {
    if !response.status().is_success() {
        return Err(crate::upstream::status_error(response.status()));
    }
    let bytes = crate::codex_http::read_limited(response, limit).await?;
    serde_json::from_slice(&bytes).map_err(|_| invalid())
}

#[cfg(not(test))]
pub(in crate::profiles) fn auth_url(path: &str) -> String {
    format!("{ISSUER}/{path}")
}
#[cfg(test)]
pub(in crate::profiles) fn auth_url(path: &str) -> String {
    format!("{}/{path}", tests::base_url())
}

fn route(binding: &Binding, model: String) -> Provider {
    Provider {
        execution: Default::default(),
        id: "openai".into(),
        model,
        base_url: ORIGIN.into(),
        auth: format!(
            "{}:{}:{}:{}",
            oauth::AUTH,
            oauth::fingerprint(&binding.identity),
            binding.mode,
            binding.generation
        ),
        forward_headers: vec![],
        required_headers: vec![],
        mcp_servers: vec![],
    }
}

async fn binding_for(profiles: &Profiles, id: Uuid) -> Result<Binding> {
    profiles.require_source(id, "isolated").await?;
    if let Some(b) = profiles.binding(id).await? {
        return Ok(b);
    }
    // A browser login made before B was enabled may not have been activated yet.
    let _guard = profiles.auth_binding.lock().await;
    if let Some(b) = profiles.binding(id).await? {
        return Ok(b);
    }
    let home = profiles.home(id);
    let c = oauth::parse(&oauth::load(&home.join("auth.json")).await?)?;
    if c.refresh_token.is_none() {
        return Err(changed());
    }
    let b = Binding {
        mode: "managed".into(),
        identity: c.identity,
        generation: Uuid::new_v4().to_string(),
    };
    oauth::save(&home.join("bridge-auth.json"), &serde_json::to_value(&b)?).await?;
    Ok(b)
}

fn refresh_due(c: &oauth::Credential) -> bool {
    c.refresh_token.is_some()
        && c.identity
            .expires_at
            .is_none_or(|exp| exp <= crate::now_ms() / 1000 + 300)
}

async fn refresh(
    profiles: &Profiles,
    id: Uuid,
    binding: &Binding,
    home: &Path,
) -> Result<oauth::Credential> {
    let _lock = auth_lock(home).await?;
    let current = profiles.binding(id).await?.ok_or_else(changed)?;
    if current.generation != binding.generation || current.mode != "managed" {
        return Err(changed());
    }
    let path = home.join("auth.json");
    let document = oauth::load(&path).await?;
    let old = oauth::parse(&document)?;
    oauth::check_identity(&binding.identity, &old.identity)?;
    if !refresh_due(&old) {
        return Ok(old);
    }
    let rt = old.refresh_token.as_deref().ok_or_else(auth_error)?;
    let settings = profiles.official_settings(id).ok_or_else(changed)?;
    let client = auth_client(profiles, id, &settings).await?;
    let mut next = old.native_document();
    let client_id = next["tokens"]["oauth_provenance"]["client_id"]
        .as_str()
        .unwrap_or(CLIENT_ID);
    // A cancelled exchange or a lost reply may already have consumed the RT.
    // Record the generation (never the token) before a single non-retried POST.
    let pending = home.join("bridge-refresh-pending.json");
    if tokio::fs::try_exists(&pending).await?
        && oauth::load(&pending).await?["generation"] == binding.generation
    {
        return Err(uncertain());
    }
    oauth::save(&pending, &json!({"generation":binding.generation})).await?;
    // This is the managed refresh path. Imports, authorization-code exchange
    // and SIWC grants are separate operations with their own encodings.
    let mut grant = json!({"client_id":client_id,"grant_type":"refresh_token","refresh_token":rt});
    // A missing expiry alone does not prove a scheduled refresh.
    if old.identity.expires_at.is_some() {
        grant["refresh_reason"] = json!("proactive_expiry");
    }
    let response = client
        .post(auth_url("oauth/token"))
        .json(&grant)
        .send()
        .await
        .map_err(|_| uncertain())?;
    if response.status().is_client_error() {
        tokio::fs::remove_file(&pending).await?;
        return Err(auth_error());
    }
    let reply = json_body(response, 128 * 1024)
        .await
        .map_err(|_| uncertain())?;
    if !reply["access_token"].is_string() {
        return Err(uncertain());
    }
    for field in ["access_token", "id_token", "refresh_token"] {
        if !reply[field].is_null() {
            next["tokens"][field] = reply[field].clone();
        }
    }
    next["last_refresh"] = json!(chrono::Utc::now().to_rfc3339());
    let fresh = oauth::parse(&next)?;
    oauth::check_identity(&binding.identity, &fresh.identity)?;
    if fresh
        .identity
        .expires_at
        .is_none_or(|v| v <= crate::now_ms() / 1000 + 60)
        || fresh.refresh_token.is_none()
    {
        return Err(uncertain());
    }
    if profiles
        .binding(id)
        .await?
        .is_none_or(|b| b.generation != binding.generation)
        || oauth::load(&path).await? != document
    {
        return Err(changed());
    }
    oauth::save(&path, &fresh.native_document()).await?;
    tokio::fs::remove_file(&pending).await?;
    Ok(fresh)
}

pub(in crate::profiles) async fn credential(
    profiles: &Profiles,
    id: Uuid,
    expected: Option<&Provider>,
) -> Result<oauth::Credential> {
    let binding = binding_for(profiles, id).await?;
    let provider = route(&binding, String::new());
    if !matches!(binding.mode.as_str(), "managed" | "external")
        || binding.generation.is_empty()
        || expected.is_some_and(|p| !p.same_route(&provider))
    {
        return Err(changed());
    }
    let mut c = oauth::parse(&profiles.export_credentials(id).await?.ok_or_else(changed)?)?;
    oauth::check_identity(&binding.identity, &c.identity)?;
    if binding.mode == "managed" && refresh_due(&c) {
        c = refresh(profiles, id, &binding, &profiles.home(id)).await?;
    }
    verify(&provider, &c, &binding)?;
    if profiles
        .binding(id)
        .await?
        .is_none_or(|b| b.generation != binding.generation)
    {
        return Err(changed());
    }
    Ok(c)
}

struct Account {
    http: reqwest::Client,
    api: codex_api::Provider,
    provider: Provider,
    identity: String,
    turn: identity::Turn,
}
impl Account {
    async fn open(
        profiles: &Profiles,
        id: Uuid,
        settings: &Settings,
        expected: Option<&Provider>,
    ) -> Result<Self> {
        let binding = binding_for(profiles, id).await?;
        let provider = route(
            &binding,
            expected.map(|p| p.model.clone()).unwrap_or_default(),
        );
        if expected.is_some_and(|p| !p.same_route(&provider)) {
            return Err(changed());
        }
        let c = credential(profiles, id, Some(&provider)).await?;
        let http = client(&profiles.account_proxy(id).resolved().await?)?;
        let turn = identity::Turn::fresh(
            identity::installation(&profiles.root.join(id.to_string())).await?,
        );
        let api = protocol::authorized(
            &c,
            user_agent::get(profiles, settings).await?,
            &turn,
            Default::default(),
        )?;
        profiles.observe_subscription(id, &provider, Some(&c));
        Ok(Self {
            http,
            api,
            provider,
            identity: crate::operations::quota::identity(id, Some(&c)),
            turn,
        })
    }
    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        #[cfg(not(test))]
        let url = format!("{ORIGIN}/{path}");
        #[cfg(test)]
        let url = format!("{}/{path}", tests::base_url());
        self.http
            .request(method, url)
            .headers(self.api.headers.clone())
            .timeout(Duration::from_secs(30))
    }
}

pub(in crate::profiles) async fn save_login(
    home: &Path,
    credential: oauth::Credential,
) -> Result<()> {
    crate::platform::protect_directory(home).await?;
    let _guard = auth_lock(home).await?;
    crate::native_catalog::invalidate(home).await?;
    let binding = Binding {
        mode: "managed".into(),
        identity: credential.identity.clone(),
        generation: Uuid::new_v4().to_string(),
    };
    oauth::save(
        &home.join("bridge-auth.json"),
        &serde_json::to_value(binding)?,
    )
    .await?;
    oauth::save(&home.join("auth.json"), &credential.native_document()).await?;
    for name in ["bridge-token.json", "bridge-refresh-pending.json"] {
        match tokio::fs::remove_file(home.join(name)).await {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
