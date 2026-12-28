//! Metadata only. A and B share the same isolated OAuth binding. Never refresh a
//! token here: the active transport owns rotation, even during a client timeout.
use super::*;
use crate::admin::AdminState;
use crate::operations::{ClientAccess, SoftAffinity};
mod cache;
pub(in crate::profiles) use cache::Cache;

#[derive(serde::Deserialize, serde::Serialize, Clone)]
struct Config {
    is_enabled: bool,
    #[serde(default)]
    prompt: String,
    prompt_with_schema: Option<String>,
    prompt_version: Option<String>,
    prediction_model: Option<String>,
    prediction_reasoning_effort: Option<String>,
    #[serde(default)]
    unsupported_models: Vec<String>,
    live_sample_rate: Option<f64>,
    catch_up_sample_rate: Option<f64>,
}
fn unavailable() -> Error {
    Error::new("PREDICTION_UNAVAILABLE", "未能获取当前账户的预测配置。")
}
impl Config {
    fn parse(raw: Value) -> Result<Self> {
        // A disabled account can omit the prompt or return null in optional fields.
        let raw = if raw["is_enabled"] == false {
            json!({"is_enabled":false})
        } else {
            raw
        };
        let mut cfg: Self = serde_json::from_value(raw).map_err(|_| unavailable())?;
        cfg.prediction_model = cfg.prediction_model.filter(|s| !s.trim().is_empty());
        cfg.prediction_reasoning_effort = cfg.prediction_reasoning_effort.filter(|s| !s.is_empty());
        if cfg.is_enabled
            && cfg.prompt.trim().is_empty()
            && cfg
                .prompt_with_schema
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            || cfg
                .prediction_model
                .as_deref()
                .is_some_and(|v| !crate::provider::valid_model_id(v))
            || cfg
                .prediction_reasoning_effort
                .as_deref()
                .is_some_and(|v| !crate::responses::standard_effort(v))
            || [cfg.live_sample_rate, cfg.catch_up_sample_rate]
                .into_iter()
                .flatten()
                .any(|rate| !(0.0..=1.0).contains(&rate))
        {
            return Err(unavailable());
        }
        Ok(cfg)
    }
}

impl Profiles {
    async fn fetch_prediction_config(&self, id: Uuid, provider: &Provider) -> Result<Config> {
        let binding = self.binding(id).await?.ok_or_else(changed)?;
        let credential = oauth::parse(&self.export_credentials(id).await?.ok_or_else(changed)?)?;
        verify(provider, &credential, &binding)?;
        let ua = if let Some(settings) = self.official_settings(id) {
            user_agent::get(self, &settings).await?
        } else {
            user_agent::default_header()
        };
        let http = client(&self.account_proxy(id).resolved().await?)?;
        let installation = identity::installation(&self.root.join(id.to_string())).await?;
        let api = protocol::authorized(
            &credential,
            ua,
            &identity::Turn::fresh(installation),
            Default::default(),
        )?;
        #[cfg(not(test))]
        let base = ORIGIN;
        #[cfg(test)]
        let base = tests::base_url();
        let response = http
            .get(format!("{base}/wham/predictions/config"))
            .headers(api.headers)
            .header(ACCEPT, "application/json")
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|_| unavailable())?;
        let config = Config::parse(json_body(response, 64 * 1024).await?)?;
        if self
            .binding(id)
            .await?
            .is_none_or(|current| current.generation != binding.generation)
        {
            return Err(changed());
        }
        Ok(config)
    }

    fn prediction_scope(&self, id: Uuid, provider: &Provider) -> Result<String> {
        // The route includes the credential identity, binding mode and login generation.
        let fingerprint = crate::profiles::warm::digest(&(
            id,
            runtime::fingerprint(provider),
            self.official_settings(id).map(|s| s.revision),
            self.account_proxy(id),
        ))?;
        Ok(hex::encode(fingerprint))
    }
}

impl AdminState {
    pub(crate) async fn prediction_config(
        self: &Arc<Self>,
        access: &ClientAccess,
        model: &str,
        hint: Option<SoftAffinity>,
    ) -> Result<Value> {
        let ops = &self.operations;
        let profiles = &self.profiles;
        let (id, provider, target) = ops.prediction_route(access, model, hint)?;
        if !eligible(&provider) {
            return Err(unavailable());
        }
        let scope = profiles.prediction_scope(id, &provider)?;
        let slot = profiles
            .predictions
            .slot(&profiles.root, id, scope.clone())?;
        let cancel = self.shutdown.child_token();
        let registration = profiles.register_inference(id, cancel.clone())?;
        let state = self.clone();
        let expected = provider.clone();
        let refresh_scope = scope.clone();
        let stopped = cancel.clone();
        let fetch = async move {
            // Keep the account registration alive if this request returns stale data.
            let _registration = registration;
            let profiles = &state.profiles;
            let request = profiles.fetch_prediction_config(id, &expected);
            let value = tokio::select! {
                biased;
                _ = stopped.cancelled() => return Err(unavailable()),
                result = tokio::time::timeout(Duration::from_secs(10), request) => {
                    result.map_err(|_| unavailable())??
                }
            };
            if stopped.is_cancelled()
                || profiles.prediction_scope(id, &expected)? != refresh_scope
                || !state
                    .operations
                    .configured_provider(id)
                    .is_some_and(|p| p.same_route(&expected))
            {
                return Err(unavailable());
            }
            Ok(value)
        };
        let config = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(unavailable()),
            result = slot.get(&self.tasks, fetch) => result?,
        };
        // A credential import may have replaced the binding before its new route
        // has been enabled. Do not serve the previous login even on a memory hit.
        let binding = profiles
            .binding(id)
            .await
            .map_err(|_| unavailable())?
            .ok_or_else(unavailable)?;
        if cancel.is_cancelled() || !route(&binding, String::new()).same_route(&provider) {
            return Err(unavailable());
        }
        // Recheck access and the mapped target after any wait, including a cache hit.
        let current = ops.prediction_route(access, model, hint)?;
        if current.0 != id
            || !current.1.same_route(&provider)
            || current.2 != target
            || profiles.prediction_scope(id, &current.1)? != scope
        {
            return Err(unavailable());
        }
        if !config.is_enabled
            || config
                .unsupported_models
                .iter()
                .any(|s| s == model || s == &target)
        {
            return Ok(json!({"is_enabled":false}));
        }
        if let Some(override_model) = config.prediction_model.as_deref()
            && !ops
                .prediction_route(access, override_model, hint)
                .is_ok_and(|(other, p, _)| other == id && p.same_route(&provider))
        {
            return Ok(json!({"is_enabled":false}));
        }
        Ok(json!(config))
    }
}

#[cfg(test)]
mod validation {
    use super::*;
    #[test]
    fn only_bounded_valid_settings_are_accepted() {
        assert!(Config::parse(json!({"is_enabled":false,"prompt":null})).is_ok());
        assert!(Config::parse(json!({"is_enabled":true,"prompt_with_schema":"test"})).is_ok());
        for bad in [
            json!({"is_enabled":true}),
            json!({"is_enabled":true,"prompt":"p","live_sample_rate":1.2}),
            json!({"is_enabled":true,"prompt":"p","prediction_reasoning_effort":"wrong"}),
            json!({"is_enabled":true,"prompt":"p","prediction_model":"not valid"}),
        ] {
            assert!(Config::parse(bad).is_err());
        }
    }
}
