//! Independent Images requests use the schemas of the pinned image-generation extension.
use super::*;
use crate::images::{ImageRequest, ImageResponse, Operation};
use codex_protocol::models::ImageReference;
use reqwest::header::HeaderMap;

// Use the pinned schema only if it can represent the complete request. A mask,
// streaming options or unsupported fields must survive through the Images wire API.
async fn encode(request: &ImageRequest) -> Option<Vec<u8>> {
    if request.stream {
        return None;
    }
    let (mut fields, inputs) = crate::profiles::native_tools::Request::image_fields(request)
        .await
        .ok()?;
    let prompt = fields.remove("prompt")?.as_str()?.to_owned();
    let model = request.model.clone();
    if fields.remove("model")? != model {
        return None;
    }
    fields.remove("stream");
    if fields
        .remove("response_format")
        .is_some_and(|v| v != "b64_json" && !v.is_null())
    {
        return None;
    }
    let mut take = |k: &str| fields.remove(k).unwrap_or(Value::Null);
    let quality = serde_json::from_value(take("quality")).ok()?;
    let size = serde_json::from_value(take("size")).ok()?;
    let background = serde_json::from_value(take("background")).ok()?;
    let n = serde_json::from_value(take("n")).ok()?;
    let format: Option<String> = serde_json::from_value(take("output_format")).ok()?;
    let output = match format.as_deref() {
        Some("gif") => Some(codex_api::ImageOutput::Gif(codex_api::GifOptions {
            frame_count: serde_json::from_value(take("frame_count")).ok()?,
            frame_duration_ms: serde_json::from_value(take("frame_duration_ms")).ok()?,
        })),
        None => None,
        _ => return None,
    };
    if !fields.is_empty() {
        return None;
    }
    match request.operation {
        Operation::Generate if inputs.is_empty() => {
            serde_json::to_vec(&codex_api::ImageGenerationRequest {
                prompt,
                model,
                quality,
                size,
                background,
                n,
                output,
            })
            .ok()
        }
        Operation::Edit if (1..=5).contains(&inputs.len()) => {
            let images = inputs
                .into_iter()
                .map(|v| {
                    Some(ImageReference::Inline {
                        image_url: v["url"].as_str()?.into(),
                    })
                })
                .collect::<Option<_>>()?;
            serde_json::to_vec(&codex_api::ImageEditRequest {
                images,
                prompt,
                model,
                quality,
                size,
                background,
                n,
                output,
            })
            .ok()
        }
        _ => None,
    }
}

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
        // ImageRequest has already validated the model, size and multipart boundary.
        // Only reuse the body and its MIME type, never the caller's other headers.
        let (content_type, body) = match encode(request).await {
            Some(body) => ("application/json", axum::body::Bytes::from(body)),
            None if crate::http_media::is_type(&request.content_type, "application/json") => {
                ("application/json", request.body.clone())
            }
            None => (request.content_type.as_str(), request.body.clone()),
        };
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
        ops.record_upstream_transport(job.request_id, "http")?;
        let response = client
            .post(req.url)
            .headers(req.headers)
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(body)
            .send()
            .await
            .map_err(crate::images::http_error)?;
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
    let mut checks = tokio::time::interval(Duration::from_secs(1));
    let deadline = tokio::time::sleep(crate::images::TIMEOUT);
    tokio::pin!(work, deadline);
    Some(loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break Err(Error::new("REQUEST_CANCELLED", "请求已取消。")),
            _ = &mut deadline => break Err(timeout()),
            _ = checks.tick() => if let Err(e) = job.revalidate(ops) { break Err(e) },
            result = &mut work => break result,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let v: Value = serde_json::from_slice(&encode(&request).await.unwrap()).unwrap();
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
            assert!(encode(&request).await.is_none());
        }
    }
}
