//! Short-lived, caller-owned attachments. No provider credentials or host paths.
//! Resolve local IDs before routing, so existing media policies and limits still apply.
use crate::{
    admin::AdminState,
    client_api::client_error,
    error::{Error, Result},
    operations::ClientAccess,
    responses::RequestLimit,
};
use axum::{
    Json,
    extract::{Extension, Path, Request, State},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;

const PREFIX: &str = "file-relay-";
const TTL: Duration = Duration::from_secs(3600);
const MIB: usize = 1024 * 1024;
struct File {
    _expiry: tokio_util::sync::DropGuard,
    owner: (Uuid, Uuid),
    expires: Instant,
    image: bool,
    url: Arc<str>,
    metadata: Value,
}
#[derive(Default)]
pub(crate) struct Files(Mutex<HashMap<String, File>>);
fn missing() -> Error {
    Error::new(
        "FILE_NOT_FOUND",
        "附件不存在、已过期或不属于当前密钥和分组。",
    )
}
fn invalid() -> Error {
    Error::new(
        "INVALID_INPUT",
        "请以 multipart/form-data 上传一个受支持的图片或音频文件。",
    )
}
fn owner(a: &ClientAccess) -> (Uuid, Uuid) {
    (a.key_id, a.group_id)
}

fn media_url(name: &str, mime: &str, bytes: &[u8]) -> Result<(bool, String)> {
    let mime = match mime {
        "" | "application/octet-stream" => match name
            .rsplit('.')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "jpg" | "jpeg" => "image/jpeg",
            "png" => "image/png",
            "webp" => "image/webp",
            "wav" => "audio/wav",
            "mp3" => "audio/mpeg",
            "m4a" => "audio/mp4",
            "ogg" | "opus" => "audio/ogg",
            "webm" => "audio/webm",
            "flac" => "audio/flac",
            "aac" => "audio/aac",
            _ => return Err(invalid()),
        },
        m => m,
    };
    let url = format!("data:{mime};base64,{}", STANDARD.encode(bytes));
    let image = mime.starts_with("image/");
    if image {
        crate::media::inline_image(&url)?;
    } else {
        crate::media::inline_audio(&url)?;
    }
    Ok((image, url))
}
async fn read_upload(request: Request) -> Result<(String, String, Vec<u8>, String)> {
    let content = request
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(invalid)?;
    let boundary = multer::parse_boundary(content).map_err(|_| invalid())?;
    let bytes = axum::body::to_bytes(request.into_body(), crate::media::MEDIA_LIMIT + 65536)
        .await
        .map_err(|_| Error::new("PAYLOAD_TOO_LARGE", "附件最多 16 MiB。"))?;
    let mut form = multer::Multipart::new(
        futures_util::stream::once(async move { Ok::<_, std::io::Error>(bytes) }),
        boundary,
    );
    let mut upload = None;
    let mut purpose = None;
    while let Some(field) = form.next_field().await.map_err(|_| invalid())? {
        match field.name() {
            Some("file") if upload.is_none() => {
                let name = field
                    .file_name()
                    .unwrap_or("attachment")
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(255)
                    .collect::<String>();
                let mime = field
                    .content_type()
                    .map(|m| m.essence_str().to_ascii_lowercase())
                    .unwrap_or_default();
                let data = field.bytes().await.map_err(|_| invalid())?;
                if data.len() > crate::media::MEDIA_LIMIT {
                    return Err(Error::new("PAYLOAD_TOO_LARGE", "附件最多 16 MiB。"));
                }
                upload = Some((name, mime, data.to_vec()));
            }
            Some("purpose") if purpose.is_none() => {
                let value = field.text().await.map_err(|_| invalid())?;
                if !matches!(value.as_str(), "user_data" | "vision") {
                    return Err(invalid());
                }
                purpose = Some(value);
            }
            _ => return Err(invalid()),
        }
    }
    let (name, mime, bytes) = upload.ok_or_else(invalid)?;
    Ok((
        name,
        mime,
        bytes,
        purpose.unwrap_or_else(|| "user_data".into()),
    ))
}
pub(crate) async fn upload(
    State(state): State<Arc<AdminState>>,
    Extension(access): Extension<ClientAccess>,
    request: Request,
) -> Response {
    store(&state, &access, request)
        .await
        .map(IntoResponse::into_response)
        .unwrap_or_else(client_error)
}

