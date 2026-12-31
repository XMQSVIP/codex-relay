use super::*;
use codex_protocol::models::{ContentItem, FunctionCallOutputContentItem};
use serde_json::json;

pub(super) const FRAME: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAFUlEQVR4nGNgYPhPIhrVMKph2GoAAJLb/wFh5Z4RAAAAAElFTkSuQmCC";
pub(super) const WAV: &str =
    "data:audio/wav;base64,UklGRiYAAABXQVZFZm10IBAAAAABAAEAgD4AAAB9AAACABAAZGF0YQIAAAAAAA==";

#[test]
fn user_and_tool_media_round_trip_through_pinned_codex_types() {
    let parts = json!([{"type":"input_text","text":"go"},{"type":"input_image","image_url":FRAME,"detail":"original"},{"type":"input_audio","audio_url":WAV}]);
    let history = json!([
        {"type":"message","role":"user","content":parts,"id":"private-id","internal_chat_message_metadata_passthrough":{"turn_id":"private-turn"}},
        {"type":"function_call_output","call_id":"a","name":"test","namespace":"functions","output":parts},
        {"type":"custom_tool_call_output","call_id":"b","output":parts}
    ]);
    let history = history.as_array().unwrap();
    assert!(history.iter().all(wire::supported));
    let input = wire::Input {
        items: history,
        ..Default::default()
    };
    let projected = serde_json::to_value(&input).unwrap();
    let encoded = serde_json::to_string(&input).unwrap();
    assert!(!encoded.contains("private-"));
    let official: Vec<codex_protocol::models::ResponseItem> =
        serde_json::from_str(&encoded).unwrap();
    assert_eq!(encoded, serde_json::to_string(&official).unwrap());
    for part in projected[0]["content"].as_array().unwrap() {
        let official: ContentItem = serde_json::from_value(part.clone()).unwrap();
        assert_eq!(serde_json::to_value(official).unwrap(), *part);
    }
    for i in [1, 2] {
        let official: Vec<FunctionCallOutputContentItem> =
            serde_json::from_value(projected[i]["output"].clone()).unwrap();
        assert_eq!(serde_json::to_value(official).unwrap(), parts);
    }
    assert!(!wire::supported(
        &json!({"type":"message","role":"assistant","content":parts})
    ));
    assert!(!wire::supported(
        &json!({"type":"message","role":"user","content":[{"type":"input_image","image_url":"https://example.org"}]})
    ));
}

#[test]
fn generated_image_history_round_trips_without_calling_a_tool() {
    let result = FRAME.split_once(',').unwrap().1;
    let r = Request::parse(json!({"model":"test-model","input":[{
        "type":"image_generation_call","id":"local-id","status":"completed",
        "result":result,"revised_prompt":"draw"
    }]}))
    .unwrap();
    assert!(r.input.iter().all(wire::supported));
    assert!(
        r.required_features(&r.input)
            .unwrap()
            .contains(&Feature::ImageInput)
    );
    let projected = serde_json::to_value(wire::Input {
        items: &r.input,
        ..Default::default()
    })
    .unwrap();
    assert!(projected[0].get("id").is_none());
    let item: codex_protocol::models::ResponseItem =
        serde_json::from_value(projected[0].clone()).unwrap();
    assert!(matches!(
        item,
        codex_protocol::models::ResponseItem::ImageGenerationCall { .. }
    ));
    assert_eq!(serde_json::to_value(item).unwrap(), projected[0]);
    assert!(wire::client_catalog(&[json!({"type":"image_generation"})]));
}

fn video_request() -> Request {
    Request::parse(json!({"model":"test-model","tools":[{"type":"video_read","execution":"client"}],
        "tool_choice":{"type":"video_read"},"input":[{"role":"user","content":[{"type":"input_video_reference","execution":"client","video_id":"clip"}]}]})).unwrap()
}

