//! Client video reads on app-server. The public ledger keeps typed video items.
//! Only the native projection uses a dynamic function and timestamped media.
//! A video_id is opaque: never resolve it as a path, URL or hosted file.
use super::{Request, invalid, request::keys};
use crate::error::{Error, Result};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};

const READ_FIELDS: &[&str] = &[
    "video_id",
    "start_seconds",
    "end_seconds",
    "modalities",
    "frames",
    "compression",
];

fn client(value: &Value) -> Result<()> {
    if value["execution"] != "client" {
        return Err(invalid(
            "原生视频读取仅支持 execution=client 和 video_id。请由客户端保留视频并回传所请求的片段，原生线路无法访问托管文件。",
        ));
    }
    Ok(())
}

pub(super) fn validate_tool(value: &Value) -> Result<()> {
    client(value)?;
    keys(value, &["type", "execution"])
}

fn video_id(value: &Value) -> Result<&str> {
    value["video_id"]
        .as_str()
        .filter(|id| (1..=64).contains(&id.len()))
        .ok_or_else(|| invalid("video_id 长度须为 1 到 64 个 UTF-8 字节。"))
}

pub(super) fn validate_reference(part: &Value) -> Result<()> {
    client(part)?;
    keys(part, &["type", "execution", "video_id"])?;
    video_id(part)?;
    Ok(())
}

/// Resolve again after WebSocket history is joined. A new call can only name
/// a source in a preceding user message, including on stateless replay.
pub(super) fn sources(
    history: &[Value],
    tools: &[Value],
    partial: bool,
) -> Result<HashSet<String>> {
    let mut ids = HashSet::new();
    for item in history {
        match item["type"].as_str() {
            Some("message") if item["role"] == "user" => {
                for part in item["content"].as_array().into_iter().flatten() {
                    if part["type"] == "input_video_reference" {
                        ids.insert(video_id(part)?.to_owned());
                    }
                }
            }
            Some("video_read_call" | "video_metadata_call")
                if !partial && !ids.contains(video_id(item)?) =>
            {
                return Err(invalid(
                    "视频调用缺少先前 user 消息中对应的 input_video_reference。",
                ));
            }
            _ => {}
        }
    }
    if !partial && !ids.is_empty() && !tools.iter().any(|t| t["type"] == "video_read") {
        return Err(invalid(
            "使用视频引用时请同时声明 execution=client 的 video_read 工具。",
        ));
    }
    Ok(ids)
}

pub(crate) fn function(name: &str) -> Value {
    let length = json!({"type":"integer","minimum":1});
    let offset = json!({"type":"integer","minimum":0});
    json!({"type":"function","name":name,
        "description":"Inspect a referenced client video. Use exactly the video_id from a user input_video_reference. First call with only video_id for duration, dimensions, fps and audio availability. For a segment, specify start_seconds (inclusive), end_seconds (exclusive), modalities and, for frames, frames.fps. Use sparse sampling first and revisit short intervals for detail. Crop in original pixels before resizing. Request audio only for a source with audio.",
        "parameters":{"type":"object","required":["video_id"],"additionalProperties":false,"properties":{
            "video_id":{"type":"string","minLength":1,"maxLength":64},
            "start_seconds":{"type":"number","minimum":0},
            "end_seconds":{"type":"number","exclusiveMinimum":0},
            "compression":{"type":"number","description":"Optional replay hint only. Omit for new reads."},
            "modalities":{"type":"array","items":{"enum":["frames","audio"]},"minItems":1,"maxItems":2,"uniqueItems":true},
            "frames":{"type":"object","required":["fps"],"additionalProperties":false,"properties":{
                "fps":{"type":"number","exclusiveMinimum":0},
                "size":{"type":"object","required":["width","height"],"additionalProperties":false,
                    "properties":{"width":length,"height":length}},
                "crop":{"type":"object","required":["x","y","width","height"],"additionalProperties":false,
                    "properties":{"x":offset,"y":offset,"width":length,"height":length}}
            }}
        }}
    })
}

pub(super) fn project_message(item: &Value) -> Option<Value> {
    let parts = item["content"].as_array()?;
    if !parts.iter().any(|p| p["type"] == "input_video_reference") {
        return None;
    }
    let mut message = item.clone();
    for part in message["content"].as_array_mut().unwrap() {
        if part["type"] == "input_video_reference" {
            *part = json!({"type":"input_text","text":part.to_string()});
        }
    }
    Some(message)
}

fn positive(n: &Value) -> bool {
    n.as_f64().is_some_and(|x| x > 0.0)
}

fn timestamp(n: &Value) -> Result<f64> {
    n.as_f64()
        .filter(|x| *x >= 0.0)
        .ok_or_else(|| invalid("视频时间须为非负秒数。"))
}

fn dimensions(value: &Value) -> bool {
    ["width", "height"]
        .iter()
        .all(|field| value[field].as_u64().is_some_and(|v| v > 0))
}