async fn store(state: &AdminState, access: &ClientAccess, request: Request) -> Result<Json<Value>> {
    static UPLOADS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let _slot = UPLOADS
        .try_acquire()
        .map_err(|_| Error::new("BUSY", "附件上传繁忙，请稍后重试。"))?;
    let (name, mime, bytes, purpose) = read_upload(request).await?;
    let size = bytes.len();
    let filename = name.clone();
    let (image, url) = tokio::task::spawn_blocking(move || media_url(&name, &mime, &bytes))
        .await
        .map_err(|_| invalid())??;
    state.operations.check_steering_access(access, None)?;
    let id = format!("{PREFIX}{}", Uuid::new_v4().simple());
    let now = crate::now_ms() / 1000;
    let metadata = json!({"object":"file","id":id,"bytes":size,"purpose":purpose,"created_at":now,"expires_at":now+TTL.as_secs(),"status":"processed","filename":filename});
    let expiry = state.shutdown.child_token();
    let file = File {
        _expiry: expiry.clone().drop_guard(),
        owner: owner(access),
        expires: Instant::now() + TTL,
        image,
        url: url.into(),
        metadata: metadata.clone(),
    };
    let mut files = state.files.0.lock().unwrap();
    files.retain(|_, f| f.expires > Instant::now());
    let mine = files.values().filter(|f| f.owner.0 == access.key_id);
    if files.len() >= 512
        || mine.clone().count() >= 64
        || mine.map(|f| f.url.len()).sum::<usize>() + file.url.len() > 48 * MIB
        || files.values().map(|f| f.url.len()).sum::<usize>() + file.url.len() > 128 * MIB
    {
        return Err(Error::new(
            "RESPONSE_STORAGE_FULL",
            "附件缓存已满，请先删除不再使用的附件。",
        ));
    }
    files.insert(id.clone(), file);
    drop(files);
    let weak = Arc::downgrade(&state.files);

    state.tasks.spawn(async move {
        tokio::select! {
            _=expiry.cancelled()=>{},
            _=tokio::time::sleep(TTL)=>{
                if let Some(files)=weak.upgrade(){
                    files.0.lock().unwrap().remove(&id);
                }
            }
        }
    });
    Ok(Json(metadata))
}
pub(crate) async fn metadata(
    State(state): State<Arc<AdminState>>,
    Extension(access): Extension<ClientAccess>,
    Path(id): Path<String>,
    method: axum::http::Method,
) -> Response {
    let mut files = state.files.0.lock().unwrap();
    let Some(file) = files
        .get(&id)
        .filter(|f| f.owner == owner(&access) && f.expires > Instant::now())
    else {
        return client_error(missing());
    };
    if method == axum::http::Method::DELETE {
        files.remove(&id);
        Json(json!({"object":"file","deleted":true,"id":id})).into_response()
    } else {
        Json(file.metadata.clone()).into_response()
    }
}
fn parts(item: &Value) -> Option<&'static str> {
    match item.get("type").and_then(Value::as_str) {
        None | Some("message") => Some("content"),
        Some("function_call_output" | "custom_tool_call_output") => Some("output"),
        _ => None,
    }
}
fn local_id(part: &Value) -> Option<&str> {
    part.get("file_id")?
        .as_str()
        .filter(|id| id.starts_with(PREFIX))
}
pub(crate) fn references(body: &Value) -> bool {
    body["input"].as_array().into_iter().flatten().any(|item| {
        parts(item)
            .and_then(|k| item[k].as_array())
            .is_some_and(|a| a.iter().any(|p| local_id(p).is_some()))
    })
}
impl Files {
    fn lookup(&self, access: &ClientAccess, id: &str, image: bool) -> Result<Arc<str>> {
        let files = self.0.lock().unwrap();
        let file = files
            .get(id)
            .filter(|f| f.owner == owner(access) && f.expires > Instant::now())
            .ok_or_else(missing)?;
        if file.image != image {
            return Err(invalid());
        }
        Ok(file.url.clone())
    }
    pub(crate) fn resolve(
        &self,
        access: &ClientAccess,
        body: &mut Value,
        limit: &RequestLimit,
    ) -> Result<()> {
        if !references(body) {
            return Ok(());
        }
        let mut size = crate::media::json_size(body)?;
        let mut replacements = Vec::new();
        for item in body
            .get_mut("input")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            let Some(field) = parts(item) else {
                continue;
            };
            for part in item
                .get_mut(field)
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
            {
                let Some(id) = local_id(part) else {
                    continue;
                };
                let key = match part["type"].as_str() {
                    Some("input_image") => "image_url",
                    Some("input_audio") => "audio_url",
                    _ => return Err(invalid()),
                };
                if part.get("image_url").is_some() || part.get("audio_url").is_some() {
                    return Err(invalid());
                }
                let url = self.lookup(access, id, key == "image_url")?;
                size = size
                    .saturating_sub(id.len() + 7)
                    .saturating_add(url.len() + key.len());
                limit.check(size as u64)?;
                replacements.push((part, key, url));
            }
        }
        for (part, key, url) in replacements {
            part.as_object_mut().unwrap().remove("file_id");
            part[key] = Value::String(url.to_string());
        }
        Ok(())
    }
    pub(crate) fn native(&self, access: &ClientAccess, msg: &mut Value) -> Result<()> {
        if !matches!(
            msg["method"].as_str(),
            Some("turn/start" | "turn/steer" | "thread/queue/add" | "thread/queue/update")
        ) {
            return Ok(());
        }
        let mut bytes = crate::media::json_size(msg)?;
        if msg["method"] == "turn/start"
            && let Some(output) = msg
                .pointer_mut("/params/toolOutput/output")
                .and_then(Value::as_array_mut)
        {
            for part in output {
                if let Some(id) = local_id(part) {
                    if !matches!(part["type"].as_str(), Some("input_image" | "input_audio"))
                        || part.get("audio_url").is_some()
                        || part.get("image_url").is_some()
                    {
                        return Err(invalid());
                    }
                    let image = part["type"] == "input_image";
                    let url = self.lookup(access, id, image)?;
                    bytes += url.len();
                    if bytes > crate::media::BODY_LIMIT {
                        return Err(Error::new("PAYLOAD_TOO_LARGE", "附件超限。"));
                    }
                    part.as_object_mut().unwrap().remove("file_id");
                    part[if image { "image_url" } else { "audio_url" }] =
                        Value::String(url.to_string());
                }
            }
        }
        for part in msg
            .get_mut("params")
            .and_then(|p| p.get_mut("input"))
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            if let Some(id) = part["fileId"].as_str() {
                if part["type"] != "audio" && part["type"] != "image" || part.get("url").is_some() {
                    return Err(invalid());
                }
                let url = self.lookup(access, id, part["type"] == "image")?;
                bytes += url.len();
                if bytes > crate::media::BODY_LIMIT {
                    return Err(Error::new("PAYLOAD_TOO_LARGE", "附件超限。"));
                }
                part.as_object_mut().unwrap().remove("fileId");
                part["url"] = Value::String(url.to_string());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn references_require_ownership_type_lifetime_and_expanded_budget() {
        let files = Files::default();
        let access = ClientAccess {
            key_id: Uuid::new_v4(),
            group_id: Uuid::new_v4(),
            fast_mode: false,
            alternatives: vec![],
            group_models: vec![],
            denied_models: vec![],
            models: vec![],
        };
        let id = "file-relay-test";
        files.0.lock().unwrap().insert(
            id.into(),
            File {
                owner: owner(&access),
                expires: Instant::now() + TTL,
                image: false,
                url: "a".repeat(600_000).into(),
                metadata: json!({}),
                _expiry: tokio_util::sync::CancellationToken::new().drop_guard(),
            },
        );
        let mut body = json!({"input":[{"role":"user","content":[{"type":"input_audio","file_id":id}]},{"type":"function_call_output","name":"clock","output":[{"type":"input_audio","file_id":id}]}]});
        let original = body.clone();
        let limit = crate::responses::RequestMemory::default().begin(1);
        assert_eq!(
            files.resolve(&access, &mut body, &limit).unwrap_err().code,
            "PAYLOAD_TOO_LARGE"
        );
        assert_eq!(body, original);
        let other = ClientAccess {
            group_id: Uuid::new_v4(),
            ..access.clone()
        };
        assert!(files.lookup(&other, id, false).is_err());
        assert!(files.lookup(&access, id, true).is_err());
        files
            .resolve(
                &access,
                &mut body,
                &crate::responses::RequestMemory::default().begin(2),
            )
            .unwrap();
        assert_eq!(
            body["input"][1]["output"][0]["audio_url"]
                .as_str()
                .unwrap()
                .len(),
            600_000
        );
        assert!(!references(&body));
        files.0.lock().unwrap().get_mut(id).unwrap().expires = Instant::now();
        assert!(files.lookup(&access, id, false).is_err());
    }
}
