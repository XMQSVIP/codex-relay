use super::*;
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

mod tool_resume;

#[test]
fn media_projection_never_splits_metadata_or_promotes_a_previous_message() {
    use std::borrow::Cow;
    let message = json!({"type":"message","role":"user","content":[{"type":"input_image","image_url":"url"}]});
    let mut items = vec![Cow::Borrowed(&message)];
    assert!(
        prepare::take_user_turn(&mut items, Some(&json!({"type":"additional_tools"}))).is_none()
    );
    assert_eq!(items.len(), 1);
    assert_eq!(
        serde_json::to_value(prepare::take_user_turn(&mut items, Some(&message)).unwrap()).unwrap(),
        json!([{"type":"image","url":"url"}])
    );
    assert!(items.is_empty());
    let mut marked = message.clone();
    marked["id"] = json!("msg_123");
    let mut annotated = message.clone();
    annotated["content"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"input_text","text":"user","annotations":[]}));
    let mut long = message.clone();
    long["content"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"input_text","text":"a".repeat((1<<20) + 1)}));
    let mut large = message.clone();
    large["content"][0]["image_url"] = Value::String("a".repeat(crate::rpc::MAX_BYTES));
    for original in [&marked, &annotated, &long, &large] {
        let mut items = vec![Cow::Borrowed(original)];
        assert!(prepare::take_user_turn(&mut items, Some(original)).is_none());
        assert_eq!(items, [Cow::Borrowed(original)]);
    }
    // Text expansion can overflow the native event budget even when the
    // unprojected user message fits it.
    let mut segmented = message.clone();
    segmented["content"]
        .as_array_mut()
        .unwrap()
        .extend(vec![json!({"type":"input_text","text":"x"}); 4096]);
    let space = crate::rpc::MAX_BYTES - 65536 - crate::media::json_size(&segmented).unwrap();
    segmented["content"][0]["image_url"] = Value::String("a".repeat(space));
    let mut items = vec![Cow::Borrowed(&segmented)];
    assert!(prepare::take_user_turn(&mut items, Some(&segmented)).is_none());
    assert_eq!(items.len(), 1);
    let mut projected = vec![Cow::Owned(message.clone())];
    assert!(prepare::take_user_turn(&mut projected, Some(&message)).is_none());
    assert_eq!(projected.len(), 1);
}

#[test]
fn live_text_is_lossless_and_only_promotes_the_latest_plain_message() {
    use std::borrow::Cow;
    let request = Request::parse(json!({"model":"m","input":[
        {"role":"user","content":"earlier"},
        {"role":"user","content":[{"type":"input_text","text":" a "},{"type":"input_text","text":"继续"}]}
    ]})).unwrap();
    let mut items = request.native_input(&request.input, None);
    let input = prepare::take_user_turn(&mut items, request.input.last()).unwrap();
    assert_eq!(
        serde_json::to_value(input).unwrap(),
        json!([
            {"type":"text","text":" a ","text_elements":[]},
            {"type":"text","text":"继续","text_elements":[]}
        ])
    );
    assert_eq!(items, [Cow::Borrowed(&request.input[0])]);
    let plain = &request.input[1];
    for (key, value) in [
        ("id", json!("msg_1")),
        ("status", json!("completed")),
        (
            "internal_chat_message_metadata_passthrough",
            json!({"turn_id":"old"}),
        ),
        ("content", json!([])),
        ("content", json!([{"type":"input_text","text":"  "}])),
        (
            "content",
            json!([{"type":"input_text","text":"test","annotations":[]}]),
        ),
    ] {
        let mut item = plain.clone();
        item[key] = value;
        let mut items = vec![Cow::Borrowed(&item)];
        assert!(prepare::take_user_turn(&mut items, Some(&item)).is_none());
        assert_eq!(items, [Cow::Borrowed(&item)]);
    }
    let inherited =
        Request::parse(json!({"model":"m","input":[],"previous_response_id":"resp_prior"}))
            .unwrap();
    assert!(!inherited.has_new_input);
}

