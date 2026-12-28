use super::{Profile, Profiles};
use crate::{
    error::Result,
    upstream::{Config, Input},
};
use uuid::Uuid;

impl Profiles {
    pub async fn is_api_key(&self, id: Uuid) -> Result<bool> {
        Ok(self.source(id).await? == "api-key")
    }
    pub(crate) async fn upstream(&self, id: Uuid) -> Result<Config> {
        self.require_source(id, "api-key").await?;
        let bytes = tokio::fs::read(self.root.join(id.to_string()).join("upstream.json")).await?;
        Ok(serde_json::from_slice(&bytes)?)
    }
    pub(crate) async fn create_upstream(
        &self,
        name: &str,
        config: Config,
        note: &str,
    ) -> Result<Profile> {
        let profile = self
            .create_configured(name, "api-key", None, note, false)
            .await?;
        if let Err(error) = self.write_upstream(profile.id, &config).await {
            let _ = self.delete(profile.id).await;
            return Err(error);
        }
        Ok(profile)
    }
    pub(crate) async fn write_upstream(&self, id: Uuid, config: &Config) -> Result<()> {
        self.require_source(id, "api-key").await?;
        crate::oauth::save(
            &self.root.join(id.to_string()).join("upstream.json"),
            &serde_json::to_value(config)?,
        )
        .await
    }
    pub(crate) async fn validate_upstream(&self, id: Uuid, input: Input) -> Result<Config> {
        input.validate(Some(&self.upstream(id).await?))
    }
    pub(crate) async fn inspect_upstream(
        &self,
        id: Uuid,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<(
        crate::provider::Provider,
        crate::operations::NativeCapabilities,
    )> {
        let config = self.upstream(id).await?;
        let authorization = config.authorization()?;
        let provider = config.provider();
        let client = self.account_proxy(id).resolved().await?.client()?;
        let mut caps = crate::operations::NativeCapabilities {
            provider: crate::operations::runtime::fingerprint(&provider),
            installation: "api-key".into(),
            checked_at: crate::now_ms(),
            ..Default::default()
        };
        let fetch = async {
            let response = client
                .get(config.url("models")?)
                .header(reqwest::header::AUTHORIZATION, authorization)
                .send()
                .await
                .map_err(crate::upstream::http_error)?;
            if !response.status().is_success() {
                return Err(crate::error::Error::new(
                    "UPSTREAM_MODELS_UNAVAILABLE",
                    "上游暂不提供模型列表，可直接指定模型请求。",
                ));
            }
            let value = crate::upstream::read_json(response).await?;
            Ok::<_, crate::error::Error>(
                value["data"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|v| {
                        v["id"]
                            .as_str()
                            .is_some_and(|s| !s.is_empty() && s.len() <= 256)
                    })
                    .cloned()
                    .collect::<Vec<_>>(),
            )
        };
        let result = tokio::select! {
            _ = cancel.cancelled() => return Err(crate::error::Error::new("REQUEST_CANCELLED", "请求已取消。")),
            result = fetch => result,
        };
        match result {
            Ok(models) => caps.models = models,
            Err(error) => {
                caps.stale = true;
                caps.error_code = Some(error.code);
            }
        }
        Ok((provider, caps))
    }
}
