//! 图片传输复用独立工具的账户认证及清理边界。
use super::{Profiles, outbound};
use crate::{
    error::Result,
    images::{ImageRequest, ImageResponse, Operation},
    inference::RequestJob,
    operations::Operations,
};
use axum::body::Bytes;
use codex_protocol::models::ImageReference;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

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

impl ImageRequest {
    pub(super) async fn official_http_body(&self) -> Result<(String, Bytes)> {
        match encode(self).await {
            Some(body) => Ok(("application/json".into(), body.into())),
            None => self.native_http_body().await,
        }
    }

    // Both A and B use this only for native HTTP fallback. Rebuild multipart
    // headers, including the boundary, without ever rewriting the file payload.
    async fn native_http_body(&self) -> Result<(String, Bytes)> {
        if crate::http_media::is_json(&self.content_type) {
            let mut body: Value = serde_json::from_slice(&self.body)?;
            outbound::strip_caller_fields(&mut body);
            for key in ["image", "images", "mask"] {
                if let Some(value) = body.get_mut(key) {
                    if let Some(items) = value.as_array_mut() {
                        items.iter_mut().for_each(outbound::strip_caller_fields);
                    } else {
                        outbound::strip_caller_fields(value);
                    }
                }
            }
            return Ok(("application/json".into(), serde_json::to_vec(&body)?.into()));
        }
        let malformed =
            |_| crate::error::Error::new("INVALID_INPUT", "图片编辑 multipart 格式无效。");
        let boundary = multer::parse_boundary(&self.content_type).map_err(malformed)?;
        let stream = futures_util::stream::once(std::future::ready(Ok::<
            _,
            std::convert::Infallible,
        >(self.body.clone())));
        let mut parts = multer::Multipart::new(stream, boundary);
        let boundary = uuid::Uuid::new_v4().simple().to_string();
        let mut output = Vec::with_capacity(self.body.len());
        while let Some(mut part) = parts.next_field().await.map_err(malformed)? {
            let Some(name) = part.name() else { continue };
            if outbound::caller_field(name) {
                continue;
            }
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-.[]".contains(&b))
            {
                return Err(crate::error::Error::new(
                    "INVALID_INPUT",
                    "图片编辑字段名无效。",
                ));
            }
            output.extend_from_slice(
                format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"")
                    .as_bytes(),
            );
            if part.file_name().is_some()
                || matches!(name, "image" | "image[]" | "images" | "images[]" | "mask")
            {
                let (suffix, mime) = match part.content_type().map(|m| m.essence_str()) {
                    Some("image/png") => ("png", "image/png"),
                    Some("image/webp") => ("webp", "image/webp"),
                    Some("image/jpeg" | "image/jpg") => ("jpg", "image/jpeg"),
                    Some("image/gif") => ("gif", "image/gif"),
                    _ => ("bin", "application/octet-stream"),
                };
                output.extend_from_slice(
                    format!("; filename=\"image.{suffix}\"\r\nContent-Type: {mime}").as_bytes(),
                );
            }
            output.extend_from_slice(b"\r\n\r\n");
            while let Some(chunk) = part.chunk().await.map_err(malformed)? {
                output.extend_from_slice(&chunk);
            }
            output.extend_from_slice(b"\r\n");
        }
        output.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        if output.len() > crate::media::BODY_LIMIT {
            return Err(crate::error::Error::new(
                "PAYLOAD_TOO_LARGE",
                "重组后的图片请求超过 32 MiB。",
            ));
        }
        Ok((
            format!("multipart/form-data; boundary={boundary}"),
            output.into(),
        ))
    }
}