#[tokio::test]
async fn current_media_reaches_turn_start_once_with_order_and_detail_intact() {
    let image = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAFUlEQVR4nGNgYPhPIhrVMKph2GoAAJLb/wFh5Z4RAAAAAElFTkSuQmCC";
    let audio = "data:audio/ogg;base64,T2dnUzEyMzQ1Njc4OTA=";
    let request = Request::parse(json!({"model":"m","input":[
        {"role":"developer","content":"history"},
        {"role":"user","content":[{"type":"input_text","text":"look"},
            {"type":"input_image","image_url":image,"detail":"original"},
            {"type":"input_audio","audio_url":audio},
            {"type":"input_text","text":"listen"}]}
    ]}))
    .unwrap();
    let (client, peer) = tokio::io::duplex(65536);
    let (read, write) = tokio::io::split(client);
    let rpc = Rpc::from_io(read, write);
    rpc.set_location(Some(crate::account_location::Location {
        timezone: "UTC".into(),
        ..Default::default()
    }));
    let server = tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(peer);
        let mut lines = BufReader::new(read).lines();
        let mut frames = vec![];
        while let Some(line) = lines.next_line().await.unwrap() {
            let frame: Value = serde_json::from_str(&line).unwrap();
            let mut events = vec![json!({"id":frame["id"],"result":{}})];
            match frame["method"].as_str().unwrap() {
                "model/list" => {
                    events[0]["result"] =
                        json!({"data":[{"model":"m","inputModalities":["text","image","audio"]}]})
                }
                "thread/start" => {
                    events[0]["result"] = json!({"thread":{"id":"thread"},"model":"m","modelProvider":"p","sandbox":{"type":"readOnly"},"approvalPolicy":"untrusted"})
                }
                "thread/inject_items" => {}
                "turn/start" => {
                    assert_eq!(line.matches("\"input\":").count(), 1);
                    events[0]["result"] = json!({"turn":{"id":"turn"}});
                    events.push(json!({"method":"rawResponseItem/completed","params":{"threadId":"thread","turnId":"turn","item":{"type":"message","id":"msg","role":"assistant","content":[{"type":"output_text","text":"OK"}]}}}));
                    events.push(json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"completed"}}}));
                }
                other => panic!("unexpected operation {other}"),
            }
            frames.push(frame);
            for event in events {
                write
                    .write_all(format!("{event}\n").as_bytes())
                    .await
                    .unwrap();
            }
        }
        frames
    });
    let provider = Provider {
        execution: Default::default(),
        id: "p".into(),
        model: "m".into(),
        base_url: "http://127.0.0.1/v1".into(),
        auth: "api-key".into(),
        forward_headers: vec![],
        required_headers: vec![],
        mcp_servers: vec![],
    };
    let directory = tempfile::tempdir().unwrap();
    let (tx, _rx) = mpsc::channel(32);
    let summary = tokio::time::timeout(
        Duration::from_secs(3),
        run(
            &rpc,
            &provider,
            directory.path(),
            &request,
            &request.input,
            tx,
            CancellationToken::new(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(summary.outcome, "completed");
    rpc.close();
    let frames = server.await.unwrap();
    assert_eq!(frames[0]["method"], "model/list");
    let (turn, history) = frames.split_last().unwrap();
    let history = serde_json::to_string(history).unwrap();
    assert!(history.contains("history") && history.contains("codex_apps_client_time_context"));
    assert!(!history.contains(image) && !history.contains(audio));
    assert_eq!(turn["method"], "turn/start");
    assert_eq!(turn["params"]["threadId"], "thread");
    assert_eq!(
        turn["params"]["input"],
        json!([
            {"type":"text","text":"look","text_elements":[]},
            {"type":"image","url":image,"detail":"original"},
            {"type":"audio","url":audio},
            {"type":"text","text":"listen","text_elements":[]}
        ])
    );
}

#[tokio::test]
async fn namespace_supplements_are_injected_once_per_native_thread() {
    if !crate::native_cache::enabled() {
        return;
    }
    for embedded in [false, true] {
        for disabled in [false, true] {
            let (client, peer) = tokio::io::duplex(65536);
            let (read, write) = tokio::io::split(client);
            let rpc = Rpc::from_io(read, write);
            let server = tokio::spawn(async move {
                let (read, mut write) = tokio::io::split(peer);
                let mut lines = BufReader::new(read).lines();
                let mut frames = vec![];
                while let Some(line) = lines.next_line().await.unwrap() {
                    let frame: Value = serde_json::from_str(&line).unwrap();
                    let mut events = vec![json!({"id":frame["id"],"result":{}})];
                    match frame["method"].as_str().unwrap() {
                        "thread/start" => {
                            events[0]["result"] = json!({"thread":{"id":"thread"},"model":"m","modelProvider":"p","sandbox":{"type":"readOnly"},"approvalPolicy":"untrusted"})
                        }
                        "thread/inject_items" => {}
                        "turn/start" => {
                            let turn = format!("turn-{}", frames.len());
                            events[0]["result"] = json!({"turn":{"id":turn}});
                            events.push(json!({"method":"rawResponseItem/completed","params":{"threadId":"thread","turnId":turn,"item":{"type":"message","id":format!("msg_{turn}"),"role":"assistant","content":[{"type":"output_text","text":"done"}]}}}));
                            events.push(json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":turn,"status":"completed"}}}));
                        }
                        other => panic!("unexpected operation {other}"),
                    }
                    frames.push(frame);
                    for event in events {
                        write
                            .write_all(format!("{event}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                }
                frames
            });
            let tools = json!([{"type":"namespace","name":"notes","description":format!("{}FULL_TAIL", "🌍".repeat(1024)),
                "tools":[{"type":"function","name":"read_file"}]}]);
            let mut input = vec![json!({"role":"user","content":"first"})];
            if embedded {
                input.insert(
                    0,
                    json!({"type":"additional_tools","role":"developer","tools":tools}),
                );
            }
            let mut request = Request::parse(
                json!({"model":"m","tools":if embedded { json!([]) } else {tools},
                "tool_choice":if disabled {"none"} else {"auto"},"input":input}),
            )
            .unwrap();
            let provider = Provider {
                execution: Default::default(),
                id: "p".into(),
                model: "m".into(),
                base_url: "http://127.0.0.1/v1".into(),
                auth: "api-key".into(),
                forward_headers: vec![],
                required_headers: vec![],
                mcp_servers: vec![],
            };
            let directory = tempfile::tempdir().unwrap();
            let owner = crate::operations::ClientAccess {
                alternatives: vec![],
                group_models: vec![],
                denied_models: vec![],
                fast_mode: false,
                key_id: uuid::Uuid::new_v4(),
                group_id: uuid::Uuid::new_v4(),
                models: vec![],
            };
            let mut session = None;
            for _ in 0..2 {
                let (tx, mut rx) = mpsc::channel(32);
                let summary = tokio::time::timeout(
                    Duration::from_secs(3),
                    run_profiled(
                        &rpc,
                        &provider,
                        directory.path(),
                        &request,
                        &request.input,
                        tx,
                        CancellationToken::new(),
                        None,
                        Some(reuse::Reuse {
                            access: &owner,
                            session: &mut session,
                            continuation: None,
                            defaults: Default::default(),
                        }),
                    ),
                )
                .await
                .unwrap()
                .unwrap();
                assert_eq!(summary.outcome, "completed", "{summary:?}");
                assert!(session.is_some());
                while let Some(event) = rx.recv().await {
                    if event["type"] == "response.completed" {
                        request
                            .input
                            .extend(event["response"]["output"].as_array().unwrap().clone());
                    }
                }
                request.input.push(json!({"type":"message","role":"user","content":[{"type":"input_text","text":"next"}]}));
            }
            rpc.close();
            let frames = server.await.unwrap();
            assert_eq!(
                frames
                    .iter()
                    .filter(|f| f["method"] == "thread/start")
                    .count(),
                1
            );
            let injected: Vec<_> = frames
                .iter()
                .filter(|f| f["method"] == "thread/inject_items")
                .collect();
            assert_eq!(injected.len(), usize::from(embedded || !disabled));
            if let Some(injection) = injected.first() {
                let items = &injection["params"]["items"];
                assert_eq!(
                    items.to_string().matches("FULL_TAIL").count(),
                    usize::from(!disabled)
                );
                assert_eq!(items.as_array().unwrap().len(), 1);
                assert_eq!(items[0]["type"], "additional_tools");
                if disabled {
                    assert_eq!(items[0]["tools"], json!([]));
                }
            }
            let inputs: Vec<_> = frames
                .iter()
                .filter(|f| f["method"] == "turn/start")
                .map(|f| &f["params"]["input"])
                .collect();
            assert_eq!(
                json!(inputs),
                json!([
                    [{"type":"text","text":"first","text_elements":[]}],
                    [{"type":"text","text":"next","text_elements":[]}]
                ])
            );
        }
    }
}

#[tokio::test]
async fn fork_thread_start_failure_preserves_safe_diagnostics_without_submitting_a_turn() {
    let (client, peer) = tokio::io::duplex(65536);
    let (read, write) = tokio::io::split(client);
    let rpc = Rpc::from_io(read, write);
    let server = tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(peer);
        let mut lines = BufReader::new(read).lines();
        let mut methods = vec![];
        while let Some(line) = lines.next_line().await.unwrap() {
            let frame: Value = serde_json::from_str(&line).unwrap();
            methods.push(frame["method"].as_str().unwrap().to_owned());
            assert_eq!(frame["method"], "thread/start");
            assert_eq!(frame["params"]["isolatedDynamicTools"], true);
            let echo = &frame["params"]["dynamicTools"][0];
            assert_eq!(echo["name"], "echo");
            assert_eq!(echo["type"], "function");
            assert_eq!(echo["inputSchema"]["type"], "object");
            let reply = json!({"id":frame["id"],"error":{
                "code":-32600,
                "message":"dynamic tool input schema is not supported for secret: private prompt",
                "data":{"token":"secret"}
            }});
            write
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        }
        methods
    });
    let request = Request::parse(json!({
        "model":"m",
        "client_metadata":{"thread_id":"branch","forked_from_thread_id":"parent"},
        "input":[
            {"type":"additional_tools","role":"developer","tools":[{
                "type":"namespace","name":"functions","description":"Inherited tools",
                "tools":[{"type":"function","name":"echo","parameters":{"type":"object"}}]
            }]},
            {"role":"user","content":"Continue in the branch"}
        ]
    }))
    .unwrap();
    let provider = Provider {
        execution: Default::default(),
        id: "p".into(),
        model: "m".into(),
        base_url: "http://127.0.0.1/v1".into(),
        auth: "api-key".into(),
        forward_headers: vec![],
        required_headers: vec![],
        mcp_servers: vec![],
    };
    let directory = tempfile::tempdir().unwrap();
    let (tx, _rx) = mpsc::channel(16);
    let error = tokio::time::timeout(
        Duration::from_secs(3),
        run(
            &rpc,
            &provider,
            directory.path(),
            &request,
            &request.input,
            tx,
            CancellationToken::new(),
        ),
    )
    .await
    .unwrap()
    .unwrap_err();
    rpc.close();
    assert_eq!(server.await.unwrap(), ["thread/start"]);
    let event = super::super::websocket::error_event(error);
    assert_eq!(event["code"], "RPC_REMOTE");
    assert_eq!(event["error"]["type"], "server_error");
    assert_eq!(event["message"], event["error"]["message"]);
    let message = event["message"].as_str().unwrap();
    for expected in ["thread/start", "-32600", "inputSchema"] {
        assert!(message.contains(expected), "{message}");
    }
    assert!(!event.to_string().contains("secret"));
    assert!(!event.to_string().contains("private"));
}

#[tokio::test]
async fn cancellation_respects_the_native_turn_submission_boundary() {
    for (stage, disconnect) in ["history", "clock", "submitted"]
        .into_iter()
        .flat_map(|stage| [false, true].map(|disconnect| (stage, disconnect)))
        .flat_map(|case| vec![case; if case.0 == "submitted" { 32 } else { 1 }])
    {
        let (client, peer) = tokio::io::duplex(65536);
        let (read, write) = tokio::io::split(client);
        let rpc = Rpc::from_io(read, write);
        if stage == "clock" {
            rpc.set_location(Some(crate::account_location::Location {
                timezone: "UTC".into(),
                ..Default::default()
            }));
        }
        let cancel = CancellationToken::new();
        let cancelled = cancel.clone();
        let starts = Arc::new(AtomicUsize::new(0));
        let seen = starts.clone();
        let (tx, rx) = mpsc::channel(16);
        let server = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(peer);
            let mut lines = BufReader::new(read).lines();
            let mut rx = Some(rx);
            let mut injections = 0;
            while let Some(line) = lines.next_line().await.unwrap() {
                let frame: Value = serde_json::from_str(&line).unwrap();
                let mut events = vec![json!({"id":frame["id"],"result":{}})];
                match frame["method"].as_str().unwrap() {
                    "thread/start" => events[0]["result"] = json!({"thread":{"id":"thread"},"model":"m","modelProvider":"p","sandbox":{"type":"readOnly"},"approvalPolicy":"untrusted"}),
                    "thread/inject_items" => {
                        injections += 1;
                        if (stage == "history" && injections == 1) || (stage == "clock" && injections == 2) {
                            if disconnect { rx.take(); } else { cancelled.cancel(); }
                        }
                    },
                    "turn/start" => {
                        if stage == "submitted" {
                            if disconnect { rx.take(); } else { cancelled.cancel(); }
                        }
                        seen.fetch_add(1, Ordering::SeqCst);
                        events[0]["result"] = json!({"turn":{"id":"turn"}});
                        events.push(json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"completed"}}}));
                    },
                    "turn/interrupt" => events.push(json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"interrupted"}}})),
                    other => panic!("unexpected operation {other}"),
                }
                for event in events {
                    write
                        .write_all(format!("{event}\n").as_bytes())
                        .await
                        .unwrap();
                }
            }
        });
        let request = Request::parse(json!({"model":"m","input":[{"role":"developer","content":"history"},{"role":"user","content":"test"}]})).unwrap();
        let provider = Provider {
            execution: Default::default(),
            id: "p".into(),
            model: "m".into(),
            base_url: "http://127.0.0.1/v1".into(),
            auth: "api-key".into(),
            forward_headers: vec![],
            required_headers: vec![],
            mcp_servers: vec![],
        };
        let directory = tempfile::tempdir().unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            run(
                &rpc,
                &provider,
                directory.path(),
                &request,
                &request.input,
                tx,
                cancel,
            ),
        )
        .await
        .unwrap();
        rpc.close();
        server.await.unwrap();
        assert_eq!(
            starts.load(Ordering::SeqCst),
            usize::from(stage == "submitted"),
            "cancellation must preserve the submission boundary: {stage}"
        );
        let expected = if disconnect {
            "STREAM_CONSUMER_CLOSED"
        } else {
            "REQUEST_CANCELLED"
        };
        if stage == "submitted" {
            let summary = result.unwrap();
            assert_eq!(
                summary.outcome, "cancelled",
                "{stage}, disconnect={disconnect}"
            );
            assert_eq!(summary.error_code.as_deref(), Some(expected));
            assert!(summary.cleanup_confirmed);
        } else {
            assert_eq!(result.unwrap_err().code, expected);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn terminal_delivery_backpressure_keeps_usage_and_releases_tool_waits() {
    for pending_tool in [false, true] {
        let (client, peer) = tokio::io::duplex(65536);
        let (read, write) = tokio::io::split(client);
        let rpc = Rpc::from_io(read, write);
        let interrupts = Arc::new(AtomicUsize::new(0));
        let seen = interrupts.clone();
        let server = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(peer);
            let mut lines = BufReader::new(read).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                let frame: Value = serde_json::from_str(&line).unwrap();
                let mut events = vec![json!({"id":frame["id"],"result":{}})];
                match frame["method"].as_str().unwrap() {
                    "thread/start" => {
                        events[0]["result"] = json!({"thread":{"id":"thread"},"model":"m","modelProvider":"p","sandbox":{"type":"readOnly"},"approvalPolicy":"untrusted"})
                    }
                    "thread/inject_items" => {}
                    "turn/start" => {
                        events[0]["result"] = json!({"turn":{"id":"turn"}});
                        let item = if pending_tool {
                            json!({"type":"function_call","id":"fc","call_id":"echo","name":"echo","arguments":"{}"})
                        } else {
                            json!({"type":"message","id":"msg","role":"assistant","content":[{"type":"output_text","text":"done"}]})
                        };
                        events.push(json!({"method":"rawResponseItem/completed","params":{"threadId":"thread","turnId":"turn","item":item}}));
                        if pending_tool {
                            events.push(json!({"method":"item/tool/call","id":"callback","params":{"threadId":"thread","turnId":"turn","callId":"echo","tool":"echo","arguments":{}}}));
                        }
                        events.push(json!({"method":"rawResponse/completed","params":{"threadId":"thread","turnId":"turn","usage":{"inputTokens":10,"outputTokens":2,"totalTokens":12}}}));
                        if !pending_tool {
                            events.push(json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"completed"}}}));
                        }
                    }
                    "turn/interrupt" => {
                        seen.fetch_add(1, Ordering::SeqCst);
                        events.push(json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"interrupted"}}}));
                    }
                    other => panic!("unexpected operation {other}"),
                }
                for event in events {
                    write
                        .write_all(format!("{event}\n").as_bytes())
                        .await
                        .unwrap();
                }
            }
        });
        let request = Request::parse(
            json!({"model":"m","input":"test","tools":[{"type":"function","name":"echo"}]}),
        )
        .unwrap();
        let provider = Provider {
            execution: Default::default(),
            id: "p".into(),
            model: "m".into(),
            base_url: "http://127.0.0.1/v1".into(),
            auth: "api-key".into(),
            forward_headers: vec![],
            required_headers: vec![],
            mcp_servers: vec![],
        };
        let directory = tempfile::tempdir().unwrap();
        let owner = crate::operations::ClientAccess {
            alternatives: vec![],
            group_models: vec![],
            denied_models: vec![],
            fast_mode: false,
            key_id: uuid::Uuid::new_v4(),
            group_id: uuid::Uuid::new_v4(),
            models: vec![],
        };
        let mut session = None;
        let mut continuation = continuation::Continuation::default();
        // Exactly enough room for every nonterminal event. The model finishes,
        // but delivering response.completed must hit the backpressure deadline.
        let (tx, mut rx) = mpsc::channel(if pending_tool { 6 } else { 8 });
        let result = tokio::time::timeout(
            crate::streaming::CLIENT_WRITE_TIMEOUT + Duration::from_secs(3),
            run_profiled(
                &rpc,
                &provider,
                directory.path(),
                &request,
                &request.input,
                tx,
                CancellationToken::new(),
                None,
                Some(reuse::Reuse {
                    access: &owner,
                    session: &mut session,
                    continuation: Some(&mut continuation),
                    defaults: Default::default(),
                }),
            ),
        )
        .await
        .unwrap();
        server.abort();
        let summary = result.expect("delivery failure must preserve the collected summary");
        assert_eq!(summary.error_code.as_deref(), Some("STREAM_BACKPRESSURE"));
        assert_eq!(summary.outcome, "failed");
        assert_eq!(summary.usage.unwrap().total_tokens, 12);
        assert!(summary.cleanup_confirmed);
        assert!(session.is_none());
        assert!(continuation.waiting.is_none());
        assert_eq!(interrupts.load(Ordering::SeqCst), usize::from(pending_tool));
        while let Some(event) = rx.recv().await {
            assert_ne!(event["type"], "response.completed");
        }
        rpc.close();
    }
}

