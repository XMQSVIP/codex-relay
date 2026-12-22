use super::*;
use crate::{
    operations::Feature,
    responses::{continuation, events::Output, request},
};

const FRAME: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAFUlEQVR4nGNgYPhPIhrVMKph2GoAAJLb/wFh5Z4RAAAAAElFTkSuQmCC";
const WAV: &str =
    "data:audio/wav;base64,UklGRiYAAABXQVZFZm10IBAAAAABAAEAgD4AAAB9AAACABAAZGF0YQIAAAAAAA==";

fn tool() -> Value {
    json!({"type":"video_read","execution":"client"})
}
fn user() -> Value {
    json!({"role":"user","content":[{"type":"input_text","text":"describe"},
          {"type":"input_video_reference","execution":"client","video_id":"clip"}]})
}
fn read() -> Value {
    json!({"type":"video_read_call","id":"vrc_1","call_id":"read","status":"completed",
        "execution":"client","video_id":"clip","start_seconds":1,"end_seconds":3,
        "modalities":["frames","audio"],"compression":0.05,
        "frames":{"fps":2,"size":{"width":16,"height":16},"crop":{"x":0,"y":1,"width":32,"height":32}}})
}
fn media() -> Value {
    json!({"type":"video_read_call_output","call_id":"read","execution":"client","status":"completed",
        "output":{"frames":[{"timestamp_seconds":1,"image_url":FRAME},{"timestamp_seconds":1.5,"image_url":FRAME}],
            "audio":{"start_seconds":1,"audio_url":WAV}}})
}
fn metadata() -> [Value; 2] {
    [
        json!({"type":"video_metadata_call","execution":"client","video_id":"clip","id":"vmc_1","call_id":"meta"}),
        json!({"type":"video_metadata_call_output","call_id":"meta","output":{
        "duration_seconds":2,"width":640,"height":480,"source_fps":30,"has_audio":true}}),
    ]
}
fn parse(input: Value) -> Result<Request> {
    let r = Request::parse(json!({"model":"m","input":input,"tools":[tool()]}))?;
    request::validate_history(&r.input)?;
    Ok(r)
}

#[test]
fn native_video_events_retain_public_types_and_match_live_callbacks() {
    let r = parse(json!([user()])).unwrap();
    let name = r.dynamic_tools()[0]["name"].clone();
    let mut output = Output::new(&r);
    assert_eq!(output.created()[0]["response"]["tools"], json!([tool()]));
    let mut callbacks = vec![];
    for (index, expected) in [metadata()[0].clone(), read()].into_iter().enumerate() {
        let args = arguments(&expected);
        let raw = json!({"type":"function_call","id":format!("fc_{index}"),"call_id":expected["call_id"],
            "name":name,"namespace":"functions","arguments":args.to_string()});
        let events = output
            .consume(
                &json!({"method":"rawResponseItem/completed","params":{"item":raw}}),
                &r,
            )
            .unwrap();
        assert_eq!(events.len(), 2);
        let call = &events[1]["item"];
        assert_eq!(call["type"], expected["type"]);
        assert_eq!(call["id"], events[0]["item"]["id"]);
        assert_eq!(call["execution"], "client");
        assert_eq!(arguments(call), args);
        assert!(call.get("name").is_none());
        if index == 0 {
            assert!(call.get("status").is_none());
        } else {
            assert_eq!(events[0]["item"]["status"], "in_progress");
            assert_eq!(call["status"], "completed");
        }
        callbacks.push(
            continuation::callback(
                &r,
                &json!({"id":index,"params":{
            "tool":name,"callId":expected["call_id"],"arguments":args}}),
            )
            .unwrap(),
        );
    }
    assert!(continuation::eligible(output.items()));
    assert!(continuation::calls_match(&callbacks, output.items()));
    let mut changed = output.items().to_vec();
    changed[1]["frames"]["fps"] = json!(3);
    assert!(!continuation::calls_match(&callbacks, &changed));
    let [_, info] = metadata();
    let history = json!([user(), output.items()[0], output.items()[1], info, media()]);
    let replay = parse(history).unwrap();
    let projected = replay.native_input(&replay.input, None);
    assert_eq!(
        replay.input[0]["content"][1]["type"],
        "input_video_reference"
    );
    assert_eq!(projected[0]["content"][1]["type"], "input_text");
    assert_eq!(
        serde_json::from_str::<Value>(projected[0]["content"][1]["text"].as_str().unwrap())
            .unwrap(),
        user()["content"][1]
    );
    assert_eq!(projected[1]["name"], name);
    assert_eq!(
        serde_json::from_str::<Value>(projected[2]["arguments"].as_str().unwrap()).unwrap(),
        arguments(&read())
    );
    assert_eq!(projected[3]["output"], info["output"].to_string());
    assert_eq!(projected[4]["call_id"], "read");
    let parts = projected[4]["output"].as_array().unwrap();
    assert_eq!(parts.len(), 6);
    assert_eq!(parts[1]["image_url"], FRAME);
    assert!(parts[2]["text"].as_str().unwrap().contains("1.5"));
    assert_eq!(parts[5]["audio_url"], WAV);
    assert_eq!(
        replay.required_features(&replay.input).unwrap(),
        [Feature::ImageInput, Feature::AudioInput]
    );
}