impl Profiles {
    pub(crate) async fn image_request(
        &self,
        job: &RequestJob,
        ops: &Operations,
        request: &ImageRequest,
        cancel: CancellationToken,
        output: &mut crate::images::ImageOutput,
    ) -> Result<ImageResponse> {
        if let Some(result) =
            super::oauth::official::image(self, job, ops, request, &cancel, output).await
        {
            return result;
        }
        let api_key = self.is_api_key(job.account).await?;
        let plan = if request.stream {
            Err("原生图片工具不支持流式输出")
        } else if api_key {
            Err("API Key 账户使用上游直连")
        } else if !job.access.allows(&job.provider.model) {
            Err("当前密钥未授权图片工具所需的辅助文本模型")
        } else {
            super::native_tools::Request::image(request).await
        };
        let reason = match plan {
            Err(reason) => reason,
            Ok(plan) => {
                let mut usage = None;
                let mut cleanup_confirmed = false;
                let value = match self
                    .native_tool_request(
                        job,
                        ops,
                        &plan,
                        cancel.clone(),
                        &mut usage,
                        &mut cleanup_confirmed,
                    )
                    .await
                {
                    Ok(value) => Some(value),
                    Err(error) if error.code == "NATIVE_TOOL_UNAVAILABLE" => None,
                    Err(error) => return Err(error),
                };
                if let Some(value) = value {
                    let mut headers = axum::http::HeaderMap::new();
                    headers.insert(
                        "x-codex-relay-upstream-transport",
                        "native-tools".parse().unwrap(),
                    );
                    return Ok(ImageResponse {
                        status: axum::http::StatusCode::OK,
                        headers,
                        body: serde_json::to_vec(&value)?.into(),
                        value,
                    });
                }
                "提供方或账户不支持原生图片工具"
            }
        };
        // Unsupported tool parameters select direct HTTP before any native turn.
        // A native execution error must never enter this path or replay the request.
        self.standalone_request(
            job,
            ops,
            request.operation.path(),
            cancel,
            |client, url, headers| async move {
                let (content_type, body) = if api_key {
                    let mime = if crate::http_media::is_json(&request.content_type) {
                        "application/json".into()
                    } else {
                        request.content_type.clone()
                    };
                    (mime, request.body.clone())
                } else {
                    request.official_http_body().await?
                };
                ops.record_direct_transport(job.request_id, "http", reason)?;
                let response = client
                    .post(url)
                    .headers(headers)
                    .header(reqwest::header::CONTENT_TYPE, content_type)
                    .timeout(crate::images::TIMEOUT)
                    .body(body)
                    .send()
                    .await
                    .map_err(crate::images::http_error)?;
                if crate::http_media::is_event_stream(response.headers()) {
                    let _ = ops.record_upstream_transport(job.request_id, "sse");
                }
                if request.stream && response.status().is_success() {
                    return output.forward(response, request.operation).await;
                }
                let mut response = crate::images::read_response(response).await?;
                response.headers.insert(
                    "x-codex-relay-upstream-transport",
                    "direct-http".parse().unwrap(),
                );
                Ok(response)
            },
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request(operation: Operation, body: Value) -> ImageRequest {
        ImageRequest {
            stream: body["stream"] == true,
            operation,
            model: "m".into(),
            content_type: "application/json".into(),
            body: serde_json::to_vec(&body).unwrap().into(),
        }
    }

    #[tokio::test]
    async fn image_sdk_and_fallback_preserve_requested_controls_and_redaction() {
        let basic = json!({"model":"m","prompt":"sample","size":"auto","quality":"high","n":2});
        let generated = request(Operation::Generate, basic.clone());
        let sdk = encode(&generated).await.unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&sdk).unwrap(), basic);
        let (_, sent) = generated.official_http_body().await.unwrap();
        assert_eq!(sent.as_ref(), sdk);
        for body in [
            json!({"model":"m","prompt":"edit","stream":true,"user":"private","metadata":{"tag":"private"}}),
            json!({"model":"m","prompt":"edit","mask":{"image_url":"mask","user":"private"}}),
            json!({"model":"m","prompt":"edit","images":[{"image_url":"image","future_field":true,"device_id":"private"}]}),
        ] {
            let edit = request(Operation::Edit, body);
            assert!(encode(&edit).await.is_none());
            let (_, sent) = edit.official_http_body().await.unwrap();
            let actual: Value = serde_json::from_slice(&sent).unwrap();
            assert!(!actual.to_string().contains("private"));
            assert!(
                actual["stream"] == true
                    || actual["images"][0]["future_field"] == true
                    || actual["mask"]["image_url"] == "mask"
            );
        }
    }
}