#[tokio::test]
async fn terminal_tool_failure_preserves_confirmed_native_cleanup() {
    terminal_failure(true).await;
    terminal_failure(false).await;
}

async fn terminal_failure(missing_tool: bool) {
    let (client, peer) = tokio::io::duplex(65536);
    let (read, write) = tokio::io::split(client);
    let rpc = Rpc::from_io(read, write);
    let interrupts = Arc::new(AtomicUsize::new(0));
    let seen = interrupts.clone();
    let server = tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(peer);
        let mut lines = BufReader::new(read).lines();
        while let Some(line) = lines.next_line().await.unwrap() {
            let frame: Value = serde_json::from_str(&line).unwrap();
            let mut events = match frame["method"].as_str().unwrap() {
                "thread/start" => vec![
                    json!({"id":frame["id"],"result":{"thread":{"id":"thread"},"model":"m","modelProvider":"p","sandbox":{"type":"readOnly"},"approvalPolicy":"untrusted"}}),
                ],
                "thread/inject_items" => vec![json!({"id":frame["id"],"result":{}})],
                "turn/start" => vec![
                    json!({"id":frame["id"],"result":{"turn":{"id":"turn"}}}),
                    json!({"method":"rawResponseItem/completed","params":{"threadId":"thread","turnId":"turn","item":{"type":"function_call","id":"fc_search","call_id":"search","namespace":"web","name":"run","arguments":"{}"}}}),
                    json!({"method":"rawResponse/completed","params":{"threadId":"thread","turnId":"turn","usage":{"inputTokens":10,"outputTokens":2,"totalTokens":12}}}),
                    json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"completed"}}}),
                ],
                "turn/interrupt" => {
                    seen.fetch_add(1, Ordering::SeqCst);
                    vec![
                        json!({"id":frame["id"],"error":{"code":-32600,"message":"Turn already completed"}}),
                    ]
                }
                other => panic!("unexpected operation {other}"),
            };
            if !missing_tool {
                events.retain(|event| event["method"] != "rawResponseItem/completed");
            }
            for event in events {
                write
                    .write_all(format!("{event}\n").as_bytes())
                    .await
                    .unwrap();
            }
        }
    });
    let request =
        Request::parse(json!({"model":"m","input":"search","tools":[{"type":"web_search"}]}))
            .unwrap();
    let provider = Provider {
        execution: Default::default(),
        id: "p".into(),
        model: "m".into(),
        base_url: "http://127.0.0.1/v1".into(),
        auth: "api-key".into(),
        forward_headers: vec![],
        required_headers: vec![],
        mcp_servers: vec![],
    };
    let directory = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::channel(16);
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        run(
            &rpc,
            &provider,
            directory.path(),
            &request,
            &request.input,
            tx,
            CancellationToken::new(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let mut events = Vec::new();
    while let Some(event) = rx.recv().await {
        events.push(event);
    }
    server.abort();
    assert_eq!(result.outcome, "failed");
    assert_eq!(
        result.error_code.as_deref(),
        Some(if missing_tool {
            "UPSTREAM_TOOL_FAILED"
        } else {
            "UPSTREAM_INVALID_RESPONSE"
        })
    );
    assert_eq!(events.last().unwrap()["type"], "response.failed");
    assert_eq!(result.usage.unwrap().total_tokens, 12);
    assert_eq!(
        interrupts.load(Ordering::SeqCst),
        0,
        "a consumed terminal event must not trigger a second interrupt"
    );
    assert!(
        result.cleanup_confirmed,
        "tool output failure must not retire a completed host"
    );
}

#[tokio::test]
async fn unusable_tool_output_is_interrupted_instead_of_parked() {
    if !crate::native_cache::enabled() {
        return;
    }
    for case in ["incomplete_call", "incomplete_reasoning", "invalid_json"] {
        let (client, peer) = tokio::io::duplex(65536);
        let (read, write) = tokio::io::split(client);
        let rpc = Rpc::from_io(read, write);
        let interrupts = Arc::new(AtomicUsize::new(0));
        let seen = interrupts.clone();
        let server = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(peer);
            let mut lines = BufReader::new(read).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                let frame: Value = serde_json::from_str(&line).unwrap();
                let mut events = vec![json!({"id":frame["id"],"result":{}})];
                match frame["method"].as_str().unwrap() {
                    "thread/start" => {
                        events[0]["result"] = json!({"thread":{"id":"thread"},"model":"m","modelProvider":"p","sandbox":{"type":"readOnly"},"approvalPolicy":"untrusted"})
                    }
                    "thread/inject_items" => {}
                    "turn/start" => {
                        events[0]["result"] = json!({"turn":{"id":"turn"}});
                        if case == "incomplete_reasoning" {
                            events.push(json!({"method":"rawResponseItem/completed","params":{"threadId":"thread","turnId":"turn","item":{"type":"reasoning","id":"rs","summary":[],"status":"incomplete"}}}));
                        }
                        if case == "invalid_json" {
                            for id in ["msg_a", "msg_b"] {
                                events.push(json!({"method":"rawResponseItem/completed","params":{"threadId":"thread","turnId":"turn","item":{"type":"message","id":id,"role":"assistant","content":[{"type":"output_text","text":"{}"}]}}}));
                            }
                        }
                        events.extend([
                            json!({"method":"rawResponseItem/completed","params":{"threadId":"thread","turnId":"turn","item":{"type":"function_call","id":"fc","call_id":"echo","name":"echo","arguments":"{}","status":if case == "incomplete_call" {"incomplete"} else {"completed"}}}}),
                            json!({"method":"item/tool/call","id":"callback","params":{"threadId":"thread","turnId":"turn","callId":"echo","tool":"echo","arguments":{}}}),
                            json!({"method":"rawResponse/completed","params":{"threadId":"thread","turnId":"turn","usage":{"inputTokens":10,"outputTokens":2,"totalTokens":12}}}),
                        ]);
                    }
                    "turn/interrupt" => {
                        seen.fetch_add(1, Ordering::SeqCst);
                        events.push(json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"interrupted"}}}));
                    }
                    other => panic!("unexpected operation {other}"),
                }
                for event in events {
                    write
                        .write_all(format!("{event}\n").as_bytes())
                        .await
                        .unwrap();
                }
            }
        });
        let request = Request::parse(
            json!({"model":"m","input":"echo","tools":[{"type":"function","name":"echo"}],"text":{"format":{"type":if case == "invalid_json" {"json_object"} else {"text"}}}}),
        )
        .unwrap();
        let provider = Provider {
            execution: Default::default(),
            id: "p".into(),
            model: "m".into(),
            base_url: "http://127.0.0.1/v1".into(),
            auth: "api-key".into(),
            forward_headers: vec![],
            required_headers: vec![],
            mcp_servers: vec![],
        };
        let directory = tempfile::tempdir().unwrap();
        let owner = crate::operations::ClientAccess {
            alternatives: vec![],
            group_models: vec![],
            denied_models: vec![],
            fast_mode: false,
            key_id: uuid::Uuid::new_v4(),
            group_id: uuid::Uuid::new_v4(),
            models: vec![],
        };
        let mut session = None;
        let mut continuation = continuation::Continuation::default();
        let (tx, mut rx) = mpsc::channel(32);
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            run_profiled(
                &rpc,
                &provider,
                directory.path(),
                &request,
                &request.input,
                tx,
                CancellationToken::new(),
                None,
                Some(reuse::Reuse {
                    access: &owner,
                    session: &mut session,
                    continuation: Some(&mut continuation),
                    defaults: Default::default(),
                }),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        server.abort();
        assert_eq!(
            result.outcome,
            if case == "invalid_json" {
                "failed"
            } else {
                "incomplete"
            }
        );
        assert_eq!(
            events.last().unwrap()["type"],
            if case == "invalid_json" {
                "response.failed"
            } else {
                "response.incomplete"
            }
        );
        assert_eq!(
            events.last().unwrap()["response"]["usage"]["total_tokens"],
            12
        );
        assert!(session.is_none());
        assert!(
            continuation.waiting.is_none(),
            "incomplete output must not transfer a live turn"
        );
        assert_eq!(interrupts.load(Ordering::SeqCst), 1);
        assert!(result.cleanup_confirmed);
    }
}

