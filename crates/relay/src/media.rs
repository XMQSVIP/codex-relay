//! Inline media only; callers cannot name host files or fetch URLs.
pub(crate) mod verified;

use crate::error::{Error, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::Value;
pub const BODY_LIMIT: usize = 32 * 1024 * 1024;
pub const MEDIA_LIMIT: usize = 16 * 1024 * 1024;
pub const IMAGE_LIMIT: usize = 4 * 1024 * 1024;
pub const IMAGE_COUNT: usize = 32;
pub const HISTORY_COUNT: usize = 16_384;
pub const TOOL_COUNT: usize = 1_024;
pub fn inline_image(url: &str) -> Result<usize> {
    if url
        .split_once(";base64,")
        .is_some_and(|(_, data)| data.len() > IMAGE_LIMIT.div_ceil(3) * 4)
    {
        return Err(Error::new("INVALID_INPUT", "单张图片超过 4 MiB。"));
    }
    let size = validate_inline(url, true)?;
    if size > IMAGE_LIMIT {
        return Err(Error::new("INVALID_INPUT", "单张图片超过 4 MiB。"));
    }
    Ok(size)
}

pub(crate) fn response_image(url: &str) -> Result<usize> {
    validate_inline(url, false)
}

/// The desktop audio picker and codex-utils-audio accept the same five
/// containers. An unsupported recording can become a text placeholder in
/// app-server. Reject it before a turn instead. Leave provider passthrough
/// and the unscoped upload cache alone; they may also serve other backends.
pub(crate) fn codex_audio_parts(parts: Option<&mut Value>) -> Result<()> {
    for part in parts.and_then(Value::as_array_mut).into_iter().flatten() {
        let field = match part["type"].as_str() {
            Some("input_audio") => "audio_url",
            Some("audio") => "url",
            Some("inputAudio") => "audioUrl",
            _ => continue,
        };
        let Some(Value::String(url)) = part.get_mut(field) else {
            continue;
        };
        // inline_audio still checks the OggS header and the entire payload.
        if url.starts_with("data:audio/opus;base64,") {
            url.replace_range(.."data:audio/opus".len(), "data:audio/ogg");
        } else if matches!(
            url.split_once(';').map(|(mime, _)| mime),
            Some("data:audio/flac" | "data:audio/x-flac" | "data:audio/aac")
        ) {
            return Err(Error::new(
                "INVALID_INPUT",
                "Codex 音频仅支持 WAV、MP3、M4A、Ogg 和 WebM，请先转换 FLAC 或裸 AAC。",
            ));
        }
    }
    Ok(())
}

fn invalid_audio() -> Error {
    Error::new(
        "INVALID_INPUT",
        "音频须为有效的 data:audio/...;base64,...，且文件头与音频格式一致。",
    )
}

/// Check every Base64 character, but decode only the signature and the last
/// quartet (including canonical padding bits). Audio decoding belongs to Codex.
pub(crate) fn inline_audio(url: &str) -> Result<usize> {
    let (mime, data) = url.split_once(";base64,").ok_or_else(invalid_audio)?;
    let hash = verified::key(url);
    if let Some(bytes) = verified::AUDIO.get(&hash) {
        return Ok(bytes);
    }
    let data = data.as_bytes();
    if data.len() < 20 || data.len() % 4 != 0 {
        return Err(invalid_audio());
    }
    let (body, tail) = data.split_at(data.len() - 4);
    let mut head = [0; 12];
    if STANDARD.decode_slice(&body[..16], &mut head).ok() != Some(head.len()) {
        return Err(invalid_audio());
    }
    check_audio_header(mime, &head)?;
    if !body[16..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
    {
        return Err(invalid_audio());
    }
    let rest = STANDARD
        .decode_slice(tail, &mut [0; 3])
        .map_err(|_| invalid_audio())?;
    let bytes = body.len() / 4 * 3 + rest;
    verified::AUDIO.insert(hash, bytes);
    Ok(bytes)
}

fn check_audio_header(mime: &str, head: &[u8]) -> Result<()> {
    let head = head.get(..12).ok_or_else(invalid_audio)?;
    let valid = match mime {
        "data:audio/wav" | "data:audio/wave" | "data:audio/x-wav" | "data:audio/vnd.wave" => {
            matches!(&head[..4], b"RIFF" | b"RF64") && &head[8..] == b"WAVE"
        }
        "data:audio/mpeg" | "data:audio/mp3" => {
            head.starts_with(b"ID3") || (head[0] == 0xff && head[1] & 0xe0 == 0xe0)
        }
        "data:audio/mp4" | "data:audio/m4a" | "data:audio/x-m4a" => &head[4..8] == b"ftyp",
        "data:audio/ogg" | "data:audio/opus" => head.starts_with(b"OggS"),
        "data:audio/webm" => head.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]),
        "data:audio/flac" | "data:audio/x-flac" => head.starts_with(b"fLaC"),
        "data:audio/aac" => head.starts_with(b"ID3") || (head[0] == 0xff && head[1] & 0xf6 == 0xf0),
        _ => false,
    };
    if !valid {
        return Err(invalid_audio());
    }
    Ok(())
}