#[tokio::test]
async fn video_tools_are_scoped_and_replay_as_ordered_official_content() {
    let raw = video_request();
    let r = raw.with_history(&raw.input).unwrap();
    assert!(video::compatible(&r, &r.input) && wire::client_catalog(&r.tools));
    assert!(!video::compatible(
        &r,
        &[json!({"type":"function_call","name":"video_read"})]
    ));
    let options = serde_json::to_value(protocol::Options::new(&r)).unwrap();
    assert_eq!(options["tools"][0]["type"], "function");
    assert_eq!(
        options["tool_choice"],
        json!({"type":"function","name":"video_read"})
    );
    let mut events = Events::new(&r);
    let mut usage = None;
    let call = json!({"type":"function_call","name":"video_read","namespace":"functions","call_id":"read","id":"fc1","arguments":json!({"video_id":"clip","start_seconds":1,"end_seconds":3,"modalities":["frames","audio"],"frames":{"fps":2}}).to_string()});
    let mut added = json!({"type":"response.output_item.added","item":call,"output_index":1});
    assert!(!events.observe(&mut added, &mut usage).unwrap());
    let mut delta =
        json!({"type":"response.function_call_arguments.delta","item_id":"fc1","delta":"partial"});
    assert!(!events.observe(&mut delta, &mut usage).unwrap());
    assert!(events.first_model_activity.is_some());
    assert!(events.first.is_none());
    delta["item_id"] = json!("other");
    assert!(events.observe(&mut delta, &mut usage).unwrap());
    let mut done = json!({"type":"response.output_item.done","item":call});
    assert!(events.observe(&mut done, &mut usage).unwrap());
    assert_eq!(done["item"]["type"], "video_read_call");
    let (tx, mut rx) = mpsc::channel(2);
    events.forward(&tx, done.clone()).await.unwrap();
    let added = rx.recv().await.unwrap();
    let sent = rx.recv().await.unwrap();
    assert_eq!(added["type"], "response.output_item.added");
    assert_eq!(added["item"]["status"], "in_progress");
    assert_eq!(added["item"]["id"], sent["item"]["id"]);
    assert_eq!(sent["item"]["status"], "completed");
    assert_eq!(sent["sequence_number"], 1);
    let mut completed = json!({"type":"response.completed","response":{"id":"r","output":[call],"tools":options["tools"],"tool_choice":options["tool_choice"]}});
    assert!(events.observe(&mut completed, &mut usage).unwrap());
    assert_eq!(completed["response"]["output"][0], done["item"]);
    assert_eq!(completed["response"]["tools"], json!(r.tools));
    assert_eq!(completed["response"]["tool_choice"], r.tool_choice);
    let history = [
        r.input[0].clone(),
        done["item"].clone(),
        json!({"type":"video_read_call_output","call_id":"read","execution":"client","status":"completed","output":{"frames":[{"timestamp_seconds":1,"image_url":FRAME}],"audio":{"start_seconds":1,"audio_url":WAV}}}),
    ];
    assert!(history.iter().all(wire::supported));
    let input = serde_json::to_value(wire::Input {
        items: &history,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(input[0]["content"][0]["type"], "input_text");
    assert_eq!(input[1]["arguments"], call["arguments"]);
    assert_eq!(input[2]["type"], "function_call_output");
    let out = &input[2]["output"];
    assert_eq!(out[1]["image_url"], FRAME);
    assert_eq!(out[3]["audio_url"], WAV);
    let mut meta = json!({"type":"response.output_item.done","item":{"type":"function_call","name":"video_read","call_id":"c2","arguments":json!({"video_id":"clip"}).to_string()}});
    let mut bad = meta.clone();
    bad["item"]["arguments"] = json!(json!({"video_id":"unrelated"}).to_string());
    let mut events = Events::new(&r);
    assert_eq!(
        events.observe(&mut bad, &mut None).unwrap_err().code,
        "NATIVE_TOOL_SCOPE"
    );
    assert!(events.observe(&mut meta, &mut None).unwrap());
    assert_eq!(meta["item"]["type"], "video_metadata_call");
}
