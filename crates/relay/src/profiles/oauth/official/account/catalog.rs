//! Read the authenticated Codex catalog without starting or probing a model.
use super::*;

fn model_error() -> Error {
    Error::new(
        "OAUTH_MODEL",
        "无法从当前账户读取可用模型，请检查授权和模型目录。",
    )
}
pub(in crate::profiles::oauth::official) fn parse(
    raw: &Value,
    provider: &mut Provider,
    requested: Option<&str>,
) -> Result<NativeCapabilities> {
    let models = raw["models"]
        .as_array()
        .filter(|v| v.len() <= 1600)
        .ok_or_else(model_error)?;
    let mut caps = NativeCapabilities {
        installation: GENERATION.into(),
        checked_at: crate::now_ms(),
        web_search: raw["web_search"].as_bool(),
        image_generation: raw["image_generation"].as_bool(),
        ..Default::default()
    };
    let mut default = None;
    for model in models {
        let Some(slug) = model["slug"]
            .as_str()
            .filter(|s| crate::provider::valid_model_id(s))
        else {
            continue;
        };
        if model["visibility"] != "hide" && model["visibility"] != "hidden" {
            let priority = model["priority"].as_i64().unwrap_or(i64::MAX);
            if default.is_none_or(|(prev, _)| priority < prev) {
                default = Some((priority, slug));
            }
        }
        let levels = model["supported_reasoning_levels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| {
                let effort = crate::responses::effort_id(&v["effort"])
                    .or_else(|| crate::responses::effort_id(&v["reasoning_effort"]))?;
                Some(json!({"reasoningEffort":effort,"description":v["description"]}))
            })
            .collect::<Vec<_>>();
        let tiers = model["service_tiers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| {
                let id = v["id"].as_str().or_else(|| v.as_str())?;
                Some(json!({"id":id,"name":v["name"].as_str().unwrap_or(id)}))
            })
            .collect::<Vec<_>>();
        caps.models.push(json!({"id":slug,"model":slug,"inputModalities":model["input_modalities"],
            "supportedReasoningEfforts":levels,"defaultReasoningEffort":crate::responses::effort_id(&model["default_reasoning_level"]),
            "serviceTiers":tiers,"defaultServiceTier":model["default_service_tier"]}));
    }
    if caps.models.is_empty() {
        return Err(model_error());
    }
    let id = requested
        .or_else(|| default.map(|(_, id)| id))
        .ok_or_else(model_error)?;
    if !crate::provider::valid_model_id(id) {
        return Err(model_error());
    }
    provider.model = id.to_owned();
    caps.provider = runtime::fingerprint(provider);
    Ok(caps)
}
impl Account {
    pub(super) async fn catalog(&mut self, requested: Option<&str>) -> Result<NativeCapabilities> {
        let url = codex_api::ModelsClient::<ReqwestTransport>::request_url(
            &self.api,
            env!("BRIDGE_OFFICIAL_BUILD_VERSION"),
        );
        let response = self
            .http
            .get(url)
            .headers(self.api.headers.clone())
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(crate::upstream::http_error)?;
        parse(
            &json_body(response, 16 * 1024 * 1024).await?,
            &mut self.provider,
            requested,
        )
    }
}
impl Profiles {
    pub(in crate::profiles) async fn official_catalog(
        &self,
        id: Uuid,
        ops: &Operations,
        provider: &Provider,
        settings: &Settings,
    ) -> Result<()> {
        if provider.is_siwc() {
            let access = self.siwc_access(id).await?;
            if !access.provider(&provider.model).same_route(provider) {
                return Err(changed());
            }
            let (_, caps) = plan::catalog(self, id, &access, Some(&provider.model)).await?;
            return ops.publish_capabilities(id, caps);
        }
        let mut account = Account::open(self, id, settings, Some(provider)).await?;
        let caps = account.catalog(Some(&provider.model)).await?;
        ops.publish_capabilities(id, caps)
    }
}
