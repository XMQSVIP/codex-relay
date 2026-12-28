use super::Profiles;
use crate::{
    error::{Error, Result},
    inference::RequestJob,
    operations::Operations,
    search::{SearchRequest, SearchResponse},
};
use tokio_util::sync::CancellationToken;

// Search sessions have their own protocol and ID scope. Build the official
// request only from the scrubbed body. Unknown commands and extension fields
// must survive even when serde would silently discard them.
fn official_search(body: &serde_json::Value) -> Option<codex_api::SearchRequest> {
    use serde::Deserialize;
    use serde_json::Value;
    let input = match body.get("input") {
        Some(Value::String(text)) => Some(codex_api::SearchInput::Text(text.clone())),
        Some(items @ Value::Array(_)) => Some(codex_api::SearchInput::Items(
            Deserialize::deserialize(items).ok()?,
        )),
        None => None,
        _ => return None,
    };
    let request = codex_api::SearchRequest {
        id: body["id"].as_str()?.to_owned(),
        model: body["model"].as_str()?.to_owned(),
        reasoning: super::responses_wire::reasoning_controls(&body["reasoning"]),
        input,
        commands: Deserialize::deserialize(&body["commands"]).ok()?,
        settings: Deserialize::deserialize(&body["settings"]).ok()?,
        max_output_tokens: body["max_output_tokens"].as_u64(),
    };
    (serde_json::to_value(&request).ok()?.eq(body)).then_some(request)
}

// A direct native search needs a stable upstream ID for references, even when
// two callers choose exactly the same local ID. Keep binding and input intact.
fn native_body(
    job: &RequestJob,
    request: &SearchRequest,
) -> Result<(axum::body::Bytes, String, serde_json::Value)> {
    let digest = super::warm::digest(&(
        "search-session-v1",
        job.access.key_id,
        job.access.group_id,
        job.account,
        job.provider.route_identity(),
        &job.model,
        &request.binding,
    ))?;
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    let id = uuid::Builder::from_custom_bytes(bytes)
        .into_uuid()
        .to_string();
    let mut body: serde_json::Value = serde_json::from_slice(&request.body)?;
    let original = body["id"].take();
    body["id"] = serde_json::json!(id);
    super::outbound::strip_caller_fields(&mut body);
    for path in [
        "/settings",
        "/settings/user_location",
        "/settings/filters",
        "/settings/image_settings",
        "/reasoning",
    ] {
        if let Some(options) = body.pointer_mut(path) {
            super::outbound::strip_caller_fields(options);
        }
    }
    let bytes = match official_search(&body) {
        Some(request) => serde_json::to_vec(&request)?,
        None => serde_json::to_vec(&body)?,
    };
    Ok((bytes.into(), id, original))
}