#[tokio::test]
async fn model_first_response_excludes_preparation_but_includes_turn_ack_wait() {
    let (client, peer) = tokio::io::duplex(65536);
    let (read, write) = tokio::io::split(client);
    let rpc = Rpc::from_io(read, write);
    rpc.set_location(Some(crate::account_location::Location {
        timezone: "UTC".into(),
        ..Default::default()
    }));
    let prepared = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let server_prepared = prepared.clone();
    let server = tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(peer);
        let mut lines = BufReader::new(read).lines();

        while let Some(line) = lines.next_line().await.unwrap() {
            let frame: Value = serde_json::from_str(&line).unwrap();
            let mut events = vec![json!({"id":frame["id"],"result":{}})];
            match frame["method"].as_str().unwrap() {
                "thread/start" => {
                    events[0]["result"] = json!({"thread":{"id":"thread"},"model":"m","modelProvider":"p","sandbox":{"type":"readOnly"},"approvalPolicy":"untrusted"});
                }
                "thread/inject_items" => {
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    server_prepared.store(crate::now_ms(), Ordering::Relaxed);
                }
                "turn/start" => {
                    // First output comes after the acknowledgement: starting the
                    // clock on the acknowledgement would incorrectly lose 40 ms.
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    events[0]["result"] = json!({"turn":{"id":"turn"}});
                    events.push(json!({"method":"item/agentMessage/delta","params":{"threadId":"thread","turnId":"turn","itemId":"msg","delta":"OK"}}));
                    events.push(json!({"method":"rawResponseItem/completed","params":{"threadId":"thread","turnId":"turn","item":{"type":"message","id":"msg","role":"assistant","content":[{"type":"output_text","text":"OK"}]}}}));
                    events.push(json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"completed"}}}));
                }
                other => panic!("unexpected operation {other}"),
            }
            for event in events {
                write
                    .write_all(format!("{event}\n").as_bytes())
                    .await
                    .unwrap();
            }
        }
    });
    let request = Request::parse(json!({"model":"m","input":"hello"})).unwrap();
    let provider = Provider {
        execution: Default::default(),
        id: "p".into(),
        model: "m".into(),
        base_url: "http://127.0.0.1/v1".into(),
        auth: "api-key".into(),
        forward_headers: vec![],
        required_headers: vec![],
        mcp_servers: vec![],
    };
    let directory = tempfile::tempdir().unwrap();
    let (tx, _rx) = mpsc::channel(32);
    let summary = run(
        &rpc,
        &provider,
        directory.path(),
        &request,
        &request.input,
        tx,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(summary.model_started_at.unwrap() >= prepared.load(Ordering::Relaxed));
    assert!(summary.model_first_response_ms().unwrap() >= 35);
    rpc.close();
    server.await.unwrap();
}