fn modalities(value: &Value) -> Result<(bool, bool)> {
    let values = value["modalities"]
        .as_array()
        .ok_or_else(|| invalid("视频读取缺少 modalities。"))?;
    let frames = values.iter().any(|m| m == "frames");
    let audio = values.iter().any(|m| m == "audio");
    if values.is_empty() || values.len() != usize::from(frames) + usize::from(audio) {
        return Err(invalid(
            "modalities 仅支持 frames、audio，至少选择一项且不可重复。",
        ));
    }
    Ok((frames, audio))
}

fn validate_read(value: &Value) -> Result<()> {
    if timestamp(&value["start_seconds"])? >= timestamp(&value["end_seconds"])? {
        return Err(invalid("视频读取的结束时间须晚于开始时间。"));
    }
    let (frames, _) = modalities(value)?;
    let options = &value["frames"];
    if !value["compression"].is_null() && !value["compression"].is_number() {
        return Err(invalid("视频 compression 须为数值。"));
    }
    if !frames && options.is_null() {
        return Ok(());
    }
    if !frames || !positive(&options["fps"]) {
        return Err(invalid(
            "读取画面时须指定正数 frames.fps，仅音频请求请省略 frames。",
        ));
    }
    keys(options, &["fps", "size", "crop"])?;
    if !options["size"].is_null() {
        keys(&options["size"], &["width", "height"])?;
        if !dimensions(&options["size"]) {
            return Err(invalid("视频帧尺寸无效。"));
        }
    }
    let crop = &options["crop"];
    if !crop.is_null() {
        keys(crop, &["width", "height", "x", "y"])?;
        if !dimensions(crop) || !crop["x"].is_u64() || !crop["y"].is_u64() {
            return Err(invalid("视频裁剪区域无效。"));
        }
    }
    Ok(())
}

pub(crate) fn arguments(item: &Value) -> Value {
    Value::Object(
        READ_FIELDS
            .iter()
            .filter_map(|&key| item.get(key).map(|value| (key.to_owned(), value.clone())))
            .collect(),
    )
}

pub(crate) fn call(request: &Request, call_id: &str, mut args: Value) -> Result<Value> {
    let bad = || {
        Error::new(
            "UPSTREAM_INVALID_RESPONSE",
            "模型返回的视频读取参数无效，未交付执行。",
        )
    };
    keys(&args, READ_FIELDS).map_err(|_| bad())?;
    let id = video_id(&args).map_err(|_| bad())?;
    if !request.video_ids.contains(id) {
        return Err(Error::new(
            "NATIVE_TOOL_SCOPE",
            "模型请求的视频未在当前对话中声明。",
        ));
    }
    let metadata = args.as_object().unwrap().len() == 1;
    let prefix = if metadata {
        args["type"] = json!("video_metadata_call");
        "vmc"
    } else {
        validate_read(&args).map_err(|_| bad())?;
        args["type"] = json!("video_read_call");
        args["status"] = json!("completed");
        "vrc"
    };
    args["id"] = json!(format!("{prefix}_{}", uuid::Uuid::new_v4().simple()));
    args["execution"] = json!("client");
    args["call_id"] = json!(call_id);
    Ok(args)
}

pub(super) fn validate_item(item: &Value) -> Result<()> {
    let kind = item["type"].as_str().unwrap();
    if kind != "video_metadata_call_output" || item.get("execution").is_some() {
        client(item)?;
    }
    if kind.starts_with("video_read_") && item["status"] != "completed" {
        return Err(invalid("只能回放已完成的视频读取调用和结果。"));
    }
    if !item["id"].is_null()
        && !item["id"]
            .as_str()
            .is_some_and(|s| !s.is_empty() && s.len() <= 256)
    {
        return Err(invalid("视频条目 id 无效。"));
    }
    if kind.ends_with("_call") {
        video_id(item)?;
        if !item["file_id"].is_null() || !item["id"].is_string() {
            return Err(invalid(
                "客户端视频调用须保留 id 和 video_id，不能指定 file_id。",
            ));
        }
    }
    let out = &item["output"];
    match kind {
        "video_metadata_call" => keys(
            item,
            &["type", "id", "call_id", "execution", "video_id", "file_id"],
        ),
        "video_read_call" => {
            keys(
                item,
                &[
                    "type",
                    "id",
                    "call_id",
                    "execution",
                    "video_id",
                    "file_id",
                    "status",
                    "start_seconds",
                    "end_seconds",
                    "modalities",
                    "frames",
                    "compression",
                ],
            )?;
            validate_read(item)
        }
        "video_metadata_call_output" => {
            keys(item, &["type", "id", "call_id", "execution", "output"])?;
            keys(
                out,
                &[
                    "duration_seconds",
                    "width",
                    "height",
                    "source_fps",
                    "has_audio",
                ],
            )?;
            if !positive(&out["duration_seconds"])
                || !dimensions(out)
                || !positive(&out["source_fps"])
                || !out["has_audio"].is_boolean()
            {
                return Err(invalid("视频元数据须包含时长、宽高、帧率和音轨状态。"));
            }
            Ok(())
        }
        "video_read_call_output" => {
            keys(
                item,
                &["type", "id", "call_id", "execution", "status", "output"],
            )?;
            validate_media(out)
        }
        _ => Err(invalid("视频条目类型无效。")),
    }
}

