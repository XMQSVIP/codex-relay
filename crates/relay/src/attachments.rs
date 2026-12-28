//! Short-lived, caller-owned attachments. No provider credentials or host paths.
//! Resolve local IDs before routing, so existing media policies and limits still apply.
mod desktop;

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
#[cfg(test)]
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
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Image,
    Audio,
    Text,
}
struct File {
    _expiry: tokio_util::sync::DropGuard,
    owner: (Uuid, Uuid),
    expires: Instant,
    kind: Kind,
    content: Arc<str>,
    encoded_len: usize,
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
        "请以 multipart/form-data 上传受支持的图片、音频、UTF-8 文本、PDF、DOCX 或 XLSX 文件。",
    )
}
fn owner(a: &ClientAccess) -> (Uuid, Uuid) {
    (a.key_id, a.group_id)
}

fn content(name: &str, mime: &str, bytes: &[u8]) -> Result<(Kind, String)> {
    const TEXT_EXTENSIONS: &[&str] = &[
        "txt", "md", "markdown", "csv", "tsv", "json", "jsonl", "xml", "yaml", "yml", "toml",
        "log", "py", "rs", "java", "js", "jsx", "ts", "tsx", "go", "c", "cpp", "h", "sh", "sql",
        "html", "css",
    ];
    let extension = name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    let unknown = matches!(mime, "" | "application/octet-stream");
    if mime.starts_with("text/")
        || matches!(
            mime,
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/yaml"
                | "application/toml"
        )
        || (unknown && TEXT_EXTENSIONS.contains(&extension.as_str()))
    {
        let text = std::str::from_utf8(bytes)
            .map_err(|_| invalid())?
            .trim_start_matches('\u{feff}');
        if text.trim().is_empty() || text.contains('\0') || text.starts_with("%PDF-") {
            return Err(invalid());
        }
        return Ok((Kind::Text, text.to_owned()));
    }
    let mime = match mime {
        "" | "application/octet-stream" => match extension.as_str() {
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
    let url = crate::media::upload_url(mime, bytes)?;
    let image = mime.starts_with("image/");
    Ok((if image { Kind::Image } else { Kind::Audio }, url))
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
    let (mime, bytes) = if let Some(format) = crate::documents::format(&name, &mime) {
        if purpose != "user_data" {
            return Err(invalid());
        }
        let text = tokio::select! {
            _ = state.shutdown.cancelled() => return Err(invalid()),
            result = crate::documents::convert(format, &bytes) => result?,
        };
        ("text/plain".to_owned(), text)
    } else {
        (mime, bytes)
    };
    let (kind, content, encoded_len) = tokio::task::spawn_blocking(move || {
        let (kind, value) = content(&name, &mime, &bytes)?;
        let encoded_len = if kind == Kind::Text {
            crate::media::json_size(&value)? - 2
        } else {
            value.len()
        };
        Ok::<_, Error>((kind, value, encoded_len))
    })
    .await
    .map_err(|_| invalid())??;
    if kind == Kind::Text && purpose != "user_data" {
        return Err(invalid());
    }
    state.operations.check_steering_access(access, None)?;
    let id = format!("{PREFIX}{}", Uuid::new_v4().simple());
    let now = crate::now_ms() / 1000;
    let metadata = json!({"object":"file","id":id,"bytes":size,"purpose":purpose,"created_at":now,"expires_at":now+TTL.as_secs(),"status":"processed","filename":filename});
    let expiry = state.shutdown.child_token();
    let file = File {
        _expiry: expiry.clone().drop_guard(),
        owner: owner(access),
        expires: Instant::now() + TTL,
        kind,
        content: content.into(),
        encoded_len,
        metadata: metadata.clone(),
    };
    let mut files = state.files.0.lock().unwrap();
    files.retain(|_, f| f.expires > Instant::now());
    let mine = files.values().filter(|f| f.owner.0 == access.key_id);
    if files.len() >= 512
        || mine.clone().count() >= 64
        || mine.map(|f| f.content.len()).sum::<usize>() + file.content.len() > 48 * MIB
        || files.values().map(|f| f.content.len()).sum::<usize>() + file.content.len() > 128 * MIB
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
    fn lookup(&self, access: &ClientAccess, id: &str, kind: Kind) -> Result<(Arc<str>, usize)> {
        let files = self.0.lock().unwrap();
        let file = files
            .get(id)
            .filter(|f| f.owner == owner(access) && f.expires > Instant::now())
            .ok_or_else(missing)?;
        if file.kind != kind {
            return Err(invalid());
        }
        Ok((file.content.clone(), file.encoded_len))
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
        let mut contexts = Vec::new();
        for (index, item) in body
            .get_mut("input")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
            .enumerate()
        {
            let Some(field) = parts(item) else {
                continue;
            };
            let user = field == "content" && item["role"] == "user";
            let Some(parts) = item.get_mut(field).and_then(Value::as_array_mut) else {
                continue;
            };
            let mut context = desktop::Context::new(parts);
            for part in parts {
                let Some(id) = local_id(part) else {
                    continue;
                };
                let (kind, key) = match part["type"].as_str() {
                    Some("input_image") => (Kind::Image, "image_url"),
                    Some("input_audio") => (Kind::Audio, "audio_url"),
                    Some("input_file")
                        if (user || field == "output")
                            && part.as_object().is_some_and(|m| m.len() == 2) =>
                    {
                        (Kind::Text, "text")
                    }
                    _ => return Err(invalid()),
                };
                if part.get("image_url").is_some() || part.get("audio_url").is_some() {
                    return Err(invalid());
                }
                let (content, encoded_len) = self.lookup(access, id, kind)?;
                // input_file and input_text have the same serialized length. Account
                // for escaping before allocating even the first expanded copy.
                size = size
                    .saturating_sub(id.len() + "file_id".len())
                    .saturating_add(encoded_len + key.len());
                limit.check(size as u64)?;
                if user && kind == Kind::Text {
                    size = size.saturating_add(context.push(content)?);
                    limit.check(size as u64)?;
                } else {
                    replacements.push((part, key, content));
                }
            }
            if !context.is_empty() {
                contexts.push((index, context));
            }
        }
        for (part, key, content) in replacements {
            part.as_object_mut().unwrap().remove("file_id");
            if key == "text" {
                part["type"] = json!("input_text");
            }
            part[key] = Value::String(content.to_string());
        }
        for (index, context) in contexts {
            context.apply(body["input"][index]["content"].as_array_mut().unwrap());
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
                    let (url, _) =
                        self.lookup(access, id, if image { Kind::Image } else { Kind::Audio })?;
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
                let (url, _) = self.lookup(
                    access,
                    id,
                    if part["type"] == "image" {
                        Kind::Image
                    } else {
                        Kind::Audio
                    },
                )?;
                bytes += url.len();
                if bytes > crate::media::BODY_LIMIT {
                    return Err(Error::new("PAYLOAD_TOO_LARGE", "附件超限。"));
                }
                part.as_object_mut().unwrap().remove("fileId");
                part["url"] = Value::String(url.to_string());
            }
        }
        if msg["method"] == "turn/start" {
            crate::media::codex_audio_parts(msg.pointer_mut("/params/toolOutput/output"))?;
        }
        crate::media::codex_audio_parts(msg.pointer_mut("/params/input"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_access() -> ClientAccess {
        ClientAccess {
            key_id: Uuid::new_v4(),
            group_id: Uuid::new_v4(),
            fast_mode: false,
            alternatives: vec![],
            group_models: vec![],
            denied_models: vec![],
            models: vec![],
        }
    }

    #[test]
    fn native_normalizes_owned_audio_and_checks_tool_containers() {
        let files = Files::default();
        let access = test_access();
        let id = "file-relay-audio";
        let opus = format!(
            "data:audio/opus;base64,{}",
            STANDARD.encode(b"OggS1234567890")
        );
        files.0.lock().unwrap().insert(
            id.into(),
            File {
                owner: owner(&access),
                expires: Instant::now() + TTL,
                kind: Kind::Audio,
                encoded_len: opus.len(),
                content: opus.clone().into(),
                metadata: json!({}),
                _expiry: tokio_util::sync::CancellationToken::new().drop_guard(),
            },
        );
        for method in [
            "turn/start",
            "turn/steer",
            "thread/queue/add",
            "thread/queue/update",
        ] {
            let mut msg =
                json!({"method":method,"params":{"input":[{"type":"audio","fileId":id}]}});
            assert_eq!(
                files.native(&test_access(), &mut msg).unwrap_err().code,
                "FILE_NOT_FOUND"
            );
            files.native(&access, &mut msg).unwrap();
            assert_eq!(
                msg["params"]["input"][0],
                json!({"type":"audio","url":opus.replace("audio/opus","audio/ogg")})
            );
        }
        let mut bad = json!({"method":"turn/start","params":{"toolOutput":{"output":[{"type":"input_audio","audio_url":"data:audio/flac;base64,AA=="}]}}});
        assert_eq!(
            files.native(&access, &mut bad).unwrap_err().code,
            "INVALID_INPUT"
        );
    }

    #[test]
    fn text_attachments_are_user_content_and_escaping_counts_against_the_budget() {
        let (kind, source) = content(
            "notes.MD",
            "application/octet-stream",
            b"\xef\xbb\xbf# title",
        )
        .unwrap();
        assert!(kind == Kind::Text && source == "# title");
        for bytes in [b"\0binary".as_slice(), b"%PDF-1.4", b"\xff", b" "] {
            assert!(content("notes.txt", "text/plain", bytes).is_err());
        }
        let files = Files::default();
        let access = test_access();
        let id = "file-relay-document";
        let text = "\"".repeat(550_000);
        files.0.lock().unwrap().insert(
            id.into(),
            File {
                owner: owner(&access),
                expires: Instant::now() + TTL,
                kind,
                encoded_len: crate::media::json_size(&text).unwrap() - 2,
                content: text.into(),
                metadata: json!({}),
                _expiry: tokio_util::sync::CancellationToken::new().drop_guard(),
            },
        );
        let memory = crate::responses::RequestMemory::default();
        let part = json!({"type":"input_file","file_id":id});
        let mut body = json!({"input":[{"type":"custom_tool_call_output","output":[part]}]});
        assert_eq!(
            files
                .resolve(&access, &mut body, &memory.begin(1))
                .unwrap_err()
                .code,
            "PAYLOAD_TOO_LARGE"
        );
        assert!(references(&body));
        files.resolve(&access, &mut body, &memory.begin(2)).unwrap();
        assert_eq!(body["input"][0]["output"][0]["type"], "input_text");
        assert_eq!(
            body["input"][0]["output"][0]["text"]
                .as_str()
                .unwrap()
                .len(),
            550_000
        );
        for item in [
            json!({"role":"developer","content":[part]}),
            json!({"role":"user","content":[{"type":"input_file","file_id":id,"file_url":"external"}]}),
            json!({"role":"user","content":[{"type":"input_audio","file_id":id}]}),
        ] {
            let mut body = json!({"input":[item]});
            assert!(files.resolve(&access, &mut body, &memory.begin(2)).is_err());
        }
    }

    #[test]
    fn desktop_context_is_scoped_to_owned_user_documents_and_expanded_once() {
        let files = Files::default();
        let access = test_access();
        let id = "file-relay-private";
        let store = |text: &str| {
            files.0.lock().unwrap().insert(
                id.into(),
                File {
                    owner: owner(&access),
                    expires: Instant::now() + TTL,
                    kind: Kind::Text,
                    encoded_len: crate::media::json_size(text).unwrap() - 2,
                    content: text.into(),
                    metadata: json!({"filename":"secret-name.pdf"}),
                    _expiry: tokio_util::sync::CancellationToken::new().drop_guard(),
                },
            );
        };
        let limit = crate::responses::RequestMemory::default().begin(1);
        let doc = json!({"type":"input_file","file_id":id});
        let prompt = json!({"type":"input_text","text":"Compare attachments"});
        let image = json!({"type":"input_image","image_url":"data:image/png;base64,placeholder"});
        let desktop = json!({"role":"user","content":[{"type":"input_text","text":"# Files mentioned by the user:\n## My request:\nOriginal"}]});
        let mut body = json!({"input":[desktop,{"role":"user","content":[prompt,doc,image,doc]},
            {"type":"function_call_output","output":[doc]}]});
        let original = body.clone();
        // The raw expanded content fits. Prefixes for the quoted lines do not.
        store(&"a\n".repeat(90_000));
        assert_eq!(
            files.resolve(&access, &mut body, &limit).unwrap_err().code,
            "PAYLOAD_TOO_LARGE"
        );
        assert_eq!(body, original);
        store("A\n## My request:\nB");
        files.resolve(&access, &mut body, &limit).unwrap();
        let content = &body["input"][1]["content"];
        assert_eq!(body["input"][0], desktop);
        assert!(
            content[0]["text"]
                .as_str()
                .unwrap()
                .starts_with("# Files mentioned by the user:")
        );
        assert!(
            content[1]["text"]
                .as_str()
                .unwrap()
                .ends_with("\n## My request:\n")
        );
        assert_eq!(content[2], prompt);
        assert_eq!(content[3], image);
        assert_eq!(
            body["input"][2]["output"][0],
            json!({"type":"input_text","text":"A\n## My request:\nB"})
        );
        assert!(!body.to_string().contains("secret-name"));
        assert!(!body.to_string().contains(id));
        let expanded = body.clone();
        files.resolve(&access, &mut body, &limit).unwrap();
        assert_eq!(body, expanded);
    }

    #[test]
    fn references_require_ownership_type_lifetime_and_expanded_budget() {
        let files = Files::default();
        let access = test_access();
        let id = "file-relay-test";
        files.0.lock().unwrap().insert(
            id.into(),
            File {
                owner: owner(&access),
                expires: Instant::now() + TTL,
                kind: Kind::Audio,
                content: "a".repeat(600_000).into(),
                encoded_len: 600_000,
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
        assert!(files.lookup(&other, id, Kind::Audio).is_err());
        assert!(files.lookup(&access, id, Kind::Image).is_err());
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
        assert!(files.lookup(&access, id, Kind::Audio).is_err());
    }
}
