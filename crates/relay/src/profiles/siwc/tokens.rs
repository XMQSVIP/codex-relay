use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use sha2::{Digest, Sha256};
use url::Url;

pub(in crate::profiles) struct Authorization {
    pub(in crate::profiles) state: String,
    nonce: String,
    verifier: String,
    redirect: String,
    host: String,
    previous: Option<Registration>,
}
#[derive(Deserialize)]
pub(in crate::profiles) struct Callback {
    pub(in crate::profiles) state: String,
    code: Option<String>,
    client_id: Option<String>,
    error: Option<String>,
}
impl Authorization {
    pub(in crate::profiles) async fn new(
        path: &Path,
        host: String,
        redirect: String,
    ) -> Result<Self> {
        let previous = load(path).await?;
        if previous.as_ref().is_some_and(|p| p.host != host) {
            return Err(invalid());
        }
        Ok(Self {
            state: crate::secret(),
            nonce: crate::secret(),
            verifier: crate::secret(),
            host,
            redirect,
            previous,
        })
    }
    pub(in crate::profiles) fn url(&self) -> String {
        let mut url = Url::parse("https://auth.openai.com/api/accounts/authorize").unwrap();
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(self.verifier.as_bytes()));
        url.query_pairs_mut().extend_pairs([
            (
                "client_id",
                self.previous
                    .as_ref()
                    .map_or(DYNAMIC, |p| p.client_id.as_str()),
            ),
            ("ext_agent_host_id", &self.host),
            ("response_type", "code"),
            ("redirect_uri", &self.redirect),
            (
                "scope",
                "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct",
            ),
            ("resource", RESOURCE),
            ("state", &self.state),
            ("nonce", &self.nonce),
            ("code_challenge_method", "S256"),
            ("code_challenge", &challenge),
        ]);
        // The management UI can copy this URL. Never put an ID token hint on it.
        if self.previous.is_none() {
            url.query_pairs_mut().append_pair("agent_name_hint", NAME);
        }
        url.into()
    }
    fn grant(&self, callback: Callback) -> Result<(String, String)> {
        if callback.state != self.state {
            return Err(invalid());
        }
        if callback.error.is_some() {
            return Err(Error::new(
                "LOGIN_AUTH_FAILED",
                "SIWC 授权未完成，请确认已允许使用 ChatGPT 套餐。",
            ));
        }
        let issued = match (&self.previous, callback.client_id) {
            (Some(p), Some(id)) if p.client_id != id => return Err(invalid()),
            (Some(p), _) => p.client_id.clone(),
            (None, Some(id))
                if id != DYNAMIC
                    && !id.is_empty()
                    && id.len() <= 256
                    && id
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c)) =>
            {
                id
            }
            _ => return Err(invalid()),
        };
        Ok((
            issued,
            callback
                .code
                .filter(|v| !v.is_empty() && v.len() < 8192)
                .ok_or_else(invalid)?,
        ))
    }
    pub(in crate::profiles) async fn exchange(
        self,
        callback: Callback,
        proxy: &ProxyConfig,
    ) -> Result<Registration> {
        let (issued, code) = self.grant(callback)?;
        let http = client(proxy).await?;
        let value = read(http.post(TOKEN).form(&[
            ("grant_type", "authorization_code"),
            ("client_id", &issued),
            ("code", &code),
            ("code_verifier", &self.verifier),
            ("redirect_uri", &self.redirect),
            ("resource", RESOURCE),
        ]))
        .await?;
        let session = Session::parse(&value, None)?;
        let keys = read(http.get("https://auth.openai.com/.well-known/jwks.json")).await?;
        let claims = verify(field(&value, "id_token")?, &keys, &issued, &self.nonce)?;
        if self.previous.is_some_and(|p| p.subject != claims.sub) {
            return Err(invalid());
        }
        Ok(Registration {
            client_id: issued,
            subject: claims.sub,
            email: claims.email.filter(|_| claims.email_verified == Some(true)),
            host: self.host,
            session: Some(session),
        })
    }
}
#[derive(Deserialize)]
struct Claims {
    sub: String,
    nonce: String,
    iat: u64,
    azp: Option<String>,
    email: Option<String>,
    email_verified: Option<bool>,
}
fn verify(token: &str, keys: &Value, issued: &str, nonce: &str) -> Result<Claims> {
    let header = decode_header(token).map_err(|_| invalid())?;
    let kid = header.kid.filter(|v| !v.is_empty()).ok_or_else(invalid)?;
    if header.alg != Algorithm::RS256 {
        return Err(invalid());
    }
    let mut matching = keys["keys"]
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .filter(|k| k["kid"] == kid);
    let key = matching.next().ok_or_else(invalid)?;
    if matching.next().is_some()
        || key["kty"] != "RSA"
        || (!key["use"].is_null() && key["use"] != "sig")
        || (!key["alg"].is_null() && key["alg"] != "RS256")
    {
        return Err(invalid());
    }
    let key = DecodingKey::from_rsa_components(field(key, "n")?, field(key, "e")?)
        .map_err(|_| invalid())?;
    let mut rules = Validation::new(Algorithm::RS256);
    rules.set_required_spec_claims(&["iss", "aud", "exp", "sub"]);
    rules.set_issuer(&[ISSUER]);
    rules.set_audience(&[issued]);
    rules.leeway = 5;
    rules.validate_nbf = true;
    let claims = decode::<Claims>(token, &key, &rules)
        .map_err(|_| invalid())?
        .claims;
    if claims.sub.trim().is_empty()
        || claims.nonce != nonce
        || claims.iat > crate::now_ms() / 1000 + 5
        || claims.azp.as_deref().is_some_and(|v| v != issued)
    {
        return Err(invalid());
    }
    Ok(claims)
}
fn field<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 32768 && s.bytes().all(|c| c.is_ascii_graphic()))
        .ok_or_else(invalid)
}
pub(super) fn check_scope(scope: &str) -> Result<()> {
    if ![PLAN, "resource.invoke", "offline_access"]
        .iter()
        .all(|s| scope.split_ascii_whitespace().any(|v| v == *s))
    {
        return Err(Error::new(
            "SIWC_SCOPE",
            "未获得持续使用 ChatGPT 套餐的权限，请检查授权。",
        ));
    }
    Ok(())
}
impl Session {
    fn parse(value: &Value, previous: Option<&str>) -> Result<Self> {
        let scope = match value.get("scope") {
            Some(v) => v.as_str(),
            None => previous,
        }
        .ok_or_else(invalid)?;
        check_scope(scope)?;
        if !field(value, "token_type")?.eq_ignore_ascii_case("bearer") {
            return Err(invalid());
        }
        let ttl = value["expires_in"]
            .as_u64()
            .filter(|n| (121..=86400).contains(n))
            .ok_or_else(invalid)?;
        Ok(Self {
            access_token: field(value, "access_token")?.into(),
            refresh_token: field(value, "refresh_token")?.into(),
            scope: scope.into(),
            expires: crate::now_ms() / 1000 + ttl,
            refreshing: false,
            generation: Uuid::new_v4(),
        })
    }
}
impl Registration {
    pub(super) async fn refresh(
        &mut self,
        path: &Path,
        http: &reqwest::Client,
        endpoint: &str,
    ) -> Result<()> {
        let s = self
            .session
            .as_mut()
            .filter(|s| !s.refreshing)
            .ok_or_else(expired)?;
        let request = http.post(endpoint).form(&[
            ("grant_type", "refresh_token"),
            ("client_id", &self.client_id),
            ("refresh_token", &s.refresh_token),
            ("resource", RESOURCE),
        ]);
        // Cancellation or a lost reply must not cause replay of a rotating token.
        s.refreshing = true;
        oauth::save(path, &serde_json::to_value(&*self)?).await?;
        let value = read(request).await?;
        self.session = Some(Session::parse(
            &value,
            self.session.as_ref().map(|s| s.scope.as_str()),
        )?);
        oauth::save(path, &serde_json::to_value(&*self)?).await
    }
}
pub(super) async fn revoke(proxy: &ProxyConfig, id: &str, token: &str) -> Result<()> {
    let http = client(proxy).await?;
    let discovery =
        read(http.get("https://auth.openai.com/.well-known/openid-configuration")).await?;
    let endpoint = Url::parse(field(&discovery, "revocation_endpoint")?).map_err(|_| invalid())?;
    if discovery["issuer"] != ISSUER
        || endpoint.origin().ascii_serialization() != ISSUER
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
    {
        return Err(invalid());
    }
    for attempt in 0..2 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        if let Ok(response) = http
            .post(endpoint.clone())
            .timeout(Duration::from_secs(5))
            .form(&[
                ("token", token),
                ("client_id", id),
                ("token_type_hint", "refresh_token"),
            ])
            .send()
            .await
        {
            if response.status() == reqwest::StatusCode::OK {
                return Ok(());
            }
            if !response.status().is_server_error() {
                break;
            }
        }
    }
    Err(exchange_error())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn signed_identity_is_bound_to_client_and_attempt() {
        // Synthetic self-signed fixture. No private key or real session is needed.
        let mut keys: Value = serde_json::from_str(include_str!("test-id.json")).unwrap();
        let token = keys["token"].as_str().unwrap().to_owned();
        assert_eq!(
            verify(&token, &keys, "oaiapp_fixture", "nonce")
                .unwrap()
                .sub,
            "fixture"
        );
        assert!(verify(&token, &keys, "another", "nonce").is_err());
        assert!(verify(&token, &keys, "oaiapp_fixture", "wrong").is_err());
        let altered = format!("{}A", token);
        assert!(verify(&altered, &keys, "oaiapp_fixture", "nonce").is_err());
        let key = keys["keys"][0].clone();
        keys["keys"].as_array_mut().unwrap().push(key);
        assert!(verify(&token, &keys, "oaiapp_fixture", "nonce").is_err());
    }
    #[tokio::test]
    async fn registration_requires_an_issued_id_and_reauthorization_cannot_swap_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut flow = Authorization::new(
            &dir.path().join("missing"),
            "host".into(),
            "http://127.0.0.1:12345/auth/callback".into(),
        )
        .await
        .unwrap();
        let state = flow.state.clone();
        let cb = |id: Option<&str>| Callback {
            state: state.clone(),
            code: Some("test".into()),
            client_id: id.map(String::from),
            error: None,
        };
        assert!(flow.grant(cb(None)).is_err());
        assert!(flow.grant(cb(Some(DYNAMIC))).is_err());
        assert_eq!(flow.grant(cb(Some("oaiapp_a"))).unwrap().0, "oaiapp_a");
        flow.previous = Some(Registration {
            client_id: "oaiapp_a".into(),
            subject: "test".into(),
            host: "host".into(),
            session: None,
            email: None,
        });
        assert!(flow.grant(cb(Some("oaiapp_b"))).is_err());
        assert_eq!(flow.grant(cb(None)).unwrap().0, "oaiapp_a");
    }
}