fn validate_media(out: &Value) -> Result<()> {
    if out.as_str().is_some_and(|s| !s.trim().is_empty()) {
        return Ok(());
    }
    keys(out, &["frames", "audio"])?;
    let mut last = None;
    if !out["frames"].is_null() {
        for frame in out["frames"]
            .as_array()
            .ok_or_else(|| invalid("视频帧须为数组。"))?
        {
            keys(frame, &["timestamp_seconds", "image_url"])?;
            let t = timestamp(&frame["timestamp_seconds"])?;
            if last.is_some_and(|prev| t <= prev) {
                return Err(invalid("视频帧时间戳必须严格递增。"));
            }
            last = Some(t);
            let url = frame["image_url"].as_str().unwrap_or_default();
            if !url.starts_with("data:image/jpeg;") && !url.starts_with("data:image/png;") {
                return Err(invalid("视频画面须为内嵌 JPEG 或 PNG。"));
            }
            crate::media::response_image(url)?;
        }
    }
    let audio = &out["audio"];
    if !audio.is_null() {
        keys(audio, &["start_seconds", "audio_url"])?;
        timestamp(&audio["start_seconds"])?;
        let url = audio["audio_url"].as_str().unwrap_or_default();
        if !matches!(
            url.split_once(';').map(|(mime, _)| mime),
            Some(
                "data:audio/wav"
                    | "data:audio/wave"
                    | "data:audio/x-wav"
                    | "data:audio/vnd.wave"
                    | "data:audio/m4a"
                    | "data:audio/x-m4a"
                    | "data:audio/mp4"
            )
        ) {
            return Err(invalid("视频音轨须为内嵌 WAV 或 M4A。"));
        }
        crate::media::inline_audio(url)?;
    } else if last.is_none() {
        return Err(invalid(
            "视频读取结果缺少媒体，请返回画面、音轨或错误说明。",
        ));
    }
    Ok(())
}

// Pairing and duplicate detection are shared with other client actions.
// The additional video constraints apply to the entire joined ledger.
#[derive(Default)]
pub(super) struct Reads<'a> {
    pending: VecDeque<&'a str>,
    metadata: HashMap<&'a str, &'a Value>,
}

impl<'a> Reads<'a> {
    pub(super) fn push(&mut self, id: &'a str) {
        self.pending.push_back(id);
    }

    pub(super) fn complete(&mut self, call: &'a Value, item: &'a Value) -> Result<()> {
        if self.pending.pop_front() != item["call_id"].as_str() {
            return Err(invalid("请按视频调用顺序回传结果。"));
        }
        let id = video_id(call)?;
        let out = &item["output"];
        if item["type"] == "video_metadata_call_output" {
            self.metadata.insert(id, out);
            return Ok(());
        }
        if out.is_string() {
            return Ok(());
        }
        let (frames, audio) = modalities(call)?;
        let meta = self.metadata.get(id);
        let silent = meta.is_some_and(|v| v["has_audio"] == false);
        let (has_frames, has_audio) = crate::media::video_media(out);
        if frames != has_frames
            || (has_audio && (!audio || silent))
            || (audio && !has_audio && meta.is_some() && !silent)
        {
            return Err(invalid(
                "视频返回的画面或音轨与读取请求、源视频元数据不符。",
            ));
        }
        let start = timestamp(&call["start_seconds"])?;
        let mut end = timestamp(&call["end_seconds"])?;
        if let Some(meta) = meta {
            end = end.min(timestamp(&meta["duration_seconds"])?);
        }
        if start >= end || (has_audio && timestamp(&out["audio"]["start_seconds"])? != start) {
            return Err(invalid("视频音轨起点或读取区间无效。"));
        }
        for frame in out["frames"].as_array().into_iter().flatten() {
            if !(start..end).contains(&timestamp(&frame["timestamp_seconds"])?) {
                return Err(invalid("视频帧时间戳超出请求区间或源视频时长。"));
            }
        }
        Ok(())
    }
}

pub(crate) fn content(out: &Value) -> Value {
    if out.is_string() {
        return out.clone();
    }
    if out["duration_seconds"].is_number() {
        return Value::String(out.to_string());
    }
    let mut parts = vec![];
    for frame in out["frames"].as_array().into_iter().flatten() {
        parts.push(
            json!({"type":"input_text","text":format!("Frame at {} s",frame["timestamp_seconds"])}),
        );
        let mut image = json!({"type":"input_image","image_url":frame["image_url"]});
        if frame["detail"] == "original" {
            image["detail"] = json!("original");
        }
        parts.push(image);
    }
    if let Some(audio) = out["audio"].as_object() {
        parts.push(json!({"type":"input_text","text":format!("Audio starting at {} s",audio["start_seconds"])}));
        parts.push(json!({"type":"input_audio","audio_url":audio["audio_url"]}));
    }
    Value::Array(parts)
}

#[cfg(test)]
mod tests;
