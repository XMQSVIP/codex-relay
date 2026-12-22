//! Inline media only; callers cannot name host files or fetch URLs.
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

/// Validate the whole Base64 stream without keeping a second copy of a recording.
/// The model decodes the audio. We only check the container signature here.
pub(crate) fn inline_audio(url: &str) -> Result<usize> {
    use std::io::Read;
    let invalid = || {
        Error::new(
            "INVALID_INPUT",
            "音频须为有效的 data:audio/...;base64,...，且文件头与音频格式一致。",
        )
    };
    let (mime, data) = url.split_once(";base64,").ok_or_else(invalid)?;
    let mut decoded = base64::read::DecoderReader::new(data.as_bytes(), &STANDARD);
    let mut head = [0; 12];
    decoded.read_exact(&mut head).map_err(|_| invalid())?;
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
        return Err(invalid());
    }
    let rest = std::io::copy(&mut decoded, &mut std::io::sink()).map_err(|_| invalid())?;
    if rest == 0 {
        return Err(invalid());
    }
    Ok(head.len() + rest as usize)
}

fn validate_inline(url: &str, bounded: bool) -> Result<usize> {
    let invalid = || {
        Error::new(
            "INVALID_INPUT",
            "图片须为 PNG/JPEG/WebP 的 base64 data URL。不接受文件路径或远程 URL。",
        )
    };
    let (mime, data) = url.split_once(";base64,").ok_or_else(invalid)?;
    if !["data:image/png", "data:image/jpeg", "data:image/webp"].contains(&mime) {
        return Err(invalid());
    }
    // The same inline image is checked at admission, normalization, history
    // accounting and prefix verification. Cache successful validations only,
    // keyed by the entire data URL including MIME. Never retain image data.
    use sha2::{Digest, Sha256};
    use std::sync::Mutex;
    static VALID: Mutex<std::collections::VecDeque<([u8; 32], usize)>> =
        Mutex::new(std::collections::VecDeque::new());
    let hash: [u8; 32] = Sha256::new()
        .chain_update([bounded as u8])
        .chain_update(url.as_bytes())
        .finalize()
        .into();
    if let Ok(entries) = VALID.lock()
        && let Some((_, bytes)) = entries.iter().find(|(key, _)| *key == hash)
    {
        return Ok(*bytes);
    }
    let bytes = STANDARD.decode(data).map_err(|_| invalid())?;
    let valid = match mime {
        "data:image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "data:image/jpeg" => bytes.starts_with(&[0xff, 0xd8, 0xff]),
        _ => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
    };
    if !valid {
        return Err(invalid());
    }
    let mut reader = image::ImageReader::new(std::io::Cursor::new(&bytes));
    reader.set_format(match mime {
        "data:image/png" => image::ImageFormat::Png,
        "data:image/jpeg" => image::ImageFormat::Jpeg,
        _ => image::ImageFormat::WebP,
    });
    // Responses uses the decoder's own allocation safeguards. Other APIs
    // retain the existing stricter limits, including on validation cache hits.
    if bounded {
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(64 * 1024 * 1024);
        limits.max_image_width = Some(8192);
        limits.max_image_height = Some(8192);
        reader.limits(limits);
    }
    reader.decode().map_err(|_| invalid())?;
    if let Ok(mut entries) = VALID.lock() {
        if entries.len() == 64 {
            entries.pop_front();
        }
        entries.push_back((hash, bytes.len()));
    }
    Ok(bytes.len())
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