#[test]
fn reasoning_replay_requires_a_complete_identifiable_text_turn() {
    let body = json!({"model":"m", "input":[
        {"role":"user","content":"first"},
        {"type":"configuration_update","reasoning":{"effort":"high"}},
        {"role":"assistant","id":"msg_a","content":"checking"},
        {"type":"custom_tool_call","name":"exec","call_id":"c","input":"test"},
        {"type":"custom_tool_call_output","call_id":"c","output":[{"type":"input_text","text":"done"}]},
        {"type":"reasoning","id":"rs_retry","summary":[],"encrypted_content":"cipher"}
    ]});
    let accepts = |v| {
        let req = Request::parse(v).unwrap();
        super::super::request::validate_history(&req.input).is_ok()
            && recoverable_input(&req, &req.input)
    };
    assert!(accepts(body.clone()));
    for (path, value) in [
        ("/input/5/id", json!("msg_a")),
        ("/input/5/id", Value::Null),
        ("/input/5/encrypted_content", json!(" ")),
        (
            "/input/4/output",
            json!([{"type":"encrypted_content","encrypted_content":"cipher"}]),
        ),
        ("/input/2/role", json!("developer")),
    ] {
        let mut changed = body.clone();
        *changed.pointer_mut(path).unwrap() = value;
        assert!(!accepts(changed), "{path}");
    }
    for index in 0..6 {
        if index == 1 {
            continue;
        }
        let mut changed = body.clone();
        changed["input"][index]["status"] = json!("incomplete");
        assert!(!accepts(changed), "{index}");
    }
    let mut partial = body.clone();
    partial["input"].as_array_mut().unwrap().remove(4);
    assert!(!accepts(partial));
    let mut linked = body.clone();
    linked["previous_response_id"] = json!("resp_prior");
    assert!(!accepts(linked));
    let mut omitted = Request::parse(body).unwrap();
    omitted
        .omitted
        .omit_test_item(omitted.input.last().unwrap());
    assert!(!recoverable_input(&omitted, &omitted.input));
}