fn invalid_image() -> Error {
    Error::new(
        "INVALID_INPUT",
        "图片须为 PNG/JPEG/WebP 的 base64 data URL。不接受文件路径或远程 URL。",
    )
}

fn image_format(mime: &str) -> Result<image::ImageFormat> {
    match mime {
        "data:image/png" => Ok(image::ImageFormat::Png),
        "data:image/jpeg" => Ok(image::ImageFormat::Jpeg),
        "data:image/webp" => Ok(image::ImageFormat::WebP),
        _ => Err(invalid_image()),
    }
}

fn validate_inline(url: &str, bounded: bool) -> Result<usize> {
    let (mime, data) = url.split_once(";base64,").ok_or_else(invalid_image)?;
    let format = image_format(mime)?;
    let hash = verified::key(url);
    let checks = if bounded {
        &verified::STRICT_IMAGES
    } else {
        &verified::IMAGES
    };
    if let Some((bytes, _, _)) = checks.get(&hash) {
        return Ok(bytes);
    }
    let bytes = STANDARD.decode(data).map_err(|_| invalid_image())?;
    check_image(&bytes, format, bounded, hash)
}

fn check_image(
    bytes: &[u8],
    format: image::ImageFormat,
    bounded: bool,
    hash: verified::Key,
) -> Result<usize> {
    if image::guess_format(bytes).ok() != Some(format) {
        return Err(invalid_image());
    }
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
    // Responses uses the decoder's own allocation safeguards. Other APIs
    // retain the existing stricter limits, including on validation cache hits.
    if bounded {
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(64 * 1024 * 1024);
        limits.max_image_width = Some(8192);
        limits.max_image_height = Some(8192);
        reader.limits(limits);
    }
    let decoded = reader.decode().map_err(|_| invalid_image())?;
    let info = (bytes.len(), format, (decoded.width(), decoded.height()));
    drop(decoded);
    if bounded {
        verified::STRICT_IMAGES.insert(hash, info);
    }
    verified::IMAGES.insert(hash, info);
    Ok(bytes.len())
}

/// Multipart already supplies the original bytes. Encode once and cache the
/// validation under exactly the URL we generated, never a caller's key.
pub(crate) fn upload_url(mime: &str, bytes: &[u8]) -> Result<String> {
    let mut url = format!("data:{mime}");
    let image = if mime.starts_with("image/") {
        if bytes.len() > IMAGE_LIMIT {
            return Err(Error::new("INVALID_INPUT", "单张图片超过 4 MiB。"));
        }
        Some(image_format(&url)?)
    } else {
        if bytes.len() <= 12 {
            return Err(invalid_audio());
        }
        check_audio_header(&url, bytes)?;
        None
    };
    url.push_str(";base64,");
    STANDARD.encode_string(bytes, &mut url);
    let hash = verified::key(&url);
    if let Some(format) = image {
        if verified::STRICT_IMAGES.get(&hash).is_none() {
            check_image(bytes, format, true, hash)?;
        }
    } else {
        verified::AUDIO.insert(hash, bytes.len());
    }
    Ok(url)
}

