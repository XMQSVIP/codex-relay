//! Stateless downstream MCP. Every operation has its own upstream session.
use super::*;
const METADATA: &str = "video_understanding.get_metadata";
const VIEW: &str = "video_understanding.video_view";
const GENERATE: &str = "sound.generate_audio";
const RESULT: &str = "sound.get_audio_result";
const EXTEND: &str = "sound.extend_audio";
const VOICES: &str = "sound.list_voices";
const VOICE: &str = "sound.get_voice";
fn connector(name: &str) -> Result<&'static str> {
    match name {
        METADATA | VIEW => Ok(VIDEO),
        GENERATE | RESULT | EXTEND | VOICES | VOICE => Ok(SOUND),
        _ => Err(bad()),
    }
}
fn confirmed(store: &Resources, key: Uuid, kind: Kind, path: &Value) -> Result<Owner> {
    if !allowed(path, &["file_id", "download_url"]) {
        return Err(bad());
    }
    let owner = store.get(kind, string(path, "file_id")?, key)?;
    if Some(secure_url(path, "download_url")?) != owner.download {
        return Err(unavailable());
    }
    Ok(owner)
}
pub(super) fn select(v: &Value, store: &Resources, key: Uuid) -> Result<Selection> {
    let method = string(v, "method")?;
    if v["jsonrpc"] != "2.0"
        || !(v["id"].is_string()
            || v["id"].is_i64()
            || (method == "notifications/initialized" && v.get("id").is_none()))
    {
        return Err(bad());
    }
    if matches!(
        method,
        "initialize" | "notifications/initialized" | "tools/list" | "ping"
    ) {
        return Ok(Selection::new(Kind::Video));
    }
    if method != "tools/call" {
        return Err(bad());
    }
    let name = string(&v["params"], "name")?;
    let args = &v["params"]["arguments"];
    if !args.is_object() {
        return Err(bad());
    }
    let fields: &[&str] = match name {
        METADATA => &["path"],
        VIEW => &[
            "source_ref",
            "start",
            "end",
            "fps",
            "modalities",
            "max_frames",
            "detail",
        ],
        RESULT => &["task_id"],
        VOICES => &["source"],
        VOICE => &["voice_id"],
        GENERATE => &["caption", "seconds", "retry_task_id", "seed", "loop"],
        EXTEND => &[
            "source_state",
            "voice_id",
            "caption",
            "seconds",
            "retry_task_id",
            "seed",
        ],
        _ => return Err(bad()),
    };
    // Do not pass arbitrary nested references or unparsed source objects.
    if !allowed(args, fields)
        || ["caption", "detail"]
            .iter()
            .any(|k| args.get(*k).is_some_and(|v| !v.is_string()))
        || ["seconds", "start", "end", "fps", "seed", "max_frames"]
            .iter()
            .any(|k| args.get(*k).is_some_and(|v| !v.is_number()))
        || args.get("loop").is_some_and(|v| !v.is_boolean())
        || args
            .get("modalities")
            .is_some_and(|v| !v.as_array().is_some_and(|a| a.iter().all(Value::is_string)))
    {
        return Err(bad());
    }
    let mut selected = Selection::new(Kind::Sound);
    match name {
        METADATA => {
            return Ok(Selection::pinned(
                confirmed(store, key, Kind::Video, &args["path"])?,
                Kind::Video,
            ));
        }
        VIEW => {
            let id = string(args, "source_ref")?
                .strip_prefix("sediment://")
                .ok_or_else(bad)?;
            let owner = store.get(Kind::Video, id, key)?;
            if owner.download.is_none() {
                return Err(unavailable());
            }
            return Ok(Selection::pinned(owner, Kind::Video));
        }
        RESULT => {
            return Ok(Selection::pinned(
                store.get(Kind::Task, string(args, "task_id")?, key)?,
                Kind::Sound,
            ));
        }
        VOICES if args["source"] == "voicecaster" => {}
        VOICE if valid(string(args, "voice_id")?) => {}
        GENERATE => {}
        EXTEND => match (args.get("source_state"), args.get("voice_id")) {
            (Some(source), None) => {
                selected =
                    Selection::pinned(confirmed(store, key, Kind::Sound, source)?, Kind::Sound)
            }
            (None, Some(voice)) if voice.as_str().is_some_and(valid) => (),
            _ => return Err(bad()),
        },
        _ => return Err(bad()),
    }
    if args.get("retry_task_id").is_some() {
        let o = store.get(Kind::Task, string(args, "retry_task_id")?, key)?;
        if selected
            .owner
            .as_ref()
            .is_some_and(|a| a.account != o.account || a.route != o.route || a.model != o.model)
        {
            return Err(unavailable());
        }
        selected = Selection::pinned(o, Kind::Sound);
    }
    Ok(selected)
}
fn call(name: &str, args: &Value, id: &Value) -> Result<Value> {
    let connector = connector(name)?;
    let action = name.split_once('.').ok_or_else(bad)?.1;
    let uri = format!("/{connector}/implicit_link::{connector}/{action}");
    Ok(
        json!({"jsonrpc":"2.0","method":"tools/call","id":id,"params":{"name":name,"arguments":args,"_meta":{"_codex_apps":{"resource_uri":uri,"contains_mcp_source":true,"call_id":format!("call_{}",Uuid::new_v4())}}}}),
    )
}
fn reply(v: &Value, id: &Value) -> bool {
    v["jsonrpc"] == "2.0"
        && v.get("id") == Some(id)
        && (v.get("result").is_some() || v.get("error").is_some())
}
async fn parse(response: reqwest::Response, id: &Value) -> Result<Value> {
    if !response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|s| s.to_str().ok())
        .is_some_and(|s| crate::http_media::is_type(s, "text/event-stream"))
    {
        let v = read_json(response).await?;
        return reply(&v, id).then_some(v).ok_or_else(protocol_error);
    }
    let mut stream = crate::upstream::native_http_chunks(response)?;
    let mut frames = crate::sse::Frames::default();
    let mut remaining = LIMIT;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        remaining = remaining
            .checked_sub(chunk.len())
            .ok_or_else(protocol_error)?;
        for frame in frames.push(&chunk, LIMIT).map_err(|_| protocol_error())? {
            let text = std::str::from_utf8(&frame).map_err(|_| protocol_error())?;
            let data = text
                .lines()
                .filter_map(|l| l.strip_prefix("data:"))
                .collect::<Vec<_>>()
                .join("\n");
            if data.is_empty() {
                continue;
            }
            let value: Value = serde_json::from_str(&data).map_err(|_| protocol_error())?;
            if reply(&value, id) {
                return Ok(value);
            }
            if value.get("method").is_some() && value.get("id").is_some() {
                return Err(protocol_error());
            }
        }
    }
    Err(protocol_error())
}
async fn rpc(conn: &Connection<'_>, headers: &HeaderMap, v: Value) -> Result<reqwest::Response> {
    conn.job.revalidate(conn.ops)?;
    checked(
        conn.client
            .post(format!("{}/ps/mcp", base()))
            .timeout(crate::app_server_proxy::ResolvedProxy::DEFAULT_HTTP_TIMEOUT)
            .headers(headers.clone())
            .json(&v)
            .send()
            .await,
    )
}
fn document(result: &Value) -> Option<Value> {
    if result["structuredContent"].is_object() {
        return Some(result["structuredContent"].clone());
    }
    result["content"]
        .as_array()?
        .iter()
        .filter(|v| v["type"] == "text")
        .find_map(|v| serde_json::from_str(v["text"].as_str()?).ok())
}
fn task(result: &Value) -> Option<String> {
    let document = document(result);
    let id = document
        .as_ref()
        .and_then(|d| d["task_id"].as_str())
        .or_else(|| {
            let parts = result["content"].as_array()?;
            if !parts.iter().any(|p| p["type"] == "resource_link") {
                return None;
            }
            let mut ids = parts
                .iter()
                .filter_map(|p| p["text"].as_str()?.strip_prefix("Task ID: "));
            let id = ids.next()?;
            ids.next().is_none().then_some(id)
        })?;
    let suffix = id
        .strip_prefix("ag_")
        .or_else(|| id.strip_prefix("audiogen_"))?;
    (suffix.len() == 32 && suffix.bytes().all(|c| c.is_ascii_hexdigit())).then(|| id.to_string())
}
async fn execute(
    conn: &Connection<'_>,
    v: &Value,
    headers: &HeaderMap,
    init: Value,
    paid: bool,
) -> Result<Response> {
    let id = &v["id"];
    let method = string(v, "method")?;
    let value = match method {
        "initialize" => {
            json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":init["result"]["protocolVersion"],"capabilities":{"tools":{}},"serverInfo":init["result"]["serverInfo"]}})
        }
        "tools/list" => {
            let mut tools = vec![];
            let mut params = json!({});
            let mut seen = std::collections::HashSet::new();

            loop {
                let data = parse(
                    rpc(
                        conn,
                        headers,
                        json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":params}),
                    )
                    .await?,
                    &json!(1),
                )
                .await?;
                for tool in data["result"]["tools"]
                    .as_array()
                    .ok_or_else(protocol_error)?
                {
                    if let Some(name) = tool["name"].as_str()
                        && connector(name).is_ok_and(|c| c == VIDEO || paid)
                        && !tools.iter().any(|t: &Value| t["name"] == name)
                    {
                        tools.push(tool.clone());
                    }
                }
                let Some(cursor) = data["result"]["nextCursor"]
                    .as_str()
                    .filter(|c| !c.is_empty())
                else {
                    break;
                };
                if seen.len() >= 15 || cursor.len() > 4096 || !seen.insert(cursor.to_owned()) {
                    return Err(protocol_error());
                }
                params = json!({"cursor":cursor});
            }
            json!({"jsonrpc":"2.0","id":id,"result":{"tools":tools}})
        }
        "tools/call" => {
            let name = string(&v["params"], "name")?;
            let args = &v["params"]["arguments"];
            if let Some(voice) = args["voice_id"].as_str() {
                let query = call(VOICES, &json!({"source":"voicecaster"}), &json!(1))?;
                let voices = parse(rpc(conn, headers, query).await?, &json!(1)).await?;
                if !document(&voices["result"]).is_some_and(|d| {
                    d["source"] == "voicecaster"
                        && d["voices"]
                            .as_array()
                            .is_some_and(|a| a.iter().any(|item| item["voice_id"] == voice))
                }) {
                    return Err(unavailable());
                }
            }
            let value = parse(
                rpc(conn, headers, call(name, args, &json!(2))?).await?,
                &json!(2),
            )
            .await?;
            if matches!(name, GENERATE | EXTEND)
                && value["result"]["isError"] != true
                && let Some(task) = task(&value["result"])
            {
                conn.store.add(Kind::Task, &task, conn.job)?;
            }
            let mut value = value;
            value["id"] = id.clone();
            value
        }
        _ => return Err(bad()),
    };
    Ok(Json(value).into_response())
}
pub(super) async fn process(conn: &Connection<'_>, v: Value, paid: bool) -> Result<Response> {
    match string(&v, "method")? {
        "notifications/initialized" => return Ok(StatusCode::ACCEPTED.into_response()),
        "ping" => {
            return Ok(Json(json!({"jsonrpc":"2.0","id":v["id"],"result":{}})).into_response());
        }
        _ => (),
    }
    let mut headers = conn.headers.clone();
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/json, text/event-stream"),
    );
    headers.insert("x-openai-product-sku", HeaderValue::from_static("codex"));
    let init = json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"codex-mcp-client","version":env!("BRIDGE_OFFICIAL_BUILD_VERSION")},"capabilities":{}}});
    let response = rpc(conn, &headers, init).await?;
    if let Some(session) = response.headers().get("mcp-session-id") {
        headers.insert("mcp-session-id", session.clone());
    }
    let result = async {
        let init = parse(response, &json!(0)).await?;
        let version = init["result"]["protocolVersion"]
            .as_str()
            .filter(|v| matches!(*v, "2025-06-18" | "2025-11-25" | "2025-03-26"))
            .ok_or_else(protocol_error)?;
        headers.insert(
            "mcp-protocol-version",
            HeaderValue::from_str(version).map_err(|_| protocol_error())?,
        );
        rpc(
            conn,
            &headers,
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .await?;
        execute(conn, &v, &headers, init, paid).await
    }
    .await;
    if headers.contains_key("mcp-session-id") {
        let _ = conn
            .client
            .delete(format!("{}/ps/mcp", base()))
            .headers(headers)
            .timeout(Duration::from_secs(2))
            .send()
            .await;
    }
    result
}