#[test]
fn video_sources_and_calls_are_scoped_to_the_current_client() {
    let r = parse(json!([user()])).unwrap();
    let name = r.dynamic_tools()[0]["name"].clone();
    for args in [
        json!({"video_id":"unknown"}),
        json!({"file_id":"file-a"}),
        json!({"video_id":"clip","path":"/tmp/clip"}),
        json!({"video_id":"clip","start_seconds":0}),
    ] {
        let raw =
            json!({"type":"function_call","call_id":"c","name":name,"arguments":args.to_string()});
        let mut output = Output::new(&r);
        assert!(
            output
                .consume(
                    &json!({"method":"rawResponseItem/completed","params":{"item":raw}}),
                    &r
                )
                .is_err()
        );
        assert!(output.items().is_empty());
    }
    for tools in [
        json!([]),
        json!([{"type":"video_read","execution":"server"}]),
        json!([tool(), tool()]),
        json!([tool(),{"type":"function","name":name}]),
        json!([{"type":"namespace","name":"functions","description":"","tools":[tool()]}]),
    ] {
        assert!(Request::parse(json!({"model":"m","tools":tools,"input":[user()]})).is_err());
    }
    for (path, value) in [
        ("/role", json!("developer")),
        ("/content/1/execution", json!("server")),
        ("/content/1/video_id", json!("")),
        ("/content/1/video_id", json!("界".repeat(22))),
    ] {
        let mut message = user();
        *message.pointer_mut(path).unwrap() = value;
        assert!(parse(json!([message])).is_err());
    }
    let mut unknown = read();
    unknown["video_id"] = json!("missing");
    assert!(parse(json!([user(), unknown, media()])).is_err());
    assert!(parse(json!([read(), user(), media()])).is_err());
    let partial = Request::parse(json!({"model":"m","previous_response_id":"resp_1",
          "tools":[tool()],"input":[media()]}))
    .unwrap();
    let history = request::normalize_input(json!([user(), read(), media()])).unwrap();
    assert!(
        partial
            .with_history(&history)
            .unwrap()
            .video_ids
            .contains("clip")
    );
    assert!(partial.with_history(&history[1..]).is_err());
}

#[test]
fn malformed_video_media_cannot_answer_another_read_or_escape_its_interval() {
    let [meta, info] = metadata();
    for (path, value) in [
        ("/call_id", json!("other")),
        ("/status", json!("in_progress")),
        ("/execution", json!("server")),
        ("/output/audio/start_seconds", json!(0)),
        ("/output/frames/1/timestamp_seconds", json!(1)),
        ("/output/frames/0/timestamp_seconds", json!(0.5)),
        ("/output/frames/1/timestamp_seconds", json!(2)),
        ("/output/frames/1/timestamp_seconds", json!(3)),
        (
            "/output/frames/0/image_url",
            json!("https://example.invalid/frame.png"),
        ),
        ("/output/audio/audio_url", json!("file:///tmp/test.wav")),
        ("/output/audio", Value::Null),
        ("/output", json!({})),
        ("/output", json!("")),
    ] {
        let mut bad = media();
        *bad.pointer_mut(path).unwrap() = value;
        assert!(
            parse(json!([user(), meta, info, read(), bad])).is_err(),
            "{path}"
        );
    }
    for (path, value) in [
        ("/frames/fps", json!(0)),
        ("/frames/crop/x", json!(-1)),
        ("/frames/size/width", json!(0)),
        ("/end_seconds", json!(1)),
        ("/modalities", json!(["frames", "frames"])),
        ("/modalities", json!(["audio"])),
    ] {
        let mut bad = read();
        *bad.pointer_mut(path).unwrap() = value;
        assert!(parse(json!([user(), bad, media()])).is_err(), "{path}");
    }
    for bad in [
        json!([user(), meta, read(), media(), info]),
        json!([user(), read(), media(), media()]),
        json!([user(), read()]),
        json!([user(), media()]),
        json!([user(),read(),{"type":"function_call_output","call_id":"read","output":"wrong"}]),
    ] {
        assert!(parse(bad).is_err());
    }
}

#[test]
fn silent_video_audio_only_and_diagnostics_request_only_actual_media_features() {
    let [meta, mut info] = metadata();
    info["output"]["has_audio"] = json!(false);
    let mut frames = media();
    frames["output"].as_object_mut().unwrap().remove("audio");
    let r = parse(json!([user(), meta, info, read(), frames])).unwrap();
    assert_eq!(
        r.required_features(&r.input).unwrap(),
        [Feature::ImageInput]
    );
    assert!(parse(json!([user(), meta, info, read(), media()])).is_err());
    let mut audio = media();
    audio["output"].as_object_mut().unwrap().remove("frames");
    let mut call = read();
    call["modalities"] = json!(["audio"]);
    call.as_object_mut().unwrap().remove("frames");
    let r = parse(json!([user(), call, audio])).unwrap();
    assert_eq!(
        r.required_features(&r.input).unwrap(),
        [Feature::AudioInput]
    );
    let mut diagnostic = media();
    diagnostic["output"] = json!("request a shorter segment");
    let r = parse(json!([user(), read(), diagnostic])).unwrap();
    assert!(r.required_features(&r.input).unwrap().is_empty());
    assert_eq!(
        r.native_input(&r.input, None)[2]["output"],
        diagnostic["output"]
    );
}