fn interrupt_fixture() -> (Provider, crate::operations::ClientAccess) {
    let provider = Provider {
        execution: Default::default(),
        id: "p".into(),
        model: "m".into(),
        base_url: "http://127.0.0.1/v1".into(),
        auth: "api-key".into(),
        forward_headers: vec![],
        required_headers: vec![],
        mcp_servers: vec![],
    };
    let owner = crate::operations::ClientAccess {
        alternatives: vec![],
        group_models: vec![],
        denied_models: vec![],
        fast_mode: false,
        key_id: uuid::Uuid::new_v4(),
        group_id: uuid::Uuid::new_v4(),
        models: vec![],
    };
    (provider, owner)
}

async fn interrupt_peer(
    peer: tokio::io::DuplexStream,
    case: &'static str,
    raw: Value,
    send_partial: bool,
) -> tokio::io::WriteHalf<tokio::io::DuplexStream> {
    let (read, mut write) = tokio::io::split(peer);
    let mut lines = BufReader::new(read).lines();
    let mut starts = 0;
    let mut interrupts = 0;
    let compact = |method: &str, turn: &str| {
        json!({"method":method,"params":{"threadId":"thread","turnId":turn,
            "item":{"type":"contextCompaction","id":"new"}}})
    };
    while let Some(line) = lines.next_line().await.unwrap() {
        let frame: Value = serde_json::from_str(&line).unwrap();
        let ack = json!({"id":frame["id"],"result":{}});
        let mut events = vec![ack.clone()];
        match frame["method"].as_str().unwrap() {
            "thread/start" => {
                events[0]["result"] = json!({"thread":{"id":"thread"},"model":"m","modelProvider":"p","sandbox":{"type":"readOnly"},"approvalPolicy":"untrusted"})
            }
            "thread/inject_items" => {}
            "turn/start" => {
                starts += 1;
                events[0]["result"] = json!({"turn":{"id":"turn"}});
                let input = &frame["params"]["input"];
                if !input.as_array().unwrap().is_empty() {
                    assert_eq!(
                        input,
                        &json!([{"type":"text","text":"first","text_elements":[]}])
                    );
                    let text = if case == "changed_input" {
                        "altered"
                    } else {
                        "first"
                    };
                    events.push(json!({"method":"rawResponseItem/completed","params":{"threadId":"thread","turnId":"turn","item":{"type":"message","id":"raw_user","role":"user","content":[{"type":"input_text","text":text}]}}}));
                    for method in ["item/started", "item/completed"] {
                        if case != "missing_input" || method != "item/completed" {
                            events.push(json!({"method":method,"params":{"threadId":"thread","turnId":"turn","item":{"type":"userMessage","id":"user","content":input}}}));
                        }
                    }
                }
                if matches!(case, "fresh_compaction" | "split_compaction") {
                    events.push(compact("item/started", "turn"));
                }
                if case == "fresh_compaction" {
                    events.push(compact("item/completed", "turn"));
                }
                if send_partial {
                    events.push(json!({"method":"item/agentMessage/delta","params":{"threadId":"thread","turnId":"turn","itemId":"msg","delta":"partial"}}));
                }
            }
            "turn/interrupt" => {
                interrupts += 1;
                events.clear();
                if case == "late_delta" {
                    events.push(json!({"method":"item/agentMessage/delta","params":{"threadId":"thread","turnId":"turn","itemId":"msg","delta":"late"}}));
                }
                let item = match case {
                    "sealed" | "completed" => Some(raw.clone()),
                    "hidden" => Some(json!({"type":"message","role":"developer","content":[]})),
                    "tool" => Some(json!({"type":"function_call","call_id":"c"})),
                    _ => None,
                };
                if let Some(item) = item {
                    events.push(json!({"method":"rawResponseItem/completed","params":{"threadId":"thread","turnId":"turn","item":item}}));
                }
                if case == "completed" {
                    events.push(json!({"method":"rawResponse/completed","params":{"threadId":"thread","turnId":"turn","usage":{"inputTokens":10,"outputTokens":2,"totalTokens":12}}}));
                }
                if case == "compaction" {
                    events.push(json!({"method":"thread/compacted","params":{"threadId":"thread","turnId":"turn"}}));
                }
                if matches!(
                    case,
                    "late_compaction" | "foreign_completion" | "unfinished_compaction"
                ) {
                    events.push(compact("item/started", "turn"));
                }
                if matches!(case, "late_compaction" | "split_compaction") {
                    events.push(compact("item/completed", "turn"));
                } else if case == "foreign_completion" {
                    events.push(compact("item/completed", "another"));
                }
                let status = match case {
                    "completed" => "completed",
                    "failed" => "failed",
                    _ => "interrupted",
                };
                let id = if case == "timeout" {
                    "different"
                } else {
                    "turn"
                };
                events.push(json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":id,"status":status}}}));
                // The matching terminal may precede the RPC receipt.
                match case {
                    "missing_ack" => {}
                    "rejected" => events
                        .push(json!({"id":frame["id"],"error":{"code":-1,"message":"denied"}})),
                    _ => events.push(ack),
                }
            }
            other => panic!("unexpected operation {other}"),
        }
        for event in events {
            write
                .write_all(format!("{event}\n").as_bytes())
                .await
                .unwrap();
        }
        if interrupts != 0 {
            assert_eq!((starts, interrupts), (1, 1));
            return write;
        }
    }
    panic!("missing cancellation");
}

#[tokio::test(start_paused = true)]
async fn confirmed_explicit_interrupt_keeps_the_injection_boundary_but_not_the_delta() {
    if !crate::native_cache::enabled() {
        return;
    }
    let (client, peer) = tokio::io::duplex(65536);
    let (read, write) = tokio::io::split(client);
    let rpc = Rpc::from_io(read, write);
    let server = tokio::spawn(interrupt_peer(peer, "stopped", Value::Null, true));
    let (provider, owner) = interrupt_fixture();
    let directory = tempfile::tempdir().unwrap();
    let mut request = Request::parse(json!({"model":"m","input":[
        {"role":"developer","content":"prior"}, {"role":"user","content":"first"}]}))
    .unwrap();
    request.client_session = Some([1; 32]);
    let control = request.control.get_or_insert_default().clone();
    let mut session = None;
    let mut continuation = continuation::Continuation::default();
    let (tx, mut rx) = mpsc::channel(16);
    let work = run_profiled(
        &rpc,
        &provider,
        directory.path(),
        &request,
        &request.input,
        tx,
        CancellationToken::new(),
        None,
        Some(reuse::Reuse {
            access: &owner,
            session: &mut session,
            continuation: Some(&mut continuation),
            defaults: Default::default(),
        }),
    );
    let stop = async {
        while let Some(event) = rx.recv().await {
            if event["type"] == "response.output_text.delta" {
                control.interrupt().await.unwrap();
            }
        }
    };
    let (result, ()) = tokio::join!(work, stop);
    let _write = server.await.unwrap();
    let summary = result.unwrap();
    assert!(summary.interrupt_acknowledged && summary.cleanup_confirmed);
    let session = session.unwrap();
    assert_eq!(session.wire.injected_items, 1);
    assert_eq!(
        session
            .continuation(&owner, &request, &request.input)
            .unwrap(),
        None
    );
    let mut next = request.input.clone();
    next.push(
        json!({"type":"message","role":"user","content":[{"type":"input_text","text":"continue"}]}),
    );
    assert_eq!(
        session.continuation(&owner, &request, &next).unwrap(),
        Some(2)
    );
    rpc.close();
}

#[tokio::test(start_paused = true)]
async fn only_confirmed_silent_timeout_accepts_an_identical_client_retry() {
    if !crate::native_cache::enabled() {
        return;
    }
    for case in [
        "silent",
        "partial",
        "missing_ack",
        "rejected",
        "completed",
        "timeout",
        "late_delta",
        "sealed",
        "hidden",
        "tool",
        "late_compaction",
        "missing_input",
        "changed_input",
        "anonymous",
    ] {
        let (client, peer) = tokio::io::duplex(65536);
        let (read, write) = tokio::io::split(client);
        let rpc = Rpc::from_io(read, write);
        let reply = json!({"type":"message","role":"assistant","id":"msg","content":[{"type":"output_text","text":"late"}]});
        let server = tokio::spawn(interrupt_peer(peer, case, reply, case == "partial"));
        let (provider, owner) = interrupt_fixture();
        let directory = tempfile::tempdir().unwrap();
        let mut request = Request::parse(json!({"model":"m","input":"first"})).unwrap();
        request.client_session = (case != "anonymous").then_some([1; 32]);
        let mut session = None;
        let mut continuation = continuation::Continuation::default();
        let (tx, mut rx) = mpsc::channel(16);
        let summary = run_profiled(
            &rpc,
            &provider,
            directory.path(),
            &request,
            &request.input,
            tx,
            CancellationToken::new(),
            None,
            Some(reuse::Reuse {
                access: &owner,
                session: &mut session,
                continuation: Some(&mut continuation),
                defaults: Default::default(),
            }),
        )
        .await
        .unwrap();
        let _write = server.await.unwrap();
        assert_eq!(summary.outcome, "failed", "{case}");
        assert_eq!(
            summary.error_code.as_deref(),
            Some("UPSTREAM_TIMEOUT"),
            "{case}"
        );
        assert_eq!(summary.cleanup_confirmed, case != "timeout", "{case}");
        assert!(!summary.interrupt_acknowledged && continuation.waiting.is_none());
        let mut terminal = None;
        while let Some(event) = rx.recv().await {
            terminal = Some(event);
        }
        assert_eq!(terminal.unwrap()["type"], "response.failed", "{case}");
        assert_eq!(session.is_some(), case == "silent", "{case}");
        if let Some(session) = session {
            let matches = |r: &Request| session.continuation(&owner, r, &r.input).unwrap();
            assert_eq!(matches(&request), Some(1));
            let mut changed = request.clone();
            changed.reasoning["effort"] = json!("high");
            assert_eq!(matches(&changed), None);
            let mut edited = request.clone();
            edited.input[0]["content"][0]["text"] = json!("different");
            assert_eq!(matches(&edited), None);
            let mut other = request.clone();
            other.client_session = Some([2; 32]);
            assert_eq!(matches(&other), None);
            let (_, other_owner) = interrupt_fixture();
            assert_eq!(
                session
                    .continuation(&other_owner, &request, &request.input)
                    .unwrap(),
                None
            );
            request.input.extend(edited.input);
            assert_eq!(matches(&request), Some(1));
        }
        rpc.close();
    }
}

#[tokio::test(start_paused = true)]
async fn disconnected_turn_reuses_only_proven_history_and_stays_cancelled() {
    if !crate::native_cache::enabled() {
        return;
    }
    for (case, checkpoint, replay) in [
        "stopped",
        "changed_input",
        "missing_input",
        "completed",
        "sealed",
        "missing_ack",
        "rejected",
        "hidden",
        "tool",
        "compaction",
        "fresh_compaction",
        "split_compaction",
        "late_compaction",
        "foreign_completion",
        "unfinished_compaction",
        "failed",
        "timeout",
        "administrative",
        "anonymous",
    ]
    .into_iter()
    .flat_map(|case| {
        [
            (case, None, false),
            (case, Some([9; 32]), false),
            (case, None, true),
        ]
    })
    // A replay ending in reasoning has no live user input to corrupt.
    .filter(|(case, _, replay)| !replay || !matches!(*case, "changed_input" | "missing_input"))
    {
        let (client, peer) = tokio::io::duplex(65536);
        let (read, write) = tokio::io::split(client);
        let rpc = Rpc::from_io(read, write);
        let reply = json!({"type":"message","role":"assistant","id":"msg","content":[{"type":"output_text","text":"partial and final"}]});
        let server = tokio::spawn(interrupt_peer(peer, case, reply.clone(), true));
        let stop = CancellationToken::new();
        let client = stop.child_token();
        let cancel = client.child_token();
        let mut request = if replay {
            Request::parse(json!({"model":"m", "input":[
                {"role":"user","content":"first"},
                {"type":"reasoning","id":"rs_retry","summary":[],"encrypted_content":"cipher"}
            ]}))
            .unwrap()
        } else {
            Request::parse(json!({"model":"m","input":"first"})).unwrap()
        };
        // A WebSocket warmup can supply a previous ID without prior output.
        if case == "compaction" && checkpoint.is_none() {
            request.previous = Some("resp_prewarm".into());
        }
        request.client_session = (case != "anonymous").then_some([1; 32]);
        request.connection = Some(super::super::request::Connection {
            stop: stop.clone(),
            client: client.clone(),
        });
        let (provider, owner) = interrupt_fixture();
        let directory = tempfile::tempdir().unwrap();
        // Run the same races after a previously confirmed native compaction.
        let mut session = checkpoint.map(|digest| {
            let prior = Request::parse(json!({"model":"m","input":"before compaction"})).unwrap();
            let mut inherited = reuse::Session::new(
                "thread".into(),
                directory.path().into(),
                &owner,
                &request,
                &prior.input,
                &[],
            )
            .unwrap();
            inherited.native_checkpoint = Some(digest);
            request.input.splice(..0, prior.input);
            inherited
        });
        let mut continuation = continuation::Continuation::default();
        let (tx, mut rx) = mpsc::channel::<Value>(16);
        let drop_client = async move {
            while let Some(event) = rx.recv().await {
                if event["type"] == "response.output_text.delta" {
                    if case == "administrative" {
                        stop.cancel()
                    } else {
                        client.cancel()
                    }
                    return;
                }
            }
            panic!("no streamed delta");
        };
        let context = crate::execution::RequestContext::default();
        let mut timing = crate::execution::PreflightTiming::new(&context);
        let work = run_profiled(
            &rpc,
            &provider,
            directory.path(),
            &request,
            &request.input,
            tx,
            cancel,
            Some(&mut timing),
            Some(reuse::Reuse {
                access: &owner,
                session: &mut session,
                continuation: Some(&mut continuation),
                defaults: Default::default(),
            }),
        );
        let (result, ()) = tokio::join!(work, drop_client);
        let summary = result.unwrap();
        let native = context.native_execution.get().unwrap();
        assert_eq!(
            native.thread,
            if replay {
                "rebuilt"
            } else if checkpoint.is_some() {
                "reused"
            } else {
                "new"
            }
        );
        assert_eq!(
            native.auto_compaction,
            matches!(
                case,
                "fresh_compaction" | "compaction" | "late_compaction" | "split_compaction"
            ),
            "{case}"
        );
        assert_eq!(summary.outcome, "cancelled", "{case}");
        assert!(!summary.interrupt_acknowledged);
        assert_eq!(summary.cleanup_confirmed, case != "timeout", "{case}");
        assert!(continuation.waiting.is_none());
        let eligible = matches!(case, "completed" | "sealed" | "stopped");
        assert_eq!(
            session.is_some(),
            eligible,
            "{case}, inherited: {}",
            checkpoint.is_some()
        );
        assert_eq!(continuation.can_recover_disconnect, eligible, "{case}");
        if case == "completed" {
            assert_eq!(summary.usage.unwrap().total_tokens, 12);
        }
        if let Some(s) = session {
            assert_eq!(s.native_checkpoint, checkpoint, "{case}");
            if replay {
                assert_eq!(s.wire.injected_items, request.input.len(), "{case}");
            }
            assert_eq!(
                s.continuation(&owner, &request, &request.input).unwrap(),
                None
            );
            let next = Request::parse(json!({"model":"m","input":"next"})).unwrap();
            let mut history = request.input.clone();
            let offset = history.len();
            history.extend(next.input);
            let matches = |items: &[Value]| s.continuation(&owner, &request, items).unwrap();
            if case != "stopped" {
                assert_eq!(
                    matches(&history),
                    None,
                    "unseen final item must prevent reuse"
                );
                history.insert(offset, reply.clone());
            }
            assert_eq!(matches(&history), Some(history.len() - 1));
            if replay {
                for field in ["id", "encrypted_content"] {
                    let mut modified = history.clone();
                    modified[1][field] = json!("different");
                    assert_eq!(matches(&modified), None, "{field}");
                }
                let mut other = owner.clone();
                other.key_id = uuid::Uuid::new_v4();
                assert_eq!(s.continuation(&other, &request, &history).unwrap(), None);
                let mut changed = request.clone();
                changed.client_session = Some([2; 32]);
                assert_eq!(s.continuation(&owner, &changed, &history).unwrap(), None);
                assert_eq!(matches(&history[..history.len() - 1]), None);
            }
            let mut changed = request.clone();
            changed.reasoning["effort"] = json!("high");
            let higher_effort = |items: &[Value]| s.continuation(&owner, &changed, items).unwrap();
            assert_eq!(higher_effort(&history), Some(history.len() - 1), "{case}");
            let mut edited = history.clone();
            edited[0]["content"][0]["text"] = json!("edited");
            assert_eq!(matches(&edited), None);
            assert_eq!(higher_effort(&edited), None);
            if case == "stopped" {
                history.insert(offset, reply);
            } else {
                history[offset].as_object_mut().unwrap().remove("id");
            }
            assert_eq!(matches(&history), None);
            assert_eq!(higher_effort(&history), None);
        }
        let _write = server.await.unwrap();
        rpc.close();
    }
}
