//! Independent Images requests use the schemas of the pinned image-generation extension.
use super::*;
use crate::images::{ImageRequest, ImageResponse};
use reqwest::header::HeaderMap;

pub(in crate::profiles) async fn image(
    profiles: &Profiles,
    job: &RequestJob,
    ops: &Operations,
    request: &ImageRequest,
    cancel: &CancellationToken,
    output: &mut crate::images::ImageOutput,
) -> Option<Result<ImageResponse>> {
    let settings = match settings_for(profiles, job).await {
        Ok(settings) => settings?,
        Err(error) => return Some(Err(error)),
    };
    let work = async {
        let (content_type, body) = request.official_http_body().await?;
        let credential = credentials(profiles, job).await?;
        let proxy = profiles.account_proxy(job.account).resolved().await?;
        let ua = user_agent::get(profiles, &settings).await?;
        let route = pool::Route::new(job, &proxy, &credential, &ua)?;
        let installation =
            identity::installation(&profiles.root.join(job.account.to_string())).await?;
        let turn = identity::Turn::fresh(installation);
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("x-codex-image-turn-id", turn.id().to_string()),
            ("x-codex-turn-metadata", turn.turn_json()),
        ] {
            let mut value = HeaderValue::from_str(&value).map_err(|_| invalid())?;
            value.set_sensitive(true);
            headers.insert(name, value);
        }
        let api = protocol::authorized(&credential, ua, &turn, headers)?;
        let req = api.build_request(Method::POST, request.operation.path());
        let client = profiles.official_pool.http(route, &proxy, cancel)?;
        job.revalidate(ops)?;
        ops.record_direct_transport(job.request_id, "http", "账户使用 B 方案直连上游")?;
        let response = client
            .post(req.url)
            .timeout(crate::app_server_proxy::ResolvedProxy::DEFAULT_HTTP_TIMEOUT)
            .headers(req.headers)
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(body)
            .send()
            .await
            .map_err(crate::images::http_error)?;
        if crate::http_media::is_event_stream(response.headers()) {
            let _ = ops.record_upstream_transport(job.request_id, "sse");
        }
        if request.stream && response.status().is_success() {
            return output
                .forward_with_transport(response, request.operation, "official-http")
                .await;
        }
        let mut response = crate::images::read_response(response).await?;
        response.headers.insert(
            "x-codex-relay-upstream-transport",
            HeaderValue::from_static("official-http"),
        );
        Ok(response)
    };
    Some(tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(Error::new("REQUEST_CANCELLED", "请求已取消。")),
        _ = tokio::time::sleep(crate::images::TIMEOUT) => Err(timeout()),
        error = ops.active_route_lost(job, None) => Err(error),
        result = work => result,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::images::Operation;
    use serde_json::json;
    #[tokio::test]
    async fn multipart_edit_uses_official_inline_references() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let frame = super::super::tests_media::FRAME;
        let mut body=b"--m\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ngpt-image-2\r\n--m\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nedit\r\n--m\r\nContent-Disposition: form-data; name=\"image[]\"; filename=\"x.png\"\r\nContent-Type: image/png\r\n\r\n".to_vec();
        body.extend(STANDARD.decode(frame.split_once(',').unwrap().1).unwrap());
        body.extend(b"\r\n--m--\r\n");
        let request = ImageRequest {
            stream: false,
            operation: Operation::Edit,
            model: "gpt-image-2".into(),
            content_type: "multipart/form-data; boundary=m".into(),
            body: body.into(),
        };
        let (content_type, bytes) = request.official_http_body().await.unwrap();
        assert_eq!(content_type, "application/json");
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            v,
            json!({"model":"gpt-image-2","prompt":"edit","images":[{"image_url":frame}]})
        );
    }

    #[tokio::test]
    async fn never_drop_options_when_projecting_the_typed_request() {
        for extra in [
            json!({"mask":"x"}),
            json!({"stream":true}),
            json!({"output_format":"png"}),
            json!({"response_format":"url"}),
        ] {
            let mut body = extra;
            body["model"] = json!("test-model");
            body["prompt"] = json!("hi");
            let request = ImageRequest {
                stream: body["stream"] == true,
                operation: Operation::Generate,
                model: "test-model".into(),
                content_type: "application/json".into(),
                body: body.to_string().into(),
            };
            let (_, bytes) = request.official_http_body().await.unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), body);
        }
    }
}
