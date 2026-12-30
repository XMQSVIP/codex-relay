use super::*;
use serde_json::json;

fn metadata(parent: Uuid, turn: Uuid) -> Value {
    let child = Uuid::new_v4();
    json!({"request_kind":"turn","session_id":child,"thread_id":child,"turn_id":Uuid::new_v4(),
        "thread_source":"composer_predictions","turn_trigger":"composer_predictions",
        "history_initialization":"warm_fork","forked_from_thread_id":parent,
        "prediction_source_thread_id":parent,"prediction_source_turn_id":turn,
        "prediction_trigger":"catch_up","private":"local-only"})
}
fn parse(meta: &Value) -> Request {
    let mut req = Request::parse(json!({"model":"m","input":[
        {"role":"user","content":"question"},
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]},
        {"role":"developer","content":MCP},
        {"role":"user","content":"official prompt"},
        {"type":"configuration_update","reasoning":{"effort":"high"}}
    ],"reasoning":{"effort":"high"},"client_metadata":{"x-codex-turn-metadata":meta.to_string()}}))
    .unwrap();
    req.official_identity = Some(
        crate::responses::affinity::identity::Body::parse(&json!({
            "client_metadata":{"x-codex-turn-metadata":meta.to_string()}
        }))
        .resolve(Default::default()),
    );
    req
}
#[test]
fn only_complete_native_forks_match() {
    let meta = metadata(Uuid::new_v4(), Uuid::new_v4());
    let request = parse(&meta);
    let sample = Sample::parse(&request, &request.input).unwrap();
    assert_eq!(sample.trigger, "catch_up");
    assert_eq!(sample.prompt, "official prompt");
    assert_eq!(sample.prefix.len(), 2);
    for field in [
        "thread_source",
        "turn_trigger",
        "prediction_source_thread_id",
        "prediction_source_turn_id",
        "forked_from_thread_id",
        "prediction_trigger",
        "history_initialization",
        "request_kind",
    ] {
        let mut wrong = meta.clone();
        wrong[field] = json!("wrong");
        let req = parse(&wrong);
        assert!(req.is_composer_prediction());
        assert!(Sample::parse(&req, &req.input).is_none(), "{field}");
    }
    let mut live = meta;
    live["prediction_trigger"] = json!("live");
    let req = parse(&live);
    assert_eq!(
        Sample::parse(&req, &req.input[..4]).unwrap().trigger,
        "live"
    );
}
#[tokio::test(start_paused = true)]
async fn single_claim_needs_owner_turn_and_entire_transcript() {
    let sources = Sources::default();
    let req = parse(&metadata(Uuid::new_v4(), Uuid::new_v4()));
    let sample = Sample::parse(&req, &req.input).unwrap();
    let fp = context(&req, sample.prefix, &[]).unwrap();
    assert_eq!(
        fp,
        context(&req, &req.input[..1], &req.input[1..2]).unwrap()
    );
    let seed = || {
        sources.0.lock().unwrap().push_back(Source {
            owner: [1; 32],
            client_thread: sample.thread,
            client_turn: sample.turn,
            context: fp,
            parent: identity::Turn::fresh(Uuid::new_v4())
                .prediction_parent()
                .unwrap(),
            created: Instant::now(),
        })
    };
    seed();
    let mut changed = sample.prefix.to_vec();
    changed[0]["content"][0]["text"] = json!("edited");
    assert!(
        sources
            .take([1; 32], &sample, context(&req, &changed, &[]).unwrap())
            .is_err()
    );
    assert!(sources.take([2; 32], &sample, fp).is_err());
    assert!(
        sources
            .take(
                [1; 32],
                &Sample {
                    turn: [3; 32],
                    ..sample
                },
                fp
            )
            .is_err()
    );
    assert!(sources.take([1; 32], &sample, fp).is_ok());
    assert!(sources.take([1; 32], &sample, fp).is_err());
    seed();
    tokio::time::advance(TTL).await;
    assert!(sources.take([1; 32], &sample, fp).is_err());
}

#[test]
fn native_prediction_keeps_verified_lite_prefix_and_final_effort() {
    let req = Request::parse(json!({
        "model":"m", "instructions":"Guide", "text":{"verbosity":"low"},
        "reasoning":{"context":"all_turns","effort":"low"},
        "input":[
            {"type":"additional_tools","role":"developer","tools":[
                {"type":"namespace","name":"functions","description":"","tools":[
                    {"type":"function","name":"echo","parameters":{"type":"object"}}]}]},
            {"role":"user","content":"hello"},
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]},
            {"role":"developer","content":MCP},
            {"role":"user","content":"official prompt"},
            {"type":"configuration_update","reasoning":{"effort":"high"}}
        ]
    })).unwrap();
    let parent = req.with_history(&req.input[..3]).unwrap();
    let layout =
        crate::responses::reuse::CompactionHint::test_prediction_layout(&parent, &req.input[..3]);
    let child = req.with_history(&req.input).unwrap();
    let mut opts = protocol::Options::for_prediction(&child);
    assert!(opts.apply_native_fork(&req.input, &layout));
    let turn = identity::Turn::prediction(
        Uuid::new_v4(),
        identity::Turn::fresh(Uuid::new_v4())
            .prediction_parent()
            .unwrap(),
        "live",
    );
    let api = protocol::provider("https://example.invalid".into(), Default::default());
    let frame: Value =
        serde_json::from_str(&opts.frame(&api, &req.input, None, &turn).unwrap()).unwrap();
    assert_eq!(frame["reasoning"]["effort"], "low");
    assert_eq!(frame["text"]["verbosity"], "low");
    assert_eq!(frame["tool_choice"], "none");
    assert!(frame.get("tools").is_none());
    assert!(frame.get("instructions").is_none());
    let input = frame["input"].as_array().unwrap();
    assert_eq!(input[0]["type"], "additional_tools");
    assert_eq!(input[0]["tools"][0]["tools"][0]["name"], "echo");
    assert!(!input.iter().any(|v| v["type"] == "compaction_trigger"));
    assert_eq!(input[input.len() - 3]["content"][0]["text"], MCP);
    assert_eq!(
        input[input.len() - 2]["content"][0]["text"],
        "official prompt"
    );
    assert_eq!(input.last().unwrap()["reasoning"]["effort"], "high");
}