/// Count encoded bytes without allocating another full request buffer.
pub(crate) fn json_size(value: &(impl serde::Serialize + ?Sized)) -> Result<usize> {
    struct Size(usize);
    impl std::io::Write for Size {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(buf.len());
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut size = Size(0);
    serde_json::to_writer(&mut size, value)?;
    Ok(size.0)
}
pub fn budget(value: &Value, text_limit: usize) -> Result<bool> {
    Ok(measure(value, std::iter::once(value), text_limit, MEDIA_LIMIT)?.0)
}
pub(crate) fn input_budget(items: &[Value], text_limit: usize) -> Result<()> {
    measure(items, items, text_limit, MEDIA_LIMIT)?;
    Ok(())
}
/// A client video reference contains no media. Apply policy to the actual
/// returned frames and audio, including when rechecking a prior result.
pub(crate) fn video_media(output: &Value) -> (bool, bool) {
    (
        output["frames"]
            .as_array()
            .is_some_and(|frames| !frames.is_empty()),
        !output["audio"].is_null(),
    )
}
// Only inspect protocol content positions, never arbitrary tool schema properties.
pub(crate) fn history_has(history: &[Value], kind: &str) -> bool {
    history.iter().any(|item| {
        let parts = match item["type"].as_str() {
            Some("message") | None => &item["content"],
            Some("function_call_output" | "custom_tool_call_output") => &item["output"],
            Some("image_generation_call") => return kind == "input_image",
            Some("computer_call_output") => {
                return kind == "input_image" && item["output"]["type"] == "computer_screenshot";
            }
            Some("video_read_call_output") => {
                let (frames, audio) = video_media(&item["output"]);
                return match kind {
                    "input_image" => frames,
                    "input_audio" => audio,
                    _ => false,
                };
            }
            _ => return false,
        };
        parts
            .as_array()
            .is_some_and(|parts| parts.iter().any(|part| part["type"] == kind))
    })
}
fn measure<'a>(
    value: &(impl serde::Serialize + ?Sized),
    roots: impl IntoIterator<Item = &'a Value>,
    text_limit: usize,
    media_limit: usize,
) -> Result<(bool, usize)> {
    fn walk(v: &Value, media: &mut usize, count: &mut usize, text: &mut usize) -> Result<()> {
        match v {
            Value::Object(map) => {
                for (k, v) in map {
                    if (k == "url" && map.get("type").is_some_and(|t| t == "audio"))
                        || (k == "audio_url" && map.get("type").is_some_and(|t| t == "input_audio"))
                        || (k == "audioUrl" && map.get("type").is_some_and(|t| t == "inputAudio"))
                    {
                        *media += inline_audio(
                            v.as_str()
                                .ok_or_else(|| Error::new("INVALID_INPUT", "音频内容无效。"))?,
                        )?;
                    } else if (k == "image_url"
                        && map
                            .get("type")
                            .is_some_and(|t| t == "input_image" || t == "computer_screenshot"))
                        || (k == "url" && map.get("type").is_some_and(|t| t == "image"))
                        || (k == "imageUrl" && map.get("type").is_some_and(|t| t == "inputImage"))
                    {
                        *media += inline_image(
                            v.as_str()
                                .ok_or_else(|| Error::new("INVALID_INPUT", "图片内容无效。"))?,
                        )?;
                        *count += 1;
                    } else {
                        *text += k.len();
                        walk(v, media, count, text)?;
                    }
                }
            }
            Value::Array(a) => {
                for v in a {
                    walk(v, media, count, text)?;
                }
            }
            Value::String(s) => *text += s.len(),
            _ => {}
        }
        Ok(())
    }
    let (mut media, mut count, mut text) = (0, 0, 0);
    for root in roots {
        walk(root, &mut media, &mut count, &mut text)?;
    }
    let bytes = json_size(value)?;
    if media > media_limit || count > IMAGE_COUNT || text > text_limit || bytes > BODY_LIMIT {
        return Err(Error::new(
            "PAYLOAD_TOO_LARGE",
            &format!(
                "容量超限：正文/历史最多 32 MiB，图片最多 {IMAGE_COUNT} 张，图片和音频共 {} MiB（当前图片 {count} 张，媒体 {media} 字节，文本 {text} 字节）。",
                media_limit / (1024 * 1024)
            ),
        ));
    }
    Ok((count > 0, bytes))
}

pub fn generated_image(encoded: &str) -> Result<()> {
    let bytes = STANDARD
        .decode(encoded)
        .map_err(|_| Error::new("UPSTREAM_INVALID_RESPONSE", "原生图片不是有效 base64。"))?;
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| Error::new("UPSTREAM_INVALID_RESPONSE", "无法识别原生图片格式。"))?;
    if !matches!(
        reader.format(),
        Some(image::ImageFormat::Png | image::ImageFormat::Jpeg | image::ImageFormat::WebP)
    ) {
        return Err(Error::new(
            "UPSTREAM_INVALID_RESPONSE",
            "原生图片格式不支持。",
        ));
    }
    reader
        .decode()
        .map_err(|_| Error::new("UPSTREAM_INVALID_RESPONSE", "原生图片无法解码。"))?;
    Ok(())
}
pub fn validate_artifact(root: &std::path::Path, file: &std::path::Path) -> Result<()> {
    let root = std::fs::canonicalize(root)?;
    let file = std::fs::canonicalize(file)?;
    if !file.starts_with(root)
        || !file.is_file()
        || std::fs::metadata(file)?.len() > IMAGE_LIMIT as u64
    {
        return Err(Error::new(
            "MEDIA_ARTIFACT_SCOPE",
            "原生媒体不属于当前请求目录或超过容量上限。",
        ));
    }
    Ok(())
}
