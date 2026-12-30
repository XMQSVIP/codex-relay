use super::*;
use crate::{inference::CancelOnDrop, provider::Provider, responses};
use futures_util::StreamExt;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[tokio::test]
async fn initial_live_input_does_not_consume_the_following_steer() {
    let (rpc, _requests) = Rpc::new();
    let (events, receiver) = crate::rpc::notifications::channel(12);
    let mut request = Request::parse(json!({"model":"m","input":"initial"})).unwrap();
    request.control = Some(Default::default());
    let mut prepared = PreparedTurn {
        guard: continuation::TurnGuard::new(
            rpc.clone(),
            "thread".into(),
            "turn".into(),
            receiver,
            None,
        ),
        wire_prefix: Default::default(),
        model_started_at: 0,
        directory: None,
        native_context: responses::reuse::Context::new(None),
        tracker: None,
        input_echoes: Some(InputEchoes::User(&request.input[0])),
        can_keep_tools: true,
        default_effort: None,
        default_summary: None,
        default_service_tier: None,
    };
    let mut state = TurnOutput {
        output: responses::events::Output::new(&request),
        steering: Default::default(),
        callbacks: vec![],
        turn_ended: false,
        clean_interrupt: false,
        transcript: Default::default(),
    };
    let client_id = uuid::Uuid::new_v4();
    for (text, id) in [("initial", None), ("extra", Some(client_id))] {
        let raw = json!({"type":"message","id":format!("msg_{text}"),"role":"user","content":[{"type":"input_text","text":text}]});
        let user = json!({"type":"userMessage","id":text,"clientId":id,"content":[{"type":"text","text":text,"text_elements":[]}]});
        for (method, item) in [
            ("rawResponseItem/completed", &raw),
            ("item/started", &user),
            ("item/completed", &user),
        ] {
            events.send(json!({"method":method,"params":{"threadId":"thread","turnId":"turn","item":item}})).unwrap();
        }
    }
    events.send(json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"completed"}}})).unwrap();
    let (tx, _rx) = mpsc::channel(16);
    collect(
        &rpc,
        &request,
        &tx,
        &CancellationToken::new(),
        &mut prepared,
        &mut state,
    )
    .await
    .unwrap();
    assert!(prepared.input_echoes.unwrap().confirmed());
    assert!(matches!(state.steering, super::super::Steering::Confirmed(id,_) if id == client_id));
    assert!(state.output.items().is_empty());
    rpc.close();
}

#[test]
fn queued_mail_is_input_only_for_an_exact_echo_after_the_results() {
    if !crate::native_cache::enabled() {
        return;
    }
    let r = Request::parse(
        json!({"model":"m","input":"first","tools":[{"type":"function","name":"echo"}]}),
    )
    .unwrap();
    let catalog = json!({"type":"additional_tools","role":"developer","tools":r.declared_tools()});
    let mail = json!({"type":"agent_message","id":"mail","author":"/root/a","recipient":"/root",
        "content":[{"type":"input_text","text":"answer"},{"type":"encrypted_content","encrypted_content":"opaque"}]});
    let result = json!({"type":"function_call_output","call_id":"a","output":"ok"});
    let call = continuation::Call {
        id: "a".into(),
        rpc_id: "1".into(),
        name: "echo".into(),
        namespace: None,
        custom: false,
        arguments: [0; 32],
    };
    for case in [
        "ok",
        "id",
        "author",
        "recipient",
        "text",
        "opaque",
        "hidden",
        "catalog",
    ] {
        let mut items = [result.clone(), catalog.clone(), mail.clone()];
        let mut actual = mail.clone();
        match case {
            "id" | "author" | "recipient" => actual[case] = json!("other"),
            "text" => actual["content"][0]["text"] = json!("changed"),
            "opaque" => actual["content"][1]["encrypted_content"] = json!("changed"),
            "hidden" => {
                actual["internal_chat_message_metadata_passthrough"] =
                    json!({"executed_tool_calls":[]})
            }
            "catalog" => items[1]["tools"][0]["name"] = json!("other"),
            _ => {}
        }
        let mut output = responses::events::Output::new(&r);
        let mut echoes = Some(InputEchoes::Tools(
            super::super::tool_echoes::ToolEchoes::new(std::slice::from_ref(&call), Some(&items)),
        ));
        let mut consume = |method, item| {
            consume_echo(
                &mut echoes,
                &json!({"method":method,"params":{"turnId":"t","item":item}}),
                "t",
                &mut output,
                &r,
            )
            .unwrap()
        };
        assert!(consume(
            "item/completed",
            json!({"type":"dynamicToolCall","id":"a","success":true,"status":"completed"})
        ));
        assert!(consume("rawResponseItem/completed", result.clone()));
        assert_eq!(
            consume("rawResponseItem/completed", actual),
            case == "ok",
            "{case}"
        );
        assert_eq!(echoes.unwrap().confirmed(), case == "ok");
        assert!(output.items().is_empty());
        if case == "ok" {
            assert!(output.register_finished(&mail).is_err());
        }
    }
}