impl Profiles {
    pub(crate) async fn search_request(
        &self,
        job: &RequestJob,
        ops: &Operations,
        request: &SearchRequest,
        cancel: CancellationToken,
        usage: &mut Option<crate::streaming::Usage>,
        cleanup_confirmed: &mut bool,
    ) -> Result<SearchResponse> {
        let api_key = self.is_api_key(job.account).await?;
        let existing = crate::upstream::search_native_mode(ops, &job.access, &request.binding)?;
        let official = super::oauth::official::settings_for(self, job).await?;
        if official.is_some() && existing == Some(true) {
            return Err(Error::new(
                "RESPONSE_CHAIN_MISMATCH",
                "搜索会话已绑定原生工具，请使用新的搜索 ID。",
            ));
        }
        let plan = if official.is_some() {
            Err("账户使用 B 方案直连上游")
        } else if api_key {
            Err("API Key 账户使用上游直连")
        } else if existing == Some(false) {
            Err("沿用搜索会话已绑定的直连路径")
        } else {
            match super::native_tools::Request::search(request) {
                Ok(plan) => match plan.direct_search_reason(existing == Some(true))? {
                    Some(reason) => Err(reason),
                    None => Ok(plan),
                },
                Err(reason) => Err(reason),
            }
        };
        let reason = match plan {
            Err(reason) if existing == Some(true) => {
                return Err(Error::new(
                    "INVALID_INPUT",
                    &format!("此搜索会话已使用官方工具。{reason}，请用新的 id 选择直连。"),
                ));
            }
            Err(reason) => reason,
            Ok(plan) => {
                match self
                    .native_tool_request(job, ops, &plan, cancel.clone(), usage, cleanup_confirmed)
                    .await
                {
                    Ok(value) => {
                        let mut headers = axum::http::HeaderMap::new();
                        headers.insert(
                            "x-codex-relay-upstream-transport",
                            "native-tools".parse().unwrap(),
                        );
                        return Ok(SearchResponse {
                            status: axum::http::StatusCode::OK,
                            headers,
                            body: serde_json::to_vec(&value)?.into(),
                            value,
                        });
                    }
                    Err(error) if error.code == "NATIVE_TOOL_UNAVAILABLE" && existing.is_none() => {
                        "提供方未声明原生搜索能力"
                    }
                    Err(error) if error.code == "NATIVE_SEARCH_DEFAULTS" && existing.is_none() => {
                        "避免继承原生账户的搜索偏好"
                    }
                    Err(error) => return Err(error),
                }
            }
        };
        let (body, ids) = if api_key {
            (request.body.clone(), None)
        } else {
            let (body, upstream, original) = native_body(job, request)?;
            (body, Some((upstream, original)))
        };
        crate::upstream::bind_search(
            ops,
            &job.access,
            &request.binding,
            job.account,
            &job.model,
            &job.provider,
            None,
        )?;
        let send = |client: reqwest::Client, url, mut headers: reqwest::header::HeaderMap| async move {
            // 原生自带 Content-Type；使用 insert 保证不会产生两个冲突的请求头。
            headers.insert(
                reqwest::header::CONTENT_TYPE,
                "application/json".parse().unwrap(),
            );
            ops.record_direct_transport(job.request_id, "http", reason)?;
            let response = client
                .post(url)
                .headers(headers)
                .body(body)
                .timeout(crate::search::TIMEOUT)
                .send()
                .await
                .map_err(crate::upstream::http_error)?;
            let mut response = crate::search::read_response(response, api_key).await?;
            if let Some((upstream, original)) = ids
                && response.value["id"] == upstream
            {
                response.value["id"] = original;
                response.body = serde_json::to_vec(&response.value)?.into();
            }
            response.headers.insert(
                "x-codex-relay-upstream-transport",
                "direct-http".parse().unwrap(),
            );
            Ok(response)
        };
        if let Some(settings) = official {
            let mut response = super::oauth::official::dispatch(
                self,
                job,
                ops,
                settings,
                super::oauth::official::Endpoint::Search,
                cancel,
                |client, url, headers, _| send(client, url, headers),
            )
            .await?;
            response.headers.insert(
                "x-codex-relay-upstream-transport",
                "official-http".parse().unwrap(),
            );
            return Ok(response);
        }
        if !api_key {
            return self
                .standalone_request(job, ops, "alpha/search", cancel, send)
                .await;
        }
        let work = async {
            let config = self.upstream(job.account).await?;
            job.check_route(ops, &config.provider(), &job.model)?;
            // Native dependencies enable automatic compression via Cargo feature
            // unification. API Key search must not advertise those encodings.
            let client = self
                .account_proxy(job.account)
                .resolved()
                .await?
                .client_builder()?
                .no_gzip()
                .no_zstd()
                .no_brotli()
                .no_deflate()
                .build()
                .map_err(crate::upstream::http_error)?;
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert(reqwest::header::AUTHORIZATION, config.authorization()?);
            send(client, config.url("alpha/search")?, headers).await
        };
        tokio::pin!(work);
        tokio::select! {
            _ = cancel.cancelled() => Err(Error::new("REQUEST_CANCELLED", "搜索请求已取消。")),
            error = ops.active_route_lost(job, None) => Err(error),
            result = &mut work => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn search_preserves_settings_references_and_opaque_options() {
        let mut body = json!({"id":"isolated","model":"m","input":"search",
            "reasoning":{"effort":"low","context":"all_turns"},
            "commands":{"open":[{"ref_id":"a","lineno":3}],"search_query":[{"q":"q","domains":["example.com"]}]},
            "settings":{"external_web_access":"live","filters":{"allowed_domains":["example.com"]}},
            "max_output_tokens":512});
        let request = official_search(&body).unwrap();
        assert_eq!(serde_json::to_value(&request).unwrap(), body);
        body["input"] = json!([{"type":"message","role":"user","content":[{"type":"input_text","text":"test"}]}]);
        assert!(official_search(&body).is_some());
        for (path, key) in [
            ("/input/0", "opaque"),
            ("/commands/open/0", "future"),
            ("/settings", "unknown"),
            ("", "limit"),
        ] {
            let mut extended = body.clone();
            extended.pointer_mut(path).unwrap()[key] = json!(true);
            assert!(official_search(&extended).is_none(), "{path}");
        }
    }
}