#[tokio::test]
async fn late_queued_input_is_verified_through_the_interrupt_terminal() {
    for case in [
        "verified",
        "media",
        "missing_media",
        "missing",
        "changed",
        "duplicate_id",
    ] {
        let (client, peer) = tokio::io::duplex(8192);
        let (read, write) = tokio::io::split(client);
        let rpc = Rpc::from_io(read, write);
        let mut guard = continuation::TurnGuard::new(
            rpc.clone(),
            "thread".into(),
            "turn".into(),
            rpc.subscribe_thread("thread"),
            None,
        );
        let call = continuation::Call {
            id: "a".into(),
            rpc_id: "1".into(),
            name: "echo".into(),
            namespace: None,
            custom: false,
            arguments: [0; 32],
        };
        let result = if matches!(case, "media" | "missing_media") {
            json!([{"type":"input_image","image_url":"data:image/png;base64,YQ=="},
                   {"type":"input_audio","audio_url":"data:audio/wav;base64,YQ=="}])
        } else {
            json!("result")
        };
        let items = [
            json!({"type":"function_call_output","call_id":"a","output":result}),
            json!({"type":"message","role":"developer","content":[{"type":"input_text","text":"queued"}]}),
            json!({"type":"message","role":"user","content":[{"type":"input_text","text":"next"}]}),
        ];
        let mut echoes = Some(InputEchoes::Tools(
            super::super::tool_echoes::ToolEchoes::new(&[call], Some(&items)),
        ));
        let mut raw = items.clone();
        raw[0]["id"] = json!("fco_late");
        raw[1]["id"] = json!("state");
        let mut expected = responses::reuse::WireStep::new(crate::rpc::observation::Projection {
            lite: true,
            ..Default::default()
        });
        for item in &raw {
            expected.observe(
                "rawResponseItem/completed",
                &json!({"turnId":"turn","item":item}),
                "turn",
                false,
                true,
            );
        }
        let server = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(peer);
            let line = BufReader::new(read)
                .lines()
                .next_line()
                .await
                .unwrap()
                .unwrap();
            let frame: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(frame["method"], "turn/interrupt");
            let mut events = vec![
                json!({"id":frame["id"],"result":{}}),
                json!({"method":"item/completed","params":{"threadId":"thread","turnId":"turn",
                    "item":{"type":"dynamicToolCall","id":"a","success":true,"status":"completed"}}}),
            ];
            if case == "missing_media" {
                raw[0]["output"].as_array_mut().unwrap().pop();
            }
            if case == "changed" {
                raw[2]["role"] = json!("developer");
            }
            if case == "duplicate_id" {
                raw[2]["id"] = json!("state");
            }
            for item in raw.iter().take(if case == "missing" { 2 } else { 3 }) {
                events.push(json!({"method":"rawResponseItem/completed","params":{"threadId":"thread","turnId":"turn","item":item}}));
            }
            events.push(json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"interrupted"}}}));
            for event in events {
                write
                    .write_all(format!("{event}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let request = Request::parse(json!({"model":"m","input":"first"})).unwrap();
        let mut output = responses::events::Output::new(&request);
        let mut transcript = Transcript {
            safe: true,
            wire_step: Some(responses::reuse::WireStep::new(
                crate::rpc::observation::Projection {
                    lite: true,
                    ..Default::default()
                },
            )),
            ..Default::default()
        };
        let mut context = responses::reuse::Context::new(None);
        let terminal = transcript
            .drain_interrupt(
                &mut guard,
                &request,
                &mut output,
                None,
                &mut context,
                &mut echoes,
            )
            .await;
        server.await.unwrap();
        assert!(terminal.is_some());
        assert_eq!(
            matches!(terminal, Some(continuation::Terminal::Interrupted))
                && echoes.unwrap().confirmed(),
            matches!(case, "verified" | "media"),
            "{case}"
        );
        assert!(output.items().is_empty());
        assert!(transcript.budget_items.is_empty());
        if matches!(case, "verified" | "media") {
            let prefix = |step| {
                let mut wire = responses::reuse::WirePrefix::default();
                wire.extend(vec![], step, items.len(), true);
                wire
            };
            let actual = prefix(transcript.wire_step.unwrap());
            assert_ne!(actual, responses::reuse::WirePrefix::default());
            assert_eq!(actual, prefix(expected));
        }
        rpc.close();
    }
}

#[test]
fn only_assistant_messages_start_the_output_phase() {
    let raw = |role: Value| json!({"item":{"type":"message","role":role}});
    for role in [
        json!("user"),
        json!("developer"),
        json!("system"),
        Value::Null,
    ] {
        let echo = raw(role);
        for phase in [
            Phase::Initial,
            Phase::Reasoning(None),
            Phase::AfterInterimMessage,
            Phase::Tool,
            Phase::Finishing,
        ] {
            let before = phase.label();
            assert_eq!(
                phase
                    .observe("rawResponseItem/completed", &echo, true)
                    .label(),
                before
            );
        }
    }
    assert!(matches!(
        Phase::Initial.observe("rawResponseItem/completed", &raw(json!("assistant")), true),
        Phase::Message
    ));
}

#[tokio::test(start_paused = true)]
async fn interim_message_and_following_reasoning_share_one_idle_window() {
    let mut params = json!({"item":{"type":"message","role":"assistant","phase":"commentary",
        "content":[{"type":"output_text","text":"working"}]}});
    let observe = |p: &Value| Phase::Message.observe("rawResponseItem/completed", p, true);
    let phase = observe(&params);
    assert!(matches!(phase, Phase::AfterInterimMessage));
    let mut window = IdleWindow::default();
    let progress = Instant::now();
    let deadline = window.deadline(progress, &phase);
    tokio::time::advance(Duration::from_secs(10)).await;
    let phase = phase.observe("item/agentMessage/delta", &json!({"delta":""}), true);
    assert!(matches!(phase, Phase::AfterInterimMessage));
    let phase = phase.observe("item/started", &json!({"item":{"type":"reasoning"}}), true);
    assert!(matches!(phase, Phase::Reasoning(_)));
    assert_eq!(window.deadline(progress, &phase), deadline);
    assert!(matches!(
        phase.observe("item/agentMessage/delta", &json!({"delta":"result"}), true),
        Phase::Message
    ));
    params["item"]["status"] = json!("incomplete");
    assert!(matches!(observe(&params), Phase::Message));
    params["item"]["status"] = json!("completed");
    params["item"]["content"][0]["text"] = json!("");
    assert!(matches!(observe(&params), Phase::Message));
}

#[test]
fn short_wait_needs_a_matched_reasoning_item_and_client_tools() {
    let item = |id: &str| json!({"item":{"type":"reasoning","id":id,"summary":[]}});
    let start = |enabled| Phase::Initial.observe("item/started", &item("rs"), enabled);
    let done = "rawResponseItem/completed";
    let mut incomplete = item("rs");
    incomplete["item"]["status"] = json!("incomplete");
    for phase in [
        start(false).observe(done, &item("rs"), false),
        Phase::Initial.observe(done, &item("rs"), true),
        start(true).observe(done, &item("different"), true),
        start(true).observe(done, &incomplete, true),
        start(true).observe("item/completed", &item("rs"), true),
        start(true)
            .observe("item/started", &item("other"), true)
            .observe(done, &item("other"), true),
    ] {
        assert!(matches!(phase, Phase::Reasoning(_)));
    }
}

#[tokio::test(start_paused = true)]
async fn a_new_reasoning_item_restores_the_original_long_window() {
    let mut window = IdleWindow::default();
    let progress = Instant::now();
    let item = json!({"item":{"type":"reasoning","id":"rs","summary":[]}});
    let phase = Phase::Initial.observe("item/started", &item, true);
    let long = window.deadline(progress, &phase);
    tokio::time::advance(Duration::from_secs(10)).await;
    let phase = phase.observe(
        "item/reasoning/textDelta",
        &json!({"itemId":"rs","delta":"private"}),
        true,
    );
    let phase = phase.observe("rawResponseItem/completed", &item, true);
    assert!(matches!(phase, Phase::AfterReasoning { .. }));
    let short = window.deadline(progress, &phase);
    assert_eq!(
        short.0,
        progress + OUTPUT_IDLE_TIMEOUT.unwrap_or(Duration::from_secs(130))
    );
    tokio::time::advance(Duration::from_secs(5)).await;
    let phase = phase.observe("item/started", &item, true);
    let phase = phase.observe(
        "item/reasoning/summaryTextDelta",
        &json!({"itemId":"rs","delta":""}),
        true,
    );
    assert_eq!(window.deadline(progress, &phase), short);
    let next = json!({"item":{"type":"reasoning","id":"next"}});
    let phase = phase.observe("item/started", &next, true);
    assert!(matches!(phase, Phase::Reasoning(_)));
    assert_eq!(window.deadline(progress, &phase), long);
}

#[test]
fn output_idle_timeout_bounds_and_default() {
    for value in [None, Some(""), Some("invalid"), Some("29"), Some("1801")] {
        assert_eq!(output_idle_timeout(value), None);
    }
    assert_eq!(
        output_idle_timeout(Some("30")),
        Some(Duration::from_secs(30))
    );
    assert_eq!(
        output_idle_timeout(Some("180")),
        Some(Duration::from_secs(180))
    );
    assert_eq!(
        output_idle_timeout(Some("1800")),
        Some(Duration::from_secs(1800))
    );
}

#[tokio::test(start_paused = true)]
async fn only_output_gaps_limit_native_turns() {
    for case in [
        "silent",
        "thinking",
        "switch",
        "summary",
        "commentary",
        "partial_answer",
        "final_answer",
        "tool_start",
        "partial",
        "continuous",
        "late_stall",
    ] {
        let (client, peer) = tokio::io::duplex(65536);
        let (read, write) = tokio::io::split(client);
        let rpc = Rpc::from_io(read, write);
        let (read, mut write) = tokio::io::split(peer);
        let mut lines = BufReader::new(read).lines();
        let idle = OUTPUT_IDLE_TIMEOUT.unwrap_or(Duration::from_secs(300));
        let step = Duration::from_secs(idle.as_secs() * 2 / 3);
        // Continue past 30 minutes even at the shortest configured idle limit.
        let long_steps = (1800 / step.as_secs() + 1) as u32;
        let expected = match case {
            "silent" => idle,
            "thinking" => OUTPUT_IDLE_TIMEOUT.unwrap_or(step + Duration::from_secs(1200)),
            "tool_start" => OUTPUT_IDLE_TIMEOUT.unwrap_or(step + Duration::from_secs(120)),
            "summary" | "commentary" | "partial_answer" => {
                step + OUTPUT_IDLE_TIMEOUT.unwrap_or(Duration::from_secs(1200))
            }
            "final_answer" => step + idle,
            "switch" => step * 2 + idle,
            "partial" => step * 3 + idle,
            "continuous" => step * long_steps,
            _ => step * long_steps + idle,
        };
        let native = async {
            loop {
                let frame: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                let result = match frame["method"].as_str().unwrap() {
                    "thread/start" => {
                        json!({"thread":{"id":"thread"},"model":"m","modelProvider":"p","sandbox":{"type":"readOnly"},"approvalPolicy":"untrusted"})
                    }
                    "thread/inject_items" => json!({}),
                    "turn/start" => json!({"turn":{"id":"turn"}}),
                    other => panic!("unexpected operation {other}"),
                };
                let ack = json!({"id":frame["id"],"result":result});
                write
                    .write_all(format!("{ack}\n").as_bytes())
                    .await
                    .unwrap();
                if frame["method"] == "turn/start" {
                    break;
                }
            }
            let start = Instant::now();
            let mut index = 0;
            loop {
                let frame = tokio::select! {
                    line = lines.next_line() => line.unwrap().unwrap(),
                    _ = tokio::time::sleep(step) => {
                        index += 1;
                        let mut event = match (case, index) {
                            ("commentary" | "partial_answer" | "final_answer", 1) => json!({
                                "method":"rawResponseItem/completed","params":{"item":{
                                    "type":"message","role":"assistant","id":"msg","phase":case,
                                    "status":"completed","content":[{"type":"output_text","text":"text"}]
                                }}
                            }),
                            ("tool_start", _) => json!({"method":"item/started","params":{"item":{"type":"dynamicToolCall","id":"private-call"}}}),
                            ("switch", 1) if OUTPUT_IDLE_TIMEOUT.is_some() => json!({"method":"item/reasoning/summaryTextDelta","params":{"itemId":"rs","summaryIndex":0,"delta":"plan"}}),
                            ("switch", 1) | ("thinking", _) => json!({"method":"item/started","params":{"item":{"type":"reasoning","id":"rs"}}}),
                            ("partial" | "summary", 1) => json!({"method":"item/reasoning/summaryTextDelta","params":{"itemId":"rs","summaryIndex":0,"delta":"plan"}}),
                            ("partial" | "switch", 2) | ("continuous" | "late_stall", _) if index <= long_steps => json!({"method":"item/agentMessage/delta","params":{"itemId":"msg","delta":"text"}}),
                            ("partial", 3) => json!({"method":"rawResponseItem/completed","params":{"item":{"type":"function_call","id":"fc","call_id":"call","name":"echo","arguments":"{}"}}}),
                            _ => json!({"method":"thread/tokenUsage/updated","params":{}}),
                        };
                        event["params"]["threadId"] = json!("thread");
                        event["params"]["turnId"] = json!("turn");
                        if case == "silent" {
                            let other = json!({"method":"item/started","params":{"threadId":"thread","turnId":"other","item":{"type":"reasoning","id":"other"}}});
                            write.write_all(format!("{other}\n").as_bytes()).await.unwrap();
                        }
                        write.write_all(format!("{event}\n").as_bytes()).await.unwrap();
                        if case == "continuous" && index == long_steps {
                            let item = json!({"method":"rawResponseItem/completed","params":{"threadId":"thread","turnId":"turn",
                                "item":{"type":"message","id":"msg","role":"assistant","content":[{"type":"output_text","text":"text".repeat(index as usize)}]}}});
                            let end = json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"completed"}}});
                            write.write_all(format!("{item}\n{end}\n").as_bytes()).await.unwrap();
                            break start.elapsed();
                        }
                        continue;
                    }
                };
                let frame: Value = serde_json::from_str(&frame).unwrap();
                assert_ne!(case, "continuous", "active output must not be interrupted");
                assert_eq!(frame["method"], "turn/interrupt");
                assert_eq!(
                    frame["params"],
                    json!({"threadId":"thread","turnId":"turn"})
                );
                let elapsed = start.elapsed();
                let ack = json!({"id":frame["id"],"result":{}});
                let end = json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"interrupted"}}});
                write
                    .write_all(format!("{ack}\n{end}\n").as_bytes())
                    .await
                    .unwrap();
                break elapsed;
            }
        };
        let request = Request::parse(json!({"model":"m","input":"test","stream":true,
            "tools":[{"type":"function","name":"echo"}]}))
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
        let (tx, rx) = mpsc::channel(16);
        let cancel = CancellationToken::new();
        let mut stream = responses::sse::response(rx, CancelOnDrop(cancel.clone()))
            .into_body()
            .into_data_stream();
        let consumer = async {
            let mut progress = 0;
            let mut failed = 0;
            let mut completed = 0;
            while let Some(frame) = stream.next().await {
                let frame = frame.unwrap();
                let text = std::str::from_utf8(&frame).unwrap();
                if text.starts_with("event: response.in_progress") {
                    progress += 1;
                }
                if text.starts_with("event: response.failed") {
                    assert!(text.contains("UPSTREAM_TIMEOUT"));
                    failed += 1;
                }
                if text.starts_with("event: response.completed") {
                    completed += 1;
                }
            }
            assert!(progress > 1, "SSE heartbeats should keep flowing");
            assert_eq!(
                (completed, failed),
                if case == "continuous" { (1, 0) } else { (0, 1) }
            );
        };
        let work = responses::run(
            &rpc,
            &provider,
            directory.path(),
            &request,
            &request.input,
            tx,
            cancel,
        );
        let (result, elapsed, ()) =
            tokio::time::timeout(expected + Duration::from_secs(10), async {
                tokio::join!(work, native, consumer)
            })
            .await
            .expect("native response did not terminate");
        let summary = result.unwrap();
        if case == "continuous" {
            assert_eq!(summary.outcome, "completed");
            assert_eq!(summary.delta_count, long_steps);
            assert!(summary.error_code.is_none());
        } else {
            assert_eq!(summary.outcome, "failed");
            assert_eq!(summary.error_code.as_deref(), Some("UPSTREAM_TIMEOUT"));
            let message = summary.error_message.as_deref().unwrap();
            if matches!(case, "thinking" | "summary") {
                assert!(message.contains("等待推理后续输出"));
            } else if matches!(case, "commentary" | "partial_answer") {
                assert!(message.contains("等待中间消息后的下一步输出"), "{message}");
            } else if case == "final_answer" {
                assert!(message.contains("等待消息后续输出"));
            } else if case == "tool_start" {
                assert!(message.contains("等待工具调用完成") && !message.contains("private-call"));
            } else if case == "partial" {
                assert!(message.contains("等待工具调用响应结束"));
            }
        }
        assert!(summary.cleanup_confirmed && !summary.interrupt_acknowledged);
        assert_eq!(
            summary.first_delta_at.is_some(),
            !matches!(case, "silent" | "thinking" | "tool_start")
        );
        assert_eq!(
            summary.model_first_response_ms().is_some(),
            !matches!(case, "silent" | "tool_start")
        );
        assert!(
            elapsed >= expected && elapsed < expected + Duration::from_secs(1),
            "{case}: {elapsed:?}"
        );
        rpc.close();
        assert!(
            lines.next_line().await.unwrap().is_none(),
            "unexpected replay"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn exec_feedback_requires_one_matching_callback_and_never_replays_the_turn() {
    use responses::{execute::run_profiled, reuse};
    let request = Request::parse(json!({"model":"m","input":"run","parallel_tool_calls":false,
        "tools":[{"type":"namespace","name":"functions","description":"Client tools",
            "tools":[{"type":"custom","name":"exec","description":"Run code","format":{"type":"text"}}]}]}))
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
    let owner = crate::operations::ClientAccess {
        alternatives: vec![],
        group_models: vec![],
        denied_models: vec![],
        fast_mode: false,
        key_id: uuid::Uuid::new_v4(),
        group_id: uuid::Uuid::new_v4(),
        models: vec![],
    };
    for case in [
        "early",
        "late",
        "extra_field",
        "wrong_extra",
        "input_and_code",
        "repeat",
        "repeat_extra",
        "wrong_id",
        "wrong_args",
        "parallel",
        "missing",
        "no_boundary",
        "no_turn",
        "encrypted",
        "multiple_fields",
        "cancel",
        "incomplete",
        "duplicate",
        "duplicate_input",
        "duplicate_wrong_value",
        "duplicate_wrong_extra",
        "duplicate_trailing",
        "duplicate_encrypted",
        "duplicate_repeat",
        "duplicate_missing",
    ] {
        let (client, peer) = tokio::io::duplex(65536);
        let (read, write) = tokio::io::split(client);
        let rpc = Rpc::from_io(read, write);
        let (read, mut write) = tokio::io::split(peer);
        let mut lines = BufReader::new(read).lines();
        let cancel = CancellationToken::new();
        let native = async {
            let mut starts = 0;
            let mut replies = 0;
            let mut start = Instant::now();
            let item = |id: &str, args: &str| {
                json!({"method":"rawResponseItem/completed","params":{"threadId":"thread","turnId":"turn",
                "item":{"type":"function_call","id":format!("fc_{id}"),"call_id":id,"name":"exec","arguments":args}}})
            };
            let callback = |id: &str, args: Value| json!({"id":format!("rpc_{id}"),"method":"item/tool/call","params":{"threadId":"thread","turnId":"turn","callId":id,"tool":"exec","arguments":args}});
            let boundary = |id: &str| json!({"method":"rawResponse/completed","params":{"threadId":"thread","turnId":"turn","responseId":id,"usage":{"inputTokens":10,"outputTokens":2,"totalTokens":12}}});
            let duplicate_input = r#"{"input":"NEVER_DELIVER_THIS_FIRST","extra":"private","\u0069nput":"NEVER_DELIVER_THIS"}"#;
            let secret = match case {
                case if case.starts_with("duplicate_") => {
                    json!({"input":"NEVER_DELIVER_THIS","extra":"private"})
                }
                "extra_field" | "wrong_extra" | "repeat_extra" => {
                    json!({"input":"NEVER_DELIVER_THIS","extra":1})
                }
                "input_and_code" => json!({"input":"NEVER_DELIVER_THIS","code":"other"}),
                _ => json!({"unrecognized":"NEVER_DELIVER_THIS"}),
            };
            let expect_feedback = matches!(
                case,
                "early"
                    | "late"
                    | "extra_field"
                    | "repeat"
                    | "repeat_extra"
                    | "duplicate"
                    | "duplicate_input"
                    | "duplicate_repeat"
            );
            loop {
                let frame: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                let mut events = vec![json!({"id":frame["id"],"result":{}})];
                match frame["method"].as_str() {
                    Some("thread/start") => {
                        events[0]["result"] = json!({"thread":{"id":"thread"},"model":"m","modelProvider":"p","sandbox":{"type":"readOnly"},"approvalPolicy":"untrusted"})
                    }
                    Some("thread/inject_items") => {}
                    Some("turn/start") => {
                        starts += 1;
                        assert_eq!(starts, 1);
                        start = Instant::now();
                        events[0]["result"] = json!({"turn":{"id":"turn"}});
                        let mut raw = item("bad", &secret.to_string());
                        let mut cb = callback("bad", secret.clone());
                        if case.starts_with("duplicate_") {
                            raw = item("bad", duplicate_input);
                        }
                        match case {
                            "wrong_id" => cb["params"]["callId"] = json!("different"),
                            "wrong_args" => {
                                cb["params"]["arguments"] = json!({"unrecognized":"different"})
                            }
                            "wrong_extra" => cb["params"]["arguments"]["extra"] = json!(2),
                            "incomplete" => raw["params"]["item"]["status"] = json!("incomplete"),
                            "no_turn" => {
                                raw["params"].as_object_mut().unwrap().remove("turnId");
                            }
                            "encrypted" => {
                                raw["params"]["item"]["encrypted_function_args"] = json!("opaque")
                            }
                            "multiple_fields" => {
                                cb["params"]["arguments"]["other"] = json!(true);
                                raw["params"]["item"]["arguments"] =
                                    json!(cb["params"]["arguments"].to_string());
                            }
                            "duplicate" => {
                                raw["params"]["item"]["arguments"] = json!(
                                    r#"{"unrecognized":1,"unrecognized":"NEVER_DELIVER_THIS"}"#
                                )
                            }
                            "duplicate_wrong_value" => {
                                cb["params"]["arguments"]["input"] =
                                    json!("NEVER_DELIVER_THIS_FIRST")
                            }
                            "duplicate_wrong_extra" => {
                                cb["params"]["arguments"]["extra"] = json!("other")
                            }
                            "duplicate_trailing" => {
                                raw = item("bad", &format!("{duplicate_input}[]"))
                            }
                            "duplicate_encrypted" => {
                                raw["params"]["item"]["encrypted_content"] = json!("opaque")
                            }
                            "parallel" => events.push(callback("second", secret.clone())),
                            _ => {}
                        }
                        match case {
                            "missing" | "duplicate_missing" => {
                                events.extend([raw, boundary("first")])
                            }
                            "duplicate_input" => events.extend([raw, boundary("first"), cb]),
                            "cancel" | "no_boundary" => events.extend([raw, cb]),
                            "late" => {
                                // A completed compaction may precede the malformed call.
                                for method in ["item/started", "item/completed"] {
                                    events.push(json!({"method":method,"params":{"threadId":"thread","turnId":"turn",
                                        "item":{"type":"contextCompaction","id":"compact"}}}));
                                }
                                events.extend([raw, boundary("first"), cb]);
                            }
                            _ => events.extend([cb, raw, boundary("first")]),
                        }
                    }
                    None => {
                        replies += 1;
                        assert!(expect_feedback, "{case}");
                        assert_eq!(replies, 1);
                        assert_eq!(frame["id"], "rpc_bad");
                        assert_eq!(frame["result"]["success"], false);
                        let message = &frame["result"]["contentItems"][0]["text"];
                        assert!(message.as_str().unwrap().contains("not executed"));
                        assert!(message.as_str().unwrap().contains("input key only once"));
                        assert!(!frame.to_string().contains("NEVER_DELIVER_THIS"));
                        let next = if matches!(case, "repeat" | "repeat_extra" | "duplicate_repeat")
                        {
                            secret.clone()
                        } else {
                            json!({"input":"text(42)"})
                        };
                        let next_raw = if case == "duplicate_repeat" {
                            item("fresh", duplicate_input)
                        } else {
                            item("fresh", &next.to_string())
                        };
                        events = vec![
                            json!({"method":"rawResponseItem/completed","params":{"threadId":"thread","turnId":"turn","item":{"type":"function_call_output","call_id":"bad","output":message}}}),
                            callback("fresh", next.clone()),
                            next_raw,
                            boundary("second"),
                        ];
                    }
                    Some("turn/interrupt") => {
                        assert_eq!(starts, 1);
                        assert_eq!(replies, usize::from(expect_feedback), "{case}");
                        if matches!(case, "missing" | "no_boundary" | "duplicate_missing") {
                            assert_eq!(start.elapsed(), CALLBACK_GRACE);
                        }
                        events.push(json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"interrupted"}}}));
                    }
                    other => panic!("unexpected operation {other:?}"),
                }
                for event in events {
                    write
                        .write_all(format!("{event}\n").as_bytes())
                        .await
                        .unwrap();
                }
                if case == "cancel" && frame["method"] == "turn/start" {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    cancel.cancel();
                }
                if frame["method"] == "turn/interrupt" {
                    break;
                }
            }
        };
        let directory = tempfile::tempdir().unwrap();
        let mut session = None;
        let mut continuation = continuation::Continuation::default();
        let (tx, mut rx) = mpsc::channel(32);
        let run = run_profiled(
            &rpc,
            &provider,
            directory.path(),
            &request,
            &request.input,
            tx,
            cancel.clone(),
            None,
            Some(reuse::Reuse {
                access: &owner,
                session: &mut session,
                continuation: Some(&mut continuation),
                defaults: Default::default(),
            }),
        );
        let (summary, ()) =
            tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(run, native) })
                .await
                .unwrap_or_else(|_| panic!("stalled {case}"));
        let summary = summary.unwrap();
        assert!(summary.cleanup_confirmed, "{case}");
        assert!(
            session.is_none() && continuation.waiting.is_none(),
            "{case}"
        );
        let mut last = Value::Null;
        while let Some(event) = rx.recv().await {
            let text = event.to_string();
            assert!(
                !text.contains("NEVER_DELIVER_THIS")
                    && !text.contains("not executed")
                    && !text.contains("fc_bad")
            );
            last = event;
        }
        match case {
            "early" | "late" | "extra_field" | "duplicate" | "duplicate_input" => {
                assert_eq!(summary.outcome, "completed");
                let response = &last["response"];
                assert_eq!(response["usage"]["total_tokens"], 24);
                assert_eq!(response["output"].as_array().unwrap().len(), 1);
                assert_eq!(response["output"][0]["call_id"], "fresh");
                assert_eq!(response["output"][0]["input"], "text(42)");
            }
            "cancel" => assert_eq!(summary.outcome, "cancelled"),
            _ => {
                assert_eq!(
                    summary.error_code.as_deref(),
                    Some("UPSTREAM_INVALID_RESPONSE"),
                    "{case}"
                );
                assert_eq!(last["type"], "response.failed");
            }
        }
    }
}
