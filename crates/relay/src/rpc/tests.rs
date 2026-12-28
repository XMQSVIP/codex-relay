use super::*;
use crate::installation::NativeClientInfo;
use serde_json::json;
use std::{sync::atomic::Ordering, time::Duration};

// Decode only when the test consumes the frame so queue backpressure is real.
struct Frames(mpsc::Receiver<Frame>);

impl Frame {
    fn text(self) -> String {
        let Frame::Text(text) = self else {
            panic!("expected a buffered frame")
        };
        text
    }
}

fn test_rpc() -> (Rpc, Frames) {
    let (rpc, receiver) = Rpc::new();
    (rpc, Frames(receiver))
}

impl Frames {
    async fn recv(&mut self) -> Option<Value> {
        self.0
            .recv()
            .await
            .map(|frame| serde_json::from_str(&frame.text()).unwrap())
    }

    fn try_recv(&mut self) -> std::result::Result<Value, mpsc::error::TryRecvError> {
        self.0
            .try_recv()
            .map(|frame| serde_json::from_str(&frame.text()).unwrap())
    }
}

#[tokio::test]
async fn abandoned_chunks_cannot_merge_with_the_next_rpc_request() {
    use tokio::io::AsyncReadExt;
    let (client, mut server) = tokio::io::duplex(1024);
    let (reader, writer) = tokio::io::split(client);
    let rpc = Rpc::from_io(reader, writer);
    let (tx, rx) = mpsc::channel(1);
    rpc.inner.outgoing.try_send(Frame::Chunks(rx)).unwrap();
    rpc.inner
        .outgoing
        .try_send(Frame::Text("next".to_owned()))
        .unwrap();
    tx.send(b"{".to_vec()).await.unwrap();
    drop(tx);
    let mut bytes = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), server.read_to_end(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bytes, b"{");
    assert!(rpc.is_closed());
}

#[tokio::test]
async fn chunked_rpc_lines_preserve_split_unicode_crlf_and_following_responses() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (client, server) = tokio::io::duplex(8192);
    let (reader, writer) = tokio::io::split(client);
    let rpc = Rpc::from_io(reader, writer);
    let (reader, mut writer) = tokio::io::split(server);
    let mut reader = BufReader::new(reader).lines();
    for bytes in [256usize * 1024, 768 * 1024, 1] {
        let reply = async {
            let request: Value =
                serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
            let prefix = format!("{{\"id\":{},\"result\":\"", request["id"]);
            let text = format!("{}界", "x".repeat(bytes.saturating_sub(prefix.len() + 1)));
            let line = format!("{prefix}{text}\"}}\r\n");
            writer.write_all(line.as_bytes()).await.unwrap();
            text
        };
        let (result, text) = tokio::join!(rpc.request("test/line", json!({})), reply);
        assert_eq!(result.unwrap(), text);
    }
    rpc.close();
}

#[tokio::test]
async fn injected_fingerprints_are_opt_in_isolated_and_bounded() {
    let (rpc, _) = Rpc::new();
    let mut events = rpc.subscribe_thread("t");
    let mut other = rpc.subscribe_thread("other");
    let mut passive = rpc.subscribe_thread("t");
    events.capture_injection_observations(Default::default());
    other.capture_injection_observations(Default::default());
    let emit = |item: Value| {
        rpc.receive(
            &json!({"method":"rawResponseItem/completed","params":{
                "threadId":"t","turnId":"auto-compact-0","item":item
            }})
            .to_string(),
        )
        .unwrap();
    };
    let first = json!({"type":"reasoning","id":"rs_one","encrypted_content":"private"});
    emit(first.clone());
    emit(json!({"type":"configuration_update","reasoning":{"effort":"high"}}));
    for n in 0..item_ids::MAX_IDS {
        emit(json!({"id":format!("msg_{n}"),"role":"user","type":"message"}));
    }
    let seen = events.take_injection_observations().unwrap();
    assert_eq!(seen.len(), item_ids::MAX_IDS);
    assert_eq!(seen[0], observation::Observation::read(&first).unwrap());
    assert!(!format!("{:?}", seen[0]).contains("private"));
    assert!(other.take_injection_observations().unwrap().is_empty());
    assert!(passive.take_injection_observations().is_none());
    emit(first);
    assert!(events.take_injection_observations().is_none());
    for receiver in [&mut events, &mut passive, &mut other] {
        assert!(receiver.try_recv().is_err());
        assert!(receiver.take_injected_ids().is_empty());
    }
}

#[tokio::test]
async fn injection_ids_are_bounded_scoped_and_never_enter_the_event_queue() {
    let (rpc, _) = Rpc::new();
    let mut events = rpc.subscribe_thread("t");
    let mut other = rpc.subscribe_thread("other");
    let mut passive = rpc.subscribe_thread("t");
    events.capture_injected_ids();
    other.capture_injected_ids();
    let emit = |id: &str| {
        rpc.receive(
            &json!({"method":"rawResponseItem/completed","params":{
            "threadId":"t","turnId":"auto-compact-0","item":{"type":"function_call",
            "name":"echo","call_id":"call","id":id,"arguments":"private"}}})
            .to_string(),
        )
        .unwrap();
    };
    for invalid in [
        "at_catalog",
        "fc_",
        "fc_bad id",
        &format!("fc_{}", "a".repeat(126)),
    ] {
        emit(invalid);
    }
    for n in 0..item_ids::MAX_IDS + 1 {
        emit(&format!("fc_{n}"));
    }
    let ids = events.take_injected_ids();
    assert_eq!(ids.len(), item_ids::MAX_IDS);
    assert_eq!(&*ids[0].id, "fc_0");
    emit("fc_late");
    for receiver in [&mut events, &mut passive, &mut other] {
        assert!(receiver.try_recv().is_err());
        assert!(receiver.take_injected_ids().is_empty());
    }
}

#[tokio::test]
async fn replacement_window_stamps_only_fill_missing_fields_from_unique_thread_echoes() {
    use std::borrow::Cow;

    const META: &str = "internal_chat_message_metadata_passthrough";
    let (rpc, _) = Rpc::new();
    let mut events = rpc.subscribe_thread("t");
    let mut passive = rpc.subscribe_thread("t");
    let message = json!({"type":"message", "id":"msg_a", "role":"developer",
        (META):{"turn_id":uuid::Uuid::new_v4(), "content_item_kinds":["model.base_instructions"]}});
    let summary = json!({"type":"compaction", "id":"cmp_a", "encrypted_content":"opaque"});
    let mut items = [Cow::Borrowed(&message), Cow::Borrowed(&summary)];
    assert!(item_ids::InjectionStamps::missing(&items[..1]).is_none());
    let missing = item_ids::InjectionStamps::missing(&items).unwrap();
    events.capture_injection_stamps(missing.clone());
    let emit = |thread: &str, item: &Value| {
        rpc.receive(
            &json!({"method":"rawResponseItem/completed", "params":{
            "threadId":thread, "turnId":"auto-compact-2", "item":item}})
            .to_string(),
        )
        .unwrap();
    };
    let mut stamped = message.clone();
    stamped[META]["create_time"] = json!(12.5);
    stamped[META]["extra"] = json!("private");
    let mut compact = summary.clone();
    compact[META] = json!({"turn_id":"auto-compact-2", "extra":"private"});
    emit("other", &stamped);
    emit("t", &stamped);
    emit("t", &compact);
    let captured = events.take_injection_stamps().unwrap();
    for item in &mut items {
        captured.restore(item);
    }
    assert_eq!(items[0][META]["create_time"], 12.5);
    assert_eq!(
        items[0][META]["content_item_kinds"],
        message[META]["content_item_kinds"]
    );
    assert!(items[0][META].get("extra").is_none());
    assert_eq!(items[1][META], json!({"turn_id":"auto-compact-2"}));
    assert!(message[META].get("create_time").is_none());
    assert!(passive.take_injection_stamps().is_none());
    assert!(events.try_recv().is_err() && passive.try_recv().is_err());

    items[0].to_mut()[META]["create_time"] = json!(77);
    captured.restore(&mut items[0]);
    assert_eq!(items[0][META]["create_time"], 77);
    events.capture_injection_stamps(missing);
    emit("t", &stamped);
    emit("t", &stamped);
    compact[META]["turn_id"] = json!("unconfirmed");
    emit("t", &compact);
    let ambiguous = events.take_injection_stamps().unwrap();
    for original in [&message, &summary] {
        let mut copy = Cow::Borrowed(original);
        ambiguous.restore(&mut copy);
        assert!(matches!(copy, Cow::Borrowed(_)));
    }
}

#[tokio::test]
async fn large_text_and_tool_definitions_survive_native_echoes() {
    let (rpc, mut frames) = Rpc::with_limit(usize::MAX);
    let mut events = rpc.subscribe_thread("t");
    for (method, params, item_type) in [
        (
            "thread/start",
            json!({"dynamicTools":[{"type":"function","name":"test","description":"d".repeat(MAX_BYTES),"inputSchema":{"type":"object"}}]}),
            "additional_tools",
        ),
        (
            "thread/inject_items",
            json!({"threadId":"t","items":[{"type":"message","role":"user","content":[{"type":"input_text","text":"x".repeat(MAX_BYTES)}]}]}),
            "message",
        ),
    ] {
        let reply = async {
            let wire = frames.recv().await.unwrap().text();
            assert!(wire.len() > MAX_BYTES);
            let frame: Value = serde_json::from_str(&wire).unwrap();
            assert_eq!(frame["method"], method);
            let echo = json!({"method":"rawResponseItem/completed","params":{"threadId":"t","turnId":"auto-compact-0","item":{"type":item_type,"data":"x".repeat(MAX_BYTES)}}});
            rpc.receive(&echo.to_string()).unwrap();
            rpc.receive(&json!({"id":frame["id"],"result":{}}).to_string())
                .unwrap();
        };
        let (result, ()) = tokio::join!(rpc.request(method, params), reply);
        result.unwrap();
        assert!(events.try_recv().is_err());
    }
    assert!(rpc.inner.pending.lock().unwrap().is_empty());
}

#[tokio::test]
async fn checked_frame_size_matches_escaped_wire_bytes_before_enqueue() {
    let (rpc, mut frames) = Rpc::new();
    let method = "test/size";
    let prefix = "界\n\"\\";
    let envelope =
        json!({"id":uuid::Uuid::nil().to_string(), "method":method,"params":{"text":prefix}});
    let room = MAX_BYTES - envelope.to_string().len();
    let params = |len| json!({"text":format!("{prefix}{}", "x".repeat(len))});
    let error = rpc.request(method, params(room + 1)).await.unwrap_err();
    assert_eq!(error.code, "RPC_SIZE");
    assert!(frames.try_recv().is_err());
    assert!(rpc.inner.pending.lock().unwrap().is_empty());

    let reply = async {
        let wire = frames.recv().await.unwrap().text();
        assert_eq!(wire.len(), MAX_BYTES);
        let frame: Value = serde_json::from_str(&wire).unwrap();
        assert_eq!(frame["params"], params(room));
        rpc.receive(&json!({"id":frame["id"],"result":{}}).to_string())
            .unwrap();
    };
    let (result, ()) = tokio::join!(rpc.request(method, params(room)), reply);
    result.unwrap();
    assert!(rpc.inner.pending.lock().unwrap().is_empty());
}

struct ReplyBatch {
    rpc: Rpc,
    outgoing: Frames,
    access: crate::operations::ClientAccess,
    directory: tempfile::TempDir,
    session: Option<crate::responses::reuse::Session>,
    continuation: crate::responses::continuation::Continuation,
    request: crate::responses::Request,
    provider: crate::provider::Provider,
}

async fn reply_batch() -> ReplyBatch {
    use crate::responses::{Request, continuation, reuse::Session};

    let (rpc, outgoing) = test_rpc();
    rpc.enable_client_tools();
    let mut events = rpc.subscribe_thread("thread");
    let tools = json!([{"type":"function","name":"echo"}]);
    let first = Request::parse(json!({"model":"m","input":"first","tools":tools})).unwrap();
    let calls: Vec<_> = ["first", "second"].into_iter().map(|id| {
        json!({"type":"function_call","id":format!("fc_{id}"),"call_id":id,"name":"echo","arguments":"{}","status":"completed"})
    }).collect();
    let access = crate::operations::ClientAccess {
        alternatives: vec![],
        group_models: vec![],
        denied_models: vec![],
        fast_mode: false,
        key_id: uuid::Uuid::new_v4(),
        group_id: uuid::Uuid::new_v4(),
        models: vec![],
    };
    let directory = tempfile::tempdir().unwrap();
    let mut session = Session::new(
        "thread".into(),
        directory.path().into(),
        &access,
        &first,
        &first.input,
        &calls,
    )
    .unwrap();
    for id in ["first", "second"] {
        rpc.receive(&json!({"id":format!("callback_{id}"),"method":"item/tool/call","params":{"threadId":"thread","turnId":"turn","callId":id,"tool":"echo","arguments":{}}}).to_string()).unwrap();
        session
            .calls
            .push(continuation::callback(&first, &events.recv().await.unwrap()).unwrap());
    }
    let continuation = continuation::Continuation {
        incoming: Some(continuation::Waiting::new(continuation::TurnGuard::new(
            rpc.clone(),
            "thread".into(),
            "turn".into(),
            events,
            None,
        ))),
        ..Default::default()
    };
    let mut history = first.input;
    history.extend(calls);
    for id in ["first", "second"] {
        history.push(json!({"type":"function_call_output","call_id":id,"output":"result"}));
    }
    let request = Request::parse(json!({"model":"m","input":history,"tools":tools})).unwrap();
    let provider = crate::provider::Provider {
        execution: Default::default(),
        id: "p".into(),
        model: "m".into(),
        base_url: "http://127.0.0.1/v1".into(),
        auth: "api-key".into(),
        forward_headers: vec![],
        required_headers: vec![],
        mcp_servers: vec![],
    };
    // Exactly one result can be submitted before the batch blocks.
    for _ in 1..rpc.inner.outgoing.max_capacity() {
        rpc.inner
            .outgoing
            .try_send(json!({"fixture":true}).to_string().into())
            .unwrap();
    }
    ReplyBatch {
        rpc,
        outgoing,
        access,
        directory,
        session: Some(session),
        continuation,
        request,
        provider,
    }
}

#[tokio::test]
async fn later_tool_replies_recheck_lifetime_after_waiting_for_capacity() {
    if !crate::native_cache::enabled() {
        return;
    }
    for case in [
        "terminal",
        "closed",
        "compaction",
        "compacted",
        "lagged",
        "cancel",
        "disconnected",
        "rpc_closed",
    ] {
        let ReplyBatch {
            rpc,
            mut outgoing,
            access,
            directory,
            mut session,
            mut continuation,
            request,
            provider,
        } = reply_batch().await;
        let (tx, rx) = mpsc::channel(16);
        let mut rx = Some(rx);
        let cancel = CancellationToken::new();
        let work = crate::responses::run_profiled(
            &rpc,
            &provider,
            directory.path(),
            &request,
            &request.input,
            tx,
            cancel.clone(),
            None,
            Some(crate::responses::reuse::Reuse {
                defaults: Default::default(),
                access: &access,
                session: &mut session,
                continuation: Some(&mut continuation),
            }),
        );
        tokio::pin!(work);
        assert!(futures_util::poll!(&mut work).is_pending());
        assert_eq!(rpc.inner.outgoing.capacity(), 0);
        assert_eq!(rpc.inner.tool_calls.lock().unwrap().len(), 1);
        let invalidation = match case {
            "terminal" => Some(
                json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"completed"}}}),
            ),
            "closed" => Some(json!({"method":"thread/closed","params":{"threadId":"thread"}})),
            "compaction" => Some(
                json!({"method":"item/started","params":{"threadId":"thread","turnId":"turn","item":{"id":"compact","type":"contextCompaction"}}}),
            ),
            "compacted" => Some(
                json!({"method":"thread/compacted","params":{"threadId":"thread","turnId":"turn"}}),
            ),
            "lagged" => {
                for _ in 0..=notifications::MAX_EVENTS {
                    rpc.receive(
                        &json!({"method":"thread/status/changed","params":{"threadId":"thread"}})
                            .to_string(),
                    )
                    .unwrap();
                }
                None
            }
            "cancel" => {
                cancel.cancel();
                None
            }
            "disconnected" => {
                drop(rx.take());
                None
            }
            "rpc_closed" => {
                rpc.close();
                None
            }
            _ => unreachable!(),
        };
        if let Some(event) = invalidation {
            rpc.receive(&event.to_string()).unwrap();
        }
        assert_eq!(outgoing.recv().await.unwrap()["fixture"], true);
        let error = work.await.unwrap_err();
        assert_eq!(
            error.code,
            match case {
                "cancel" => "REQUEST_CANCELLED",
                "disconnected" => "STREAM_CONSUMER_CLOSED",
                "rpc_closed" => "RPC_CLOSED",
                _ => "NATIVE_TURN_UNAVAILABLE",
            },
            "{case}"
        );
        let mut submitted = Vec::new();
        while let Ok(frame) = outgoing.try_recv() {
            if frame.get("result").is_some() {
                submitted.push(frame["id"].clone());
            }
        }
        assert_eq!(submitted, vec![json!("callback_first")], "{case}");
        assert!(
            rpc.inner
                .tool_calls
                .lock()
                .unwrap()
                .contains_key("\"callback_second\""),
            "{case}: unsent callback remains owned for cleanup"
        );
        rpc.close();
    }
}

#[tokio::test]
async fn reply_batch_observer_preserves_echoes_output_usage_and_new_callbacks_for_collection() {
    if !crate::native_cache::enabled() {
        return;
    }
    for new_callback in [false, true] {
        let ReplyBatch {
            rpc,
            mut outgoing,
            access,
            directory,
            mut session,
            mut continuation,
            request,
            provider,
        } = reply_batch().await;
        let (tx, mut rx) = mpsc::channel(32);
        let work = crate::responses::run_profiled(
            &rpc,
            &provider,
            directory.path(),
            &request,
            &request.input,
            tx,
            CancellationToken::new(),
            None,
            Some(crate::responses::reuse::Reuse {
                defaults: Default::default(),
                access: &access,
                session: &mut session,
                continuation: Some(&mut continuation),
            }),
        );
        tokio::pin!(work);
        assert!(futures_util::poll!(&mut work).is_pending());
        for event in [
            json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"other","status":"completed"}}}),
            json!({"method":"rawResponseItem/completed","params":{"threadId":"thread","turnId":"turn","item":{"type":"function_call_output","call_id":"first","output":"result"}}}),
            json!({"method":"item/agentMessage/delta","params":{"threadId":"thread","turnId":"turn","itemId":"msg","delta":"kept "}}),
            json!({"method":"rawResponseItem/completed","params":{"threadId":"thread","turnId":"turn","item":{"type":"message","id":"msg","role":"assistant","content":[{"type":"output_text","text":"kept output"}]}}}),
        ] {
            rpc.receive(&event.to_string()).unwrap();
        }
        if new_callback {
            rpc.receive(&json!({"method":"rawResponseItem/completed","params":{"threadId":"thread","turnId":"turn","item":{"type":"function_call","id":"fc_next","call_id":"next","name":"echo","arguments":"{}"}}}).to_string()).unwrap();
            rpc.receive(&json!({"id":"callback_next","method":"item/tool/call","params":{"threadId":"thread","turnId":"turn","callId":"next","tool":"echo","arguments":{}}}).to_string()).unwrap();
        }
        rpc.receive(&json!({"method":"rawResponse/completed","params":{"threadId":"thread","turnId":"turn","usage":{"inputTokens":10,"outputTokens":2,"totalTokens":12}}}).to_string()).unwrap();
        assert_eq!(outgoing.recv().await.unwrap()["fixture"], true);
        if !new_callback {
            // The final reply hands the original receiver directly to collection.
            assert!(futures_util::poll!(&mut work).is_pending());
            rpc.receive(&json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"completed"}}}).to_string()).unwrap();
        }
        let summary = work.await.unwrap();
        assert_eq!(summary.outcome, "completed");
        assert_eq!(summary.cleanup_confirmed, !new_callback);
        assert_eq!(summary.usage.unwrap().total_tokens, 12);
        let mut terminal = Value::Null;
        while let Ok(event) = rx.try_recv() {
            if event["type"] == "response.completed" {
                terminal = event["response"].clone();
            }
        }
        assert_eq!(terminal["output"][0]["content"][0]["text"], "kept output");
        let calls: Vec<_> = terminal["output"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "function_call")
            .collect();
        assert_eq!(calls.len(), usize::from(new_callback));
        if new_callback {
            assert_eq!(calls[0]["call_id"], "next");
        }
        let mut submitted = Vec::new();
        while let Ok(frame) = outgoing.try_recv() {
            if frame.get("result").is_some() {
                submitted.push(frame["id"].clone());
            }
        }
        assert_eq!(
            submitted,
            vec![json!("callback_first"), json!("callback_second")]
        );
        rpc.close();
    }
}

#[tokio::test]
async fn blocked_tool_reply_checks_validity_only_after_capacity_is_available() {
    let (rpc, mut outgoing) = test_rpc();
    let _events = rpc.subscribe();
    rpc.enable_client_tools();
    rpc.receive(&json!({"id":"callback","method":"item/tool/call","params":{"threadId":"t","callId":"call","tool":"echo","arguments":{}}}).to_string()).unwrap();
    let capacity = rpc.inner.outgoing.max_capacity();
    for _ in 0..capacity {
        rpc.inner
            .outgoing
            .try_send(json!({"fixture":true}).to_string().into())
            .unwrap();
    }
    let valid = std::sync::atomic::AtomicBool::new(true);
    let checked = std::sync::atomic::AtomicUsize::new(0);
    let reply = rpc.answer_tool_checked(json!("callback"), json!({"success":true}), || {
        checked.fetch_add(1, Ordering::SeqCst);
        if valid.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(Error::new("NATIVE_TURN_UNAVAILABLE", "fixture"))
        }
    });
    tokio::pin!(reply);
    assert!(futures_util::poll!(&mut reply).is_pending());
    assert_eq!(checked.load(Ordering::SeqCst), 0);
    assert_eq!(rpc.inner.tool_calls.lock().unwrap().len(), 1);
    valid.store(false, Ordering::SeqCst);
    outgoing.recv().await.unwrap();
    assert_eq!(reply.await.unwrap_err().code, "NATIVE_TURN_UNAVAILABLE");
    assert_eq!(checked.load(Ordering::SeqCst), 1);
    assert_eq!(
        rpc.inner.outgoing.capacity(),
        1,
        "failed validation must return the reserved queue slot"
    );
    assert_eq!(
        rpc.inner.tool_calls.lock().unwrap().len(),
        1,
        "the callback remains owned until cleanup"
    );
    while let Ok(message) = outgoing.try_recv() {
        assert_eq!(message["fixture"], true);
    }
    rpc.clear_thread_tool_callbacks("t");
    assert!(rpc.answer_tool(json!("callback"), json!({})).await.is_err());
    assert!(outgoing.try_recv().is_err());
}

#[tokio::test]
async fn responses_thread_applies_account_location_without_rewriting_fixed_instructions() {
    let (rpc, mut outgoing) = test_rpc();
    rpc.set_location(Some(crate::account_location::Location {
        timezone: "UTC".into(),
        ..Default::default()
    }));
    let instructions = "<codex_apps_client_time_context><timezone>Asia/Shanghai</timezone><current_date>2000-01-01</current_date></codex_apps_client_time_context>";
    let params = json!({"developerInstructions":instructions});
    let (result, ()) = tokio::join!(rpc.preconnect_responses_thread(params.clone()), async {
        let request = outgoing.recv().await.unwrap();
        assert_eq!(request["method"], "thread/start");
        assert_eq!(request["params"]["developerInstructions"], instructions);
        assert_eq!(
            request["params"]["config"]["include_environment_context_time"],
            false
        );
        assert_eq!(
            request["params"]["config"]["tools.web_search.location"]["timezone"],
            "UTC"
        );
        rpc.receive(&json!({"id":request["id"],"result":{}}).to_string())
            .unwrap();
    });
    result.unwrap();
    let (result, ()) = tokio::join!(rpc.request("thread/start", params), async {
        let request = outgoing.recv().await.unwrap();
        assert!(
            request["params"]["developerInstructions"]
                .as_str()
                .unwrap()
                .contains("<timezone>UTC</timezone>")
        );
        rpc.receive(&json!({"id":request["id"],"result":{}}).to_string())
            .unwrap();
    });
    result.unwrap();
}

#[tokio::test]
async fn checked_submission_revalidates_after_context_injection_without_leaking_pending_rpc() {
    let (rpc, mut outgoing) = test_rpc();
    rpc.set_location(Some(crate::account_location::Location {
        timezone: "UTC".into(),
        ..Default::default()
    }));
    let cancel = CancellationToken::new();
    let checked = rpc.request_checked("turn/start", json!({"threadId":"t","input":[]}), || {
        if cancel.is_cancelled() {
            Err(Error::new("REQUEST_CANCELLED", "fixture"))
        } else {
            Ok(())
        }
    });
    let (result, ()) = tokio::join!(checked, async {
        let request = outgoing.recv().await.unwrap();
        assert_eq!(request["method"], "thread/inject_items");
        cancel.cancel();
        rpc.receive(&json!({"id":request["id"],"result":{}}).to_string())
            .unwrap();
    });
    assert_eq!(result.unwrap_err().code, "REQUEST_CANCELLED");
    assert!(
        outgoing.try_recv().is_err(),
        "turn/start must not be sent after cancellation"
    );
    assert!(rpc.inner.pending.lock().unwrap().is_empty());
    let (result, ()) = tokio::join!(rpc.request("config/read", json!({})), async {
        let request = outgoing.recv().await.unwrap();
        assert_eq!(request["method"], "config/read");
        rpc.receive(&json!({"id":request["id"],"result":{"ok":true}}).to_string())
            .unwrap();
    });
    assert_eq!(result.unwrap()["ok"], true);
    assert!(rpc.inner.pending.lock().unwrap().is_empty());
}

#[tokio::test]
async fn shared_threads_isolate_events_callback_cleanup_and_rejection() {
    let (rpc, mut outgoing) = test_rpc();
    rpc.enable_client_tools();
    let mut first = rpc.subscribe_thread("first");
    let mut second = rpc.subscribe_thread("second");
    for (id, thread) in [(1, "first"), (2, "second")] {
        rpc.receive(
            &json!({"id":id,"method":"item/tool/call","params":{"threadId":thread,"tool":"echo"}})
                .to_string(),
        )
        .unwrap();
    }
    assert_eq!(first.recv().await.unwrap()["id"], 1);
    assert_eq!(second.recv().await.unwrap()["id"], 2);
    rpc.clear_thread_tool_callbacks("first");
    rpc.answer_tool(json!(2), json!({"success":true}))
        .await
        .unwrap();
    assert_eq!(outgoing.recv().await.unwrap()["id"], 2);
    assert!(rpc.answer_tool(json!(1), json!({})).await.is_err());
    // Flooding a sibling cannot overrun this thread's notification buffer.
    for _ in 0..1024 {
        rpc.receive(
            &json!({"method":"item/agentMessage/delta","params":{"threadId":"first","delta":"x"}})
                .to_string(),
        )
        .unwrap();
    }
    assert!(matches!(
        second.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
    rpc.receive(
        &json!({"id":3,"method":"unknown/callback","params":{"threadId":"first"}}).to_string(),
    )
    .unwrap();
    assert!(matches!(
        second.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
    rpc.close();
    tokio::time::timeout(Duration::from_millis(100), rpc.closed())
        .await
        .unwrap();
}

#[tokio::test]
async fn host_time_callback_returns_unix_seconds_without_downstream_events() {
    let (rpc, mut messages) = test_rpc();
    let mut events = rpc.subscribe();
    for id in [json!(17), json!("time-request")] {
        let before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        rpc.receive(
            &json!({"id":id,"method":"currentTime/read","params":{"threadId":"synthetic-thread"}})
                .to_string(),
        )
        .unwrap();
        let reply = messages.recv().await.unwrap();
        let after = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert_eq!(reply["id"], id);
        let seconds = reply["result"]["currentTimeAt"].as_u64().unwrap();
        assert!((before..=after).contains(&seconds));
    }
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn malformed_host_callbacks_cannot_become_downstream_notifications() {
    let (rpc, mut messages) = test_rpc();
    let mut events = rpc.subscribe();
    for params in [
        json!(null),
        json!({}),
        json!({"threadId":false}),
        json!({"threadId":""}),
    ] {
        rpc.receive(&json!({"id":1,"method":"currentTime/read","params":params}).to_string())
            .unwrap();
        assert_eq!(messages.recv().await.unwrap()["error"]["code"], -32602);
    }
    for method in ["currentTime/read", "attestation/generate"] {
        for id in [None, Some(json!(null)), Some(json!({"secret":"private"}))] {
            let mut request = json!({"method":method,"params":{"secret":"private"}});
            if let Some(id) = id {
                request["id"] = id;
            }
            assert_eq!(
                rpc.receive(&request.to_string()).unwrap_err().code,
                "RPC_PROTOCOL"
            );
        }
    }
    assert!(messages.try_recv().is_err());
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn auth_refresh_is_private_and_cannot_use_a_different_account() {
    let (rpc, mut messages) = test_rpc();
    let mut events = rpc.subscribe();
    rpc.set_auth_refresh(|previous| {
        Box::pin(async move {
            if previous.as_deref() != Some("account-a") {
                return Err(Error::new(
                    "OAUTH_IDENTITY_CHANGED",
                    "synthetic private error",
                ));
            }
            Ok(json!({"accessToken":"synthetic-private-token","chatgptAccountId":"account-a"}))
        })
    });
    rpc.receive(r#"{"id":"auth-1","method":"account/chatgptAuthTokens/refresh","params":{"previousAccountId":"account-a"}}"#).unwrap();
    assert_eq!(
        messages.recv().await.unwrap()["result"]["accessToken"],
        "synthetic-private-token"
    );
    assert!(events.try_recv().is_err());
    tokio::task::yield_now().await;
    rpc.receive(r#"{"id":"auth-2","method":"account/chatgptAuthTokens/refresh","params":{"previousAccountId":"account-b"}}"#).unwrap();
    let denied = messages.recv().await.unwrap();
    assert_eq!(denied["error"]["code"], -32001);
    assert!(!denied.to_string().contains("synthetic private"));
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn initializes_with_native_metadata_and_notifies_only_after_acknowledgment() {
    for enabled in [false, true] {
        let (rpc, mut messages) = test_rpc();
        if enabled {
            rpc.set_attestation_provider(|| Box::pin(async { Ok("synthetic-proof".into()) }));
        }
        let client_info = NativeClientInfo {
            name: "codex_desktop".into(),
            title: "Codex Desktop".into(),
            version: "26.1016.51333".into(),
        };
        let expected = serde_json::to_value(&client_info).unwrap();
        let task_rpc = rpc.clone();
        let task = tokio::spawn(async move { task_rpc.initialize(&client_info).await });
        let request = messages.recv().await.unwrap();
        assert_eq!(request["method"], "initialize");
        assert_eq!(request["params"]["clientInfo"], expected);
        assert_eq!(
            request["params"]["capabilities"],
            json!({"experimentalApi":true,"requestAttestation":enabled})
        );
        assert!(messages.try_recv().is_err());
        rpc.receive(
            &json!({"id":request["id"],"result":{"userAgent":"native-response"}}).to_string(),
        )
        .unwrap();
        assert_eq!(task.await.unwrap().unwrap()["userAgent"], "native-response");
        assert_eq!(messages.recv().await.unwrap()["method"], "initialized");
        assert!(messages.try_recv().is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn startup_allows_slow_auth_refresh_without_replaying_initialize() {
    let (rpc, mut frames) = test_rpc();
    let info = NativeClientInfo {
        name: "codex_desktop".into(),
        title: "Codex Desktop".into(),
        version: "0.179.0".into(),
    };
    let mut startup = Box::pin(rpc.initialize_on_start(&info));
    assert!(futures_util::poll!(&mut startup).is_pending());
    let request = frames.try_recv().unwrap();
    assert_eq!(request["method"], "initialize");
    tokio::time::advance(Duration::from_secs(35)).await;
    assert!(futures_util::poll!(&mut startup).is_pending());
    assert!(frames.try_recv().is_err());
    rpc.receive(&json!({"id":request["id"],"result":{}}).to_string())
        .unwrap();
    startup.await.unwrap();
    assert_eq!(frames.try_recv().unwrap()["method"], "initialized");

    for (startup, seconds) in [(true, 60), (false, 15)] {
        let (rpc, mut frames) = test_rpc();
        let start = tokio::time::Instant::now();
        let result = if startup {
            rpc.initialize_on_start(&info).await
        } else {
            rpc.initialize(&info).await
        };
        let error = result.unwrap_err();
        assert_eq!(error.code, "RPC_TIMEOUT");
        assert_eq!(start.elapsed(), Duration::from_secs(seconds));
        if startup {
            assert!(error.message.contains("账户代理"));
        }
        assert_eq!(frames.try_recv().unwrap()["method"], "initialize");
        assert!(frames.try_recv().is_err());
        assert!(rpc.inner.pending.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn attestation_proof_is_private_and_preserves_callback_id() {
    let (rpc, mut messages) = test_rpc();
    let mut events = rpc.subscribe();
    rpc.set_attestation_provider(|| Box::pin(async { Ok("synthetic-private-proof".into()) }));
    for id in [json!(42), json!("proof-request")] {
        rpc.receive(&json!({"id":id,"method":"attestation/generate","params":{}}).to_string())
            .unwrap();
        let response = messages.recv().await.unwrap();
        assert_eq!(
            response,
            json!({"id":id,"result":{"token":"synthetic-private-proof"}})
        );
        tokio::task::yield_now().await;
    }
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn unavailable_and_invalid_attestation_never_reaches_api_events() {
    let (rpc, mut messages) = test_rpc();
    let mut events = rpc.subscribe();
    rpc.receive(r#"{"id":1,"method":"attestation/generate","params":{}}"#)
        .unwrap();
    assert_eq!(messages.recv().await.unwrap()["error"]["code"], -32001);
    // A caller cannot submit a token through callback parameters.
    rpc.receive(r#"{"id":2,"method":"attestation/generate","params":{"token":"never-forward"}}"#)
        .unwrap();
    let response = messages.recv().await.unwrap();
    assert_eq!(response["error"]["code"], -32602);
    assert!(!response.to_string().contains("never-forward"));
    for invalid in ["", "secret\r\nheader", &"x".repeat(64 * 1024 + 1)] {
        let invalid = invalid.to_owned();
        rpc.set_attestation_provider(move || {
            let invalid = invalid.clone();
            Box::pin(async move { Ok(invalid) })
        });
        rpc.receive(r#"{"id":3,"method":"attestation/generate","params":{}}"#)
            .unwrap();
        let response = messages.recv().await.unwrap();
        assert_eq!(response["error"]["code"], -32001);
        assert!(!response.to_string().contains("secret"));
        tokio::task::yield_now().await;
    }
    rpc.set_attestation_provider(|| {
        Box::pin(async { Err(Error::new("PROOF", "private provider error")) })
    });
    rpc.receive(r#"{"id":4,"method":"attestation/generate","params":{}}"#)
        .unwrap();
    assert!(
        !messages
            .recv()
            .await
            .unwrap()
            .to_string()
            .contains("private provider error")
    );
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn attestation_is_bounded_and_cancelled_with_its_connection() {
    let (rpc, mut messages) = test_rpc();
    rpc.set_attestation_provider(|| Box::pin(std::future::pending()));
    rpc.receive(r#"{"id":1,"method":"attestation/generate","params":{}}"#)
        .unwrap();
    rpc.receive(r#"{"id":2,"method":"attestation/generate","params":{}}"#)
        .unwrap();
    let busy = messages.recv().await.unwrap();
    assert_eq!(busy["id"], 2);
    assert_eq!(busy["error"]["code"], -32001);
    rpc.close();
    tokio::time::timeout(Duration::from_secs(1), async {
        while rpc.inner.attestation_active.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(messages.try_recv().is_err());
}

#[tokio::test]
async fn attestation_timeout_releases_provider_slot() {
    let (rpc, mut messages) = test_rpc();
    rpc.set_attestation_provider(|| Box::pin(std::future::pending()));
    rpc.receive(r#"{"id":1,"method":"attestation/generate","params":{}}"#)
        .unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(10), messages.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply["error"]["code"], -32001);
    tokio::task::yield_now().await;
    assert!(!rpc.inner.attestation_active.load(Ordering::SeqCst));
}

#[tokio::test]
async fn correlates_out_of_order_responses_and_redacts_errors() {
    let (rpc, mut messages) = test_rpc();
    let a = rpc.clone();
    let a = tokio::spawn(async move { a.request("a", json!({})).await });
    let first = messages.recv().await.unwrap();
    let b = rpc.clone();
    let b = tokio::spawn(async move { b.request("b", json!({})).await });
    let second = messages.recv().await.unwrap();
    rpc.receive(&json!({"id":second["id"],"result":{"value":2}}).to_string())
        .unwrap();
    rpc.receive(&json!({"id":first["id"],"error":{"message":"secret"}}).to_string())
        .unwrap();
    assert_eq!(b.await.unwrap().unwrap()["value"], 2);
    assert!(!a.await.unwrap().unwrap_err().to_string().contains("secret"));
    assert!(rpc.inner.pending.lock().unwrap().is_empty());
}

#[tokio::test]
async fn remote_errors_keep_method_code_and_safe_reason_without_replay() {
    let (rpc, mut messages) = test_rpc();
    for (native_code, message, expected_code, reason) in [
        (
            -32600,
            "dynamic tool input schema is not supported for secret: private prompt",
            "RPC_REMOTE",
            "inputSchema",
        ),
        (
            -32600,
            "dynamic tool namespace collides with a reserved Responses API namespace: secret",
            "RPC_REMOTE",
            "保留命名空间冲突",
        ),
        (
            -32001,
            "Server overloaded; retry later.",
            "RPC_QUEUE_FULL",
            "接收队列已满",
        ),
        (
            -32001,
            "Server overloaded; retry later. private",
            "RPC_REMOTE",
            "详情已隐藏",
        ),
        (
            -32001,
            "private attestation failure",
            "RPC_REMOTE",
            "详情已隐藏",
        ),
        (
            -32603,
            "Server overloaded; retry later.",
            "RPC_REMOTE",
            "内部错误",
        ),
        (-32602, "private prompt", "RPC_REMOTE", "请求参数无效"),
        (-32603, "private internal error", "RPC_REMOTE", "内部错误"),
        (
            -32601,
            "private unsupported method",
            "RPC_METHOD_UNSUPPORTED",
            "不支持此接口",
        ),
    ] {
        let request_rpc = rpc.clone();
        let task =
            tokio::spawn(async move { request_rpc.request("thread/start", json!({})).await });
        let sent = messages.recv().await.unwrap();
        rpc.receive(&json!({"id":sent["id"],"error":{"code":native_code,"message":message,"data":{"token":"secret"}}}).to_string()).unwrap();
        let error = task.await.unwrap().unwrap_err();
        assert_eq!(error.code, expected_code);
        assert!(error.message.contains("thread/start"));
        assert!(error.message.contains(&native_code.to_string()));
        assert!(error.message.contains(reason), "{}", error.message);
        assert!(!error.message.contains("private"));
        assert!(!error.message.contains("secret"));
        assert!(rpc.inner.pending.lock().unwrap().is_empty());
        assert!(messages.try_recv().is_err());
        assert!(!rpc.is_closed());
    }
}

#[tokio::test]
async fn overloaded_turn_start_is_reported_once_and_does_not_close_the_rpc() {
    let (rpc, mut messages) = test_rpc();
    let sender = rpc.clone();
    let pending = tokio::spawn(async move {
        sender
            .request("turn/start", json!({"threadId":"local"}))
            .await
    });
    let sent = messages.recv().await.unwrap();
    assert_eq!(sent["method"], "turn/start");
    rpc.receive(&json!({"id":sent["id"],"error":{"code":-32001,"message":"Server overloaded; retry later."}}).to_string()).unwrap();
    let error = pending.await.unwrap().unwrap_err();
    assert_eq!(error.code, "RPC_QUEUE_FULL");
    assert_eq!(crate::client_api::client_error_payload(&error).0, 503);
    assert!(messages.try_recv().is_err());
    assert!(rpc.inner.pending.lock().unwrap().is_empty());
    assert!(!rpc.is_closed());
}

#[tokio::test]
async fn cancellation_timeout_and_disconnect_release_slots_without_replay() {
    let (rpc, mut messages) = test_rpc();
    let task_rpc = rpc.clone();
    let task = tokio::spawn(async move { task_rpc.request("cancel", json!({})).await });
    messages.recv().await.unwrap();
    task.abort();
    let _ = task.await;
    assert!(rpc.inner.pending.lock().unwrap().is_empty());
    assert_eq!(
        rpc.request_timeout("timeout", json!({}), Duration::from_millis(10))
            .await
            .unwrap_err()
            .code,
        "RPC_TIMEOUT"
    );
    assert_eq!(messages.recv().await.unwrap()["method"], "timeout");
    assert!(messages.try_recv().is_err());
    assert!(rpc.inner.pending.lock().unwrap().is_empty());
    let task_rpc = rpc.clone();
    let task = tokio::spawn(async move { task_rpc.request("disconnect", json!({})).await });
    messages.recv().await.unwrap();
    rpc.close();
    assert_eq!(task.await.unwrap().unwrap_err().code, "RPC_CLOSED");
}

#[tokio::test]
async fn callbacks_are_rejected_and_protocol_failures_close_stdio() {
    let (rpc, mut messages) = test_rpc();
    let mut events = rpc.subscribe();
    rpc.receive(r#"{"id":1,"method":"account/chatgptAuthTokens/refresh","params":{"secret":"never-forward"}}"#).unwrap();
    let rejected = messages.recv().await.unwrap();
    assert_eq!(rejected["error"]["code"], -32601);
    assert!(
        !events
            .recv()
            .await
            .unwrap()
            .to_string()
            .contains("never-forward")
    );
    let (client, mut server) = tokio::io::duplex(1024);
    let (reader, writer) = tokio::io::split(client);
    let rpc = Rpc::from_io(reader, writer);
    use tokio::io::AsyncWriteExt;
    server.write_all(b"{bad json}\n").await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while !rpc.is_closed() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(rpc.request("after-close", json!({})).await.is_err());
}

#[tokio::test]
async fn quota_subscribers_ignore_tokens_and_claim_each_update_only_once() {
    let (rpc, _messages) = test_rpc();
    let mut first = rpc.subscribe_quota();
    let mut second = rpc.subscribe_quota();
    for _ in 0..600 {
        rpc.publish(json!({"method":"item/agentMessage/delta","params":{"threadId":"first","delta":"text"}}));
    }
    assert!(matches!(
        first.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
    rpc.publish(
        json!({"method":"account/rateLimits/updated","params":{"rateLimits":{"usedPercent":50}}}),
    );
    let one = first.recv().await.unwrap();
    let two = second.recv().await.unwrap();
    assert!(std::sync::Arc::ptr_eq(&one, &two));
    assert!(one.claim());
    assert!(!two.claim());
    rpc.publish(
        json!({"method":"account/rateLimits/updated","params":{"rateLimits":{"usedPercent":60}}}),
    );
    assert!(second.recv().await.unwrap().claim());
}

#[tokio::test]
async fn concurrent_config_reads_are_scoped_to_one_host_and_directory_without_caching() {
    use std::path::Path;
    let (rpc, mut frames) = test_rpc();
    let (other, mut separate) = test_rpc();
    let a = Path::new("a");
    let mut first = Box::pin(rpc.provider_config(a));
    let mut same = Box::pin(rpc.provider_config(a));
    let mut different = Box::pin(rpc.provider_config(Path::new("b")));
    let mut elsewhere = Box::pin(other.provider_config(a));
    for read in [&mut first, &mut same, &mut different, &mut elsewhere] {
        assert!(futures_util::poll!(read).is_pending());
    }
    let request_a = frames.try_recv().unwrap();
    let request_b = frames.try_recv().unwrap();
    let other_a = separate.try_recv().unwrap();
    assert!(frames.try_recv().is_err());
    assert_eq!(
        request_a["params"],
        json!({"cwd":"a","includeLayers":false})
    );
    assert_eq!(request_b["params"]["cwd"], "b");
    for (host, request, name) in [
        (&other, other_a, "other"),
        (&rpc, request_b, "b"),
        (&rpc, request_a, "first"),
    ] {
        assert_eq!(request["method"], "config/read");
        host.receive(&json!({"id":request["id"],"result":{"model":name}}).to_string())
            .unwrap();
    }
    assert_eq!(elsewhere.await.unwrap()["model"], "other");
    assert_eq!(different.await.unwrap()["model"], "b");
    assert_eq!(first.await.unwrap()["model"], "first");
    // Even with the other reader suspended, do not return a completed read.
    let mut fresh = Box::pin(rpc.provider_config(a));
    assert!(futures_util::poll!(&mut fresh).is_pending());
    let request = frames.try_recv().unwrap();
    rpc.receive(&json!({"id":request["id"],"result":{"model":"new"}}).to_string())
        .unwrap();
    assert_eq!(same.await.unwrap()["model"], "first");
    assert_eq!(fresh.await.unwrap()["model"], "new");
}

#[tokio::test]
async fn abandoned_config_read_cannot_strand_followers_or_cache_failures() {
    let (rpc, mut frames) = test_rpc();
    let read = || Box::pin(rpc.provider_config(std::path::Path::new("worker")));
    let (mut leader, mut follower) = (read(), read());
    assert!(futures_util::poll!(&mut leader).is_pending());
    assert!(futures_util::poll!(&mut follower).is_pending());
    let old = frames.try_recv().unwrap();
    assert!(frames.try_recv().is_err());
    drop(leader);
    assert!(futures_util::poll!(&mut follower).is_pending());
    let new = frames.try_recv().unwrap();
    assert_ne!(old["id"], new["id"]);
    rpc.receive(&json!({"id":new["id"],"error":{"code":-32001,"message":"gone"}}).to_string())
        .unwrap();
    assert!(follower.await.is_err());
    let mut retry = read();
    assert!(futures_util::poll!(&mut retry).is_pending());
    assert_eq!(frames.try_recv().unwrap()["method"], "config/read");
    rpc.close();
    assert_eq!(retry.await.unwrap_err().code, "RPC_CLOSED");
    assert!(rpc.inner.pending.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn start_capacity_only_bounds_new_threads_and_releases_on_drop_timeout_and_close() {
    let (rpc, mut frames) = test_rpc();
    let (other, _) = test_rpc();
    let mut held = Vec::new();
    for _ in 0..4 {
        held.push(rpc.response_start().await.unwrap());
    }
    let before = tokio::time::Instant::now();
    assert_eq!(
        rpc.preconnect_responses_thread(json!({}))
            .await
            .unwrap_err()
            .code,
        "RPC_BACKPRESSURE"
    );
    assert_eq!(before.elapsed(), Duration::ZERO);
    assert!(frames.try_recv().is_err());
    let mut waiter = Box::pin(rpc.response_start());
    assert!(futures_util::poll!(&mut waiter).is_pending());
    let _separate = other.response_start().await.unwrap();
    // Unrelated callbacks and existing turns can still use the RPC queue.
    let mut turn = Box::pin(rpc.request("turn/start", json!({"threadId":"existing"})));
    assert!(futures_util::poll!(&mut turn).is_pending());
    let req = frames.try_recv().unwrap();
    assert_eq!(req["method"], "turn/start");
    rpc.receive(&json!({"id":req["id"],"result":{}}).to_string())
        .unwrap();
    turn.await.unwrap();
    drop(waiter);
    assert_eq!(
        rpc.response_start().await.err().unwrap().code,
        "RPC_BACKPRESSURE"
    );
    assert!(frames.try_recv().is_err());
    drop(held.pop());
    let start = rpc.response_start().await.unwrap();
    let mut sent = Box::pin(start.send(json!({})));
    assert!(futures_util::poll!(&mut sent).is_pending());
    assert_eq!(frames.try_recv().unwrap()["method"], "thread/start");
    let mut queued = Box::pin(rpc.response_start());
    assert!(futures_util::poll!(&mut queued).is_pending());
    assert_eq!(sent.await.unwrap_err().code, "RPC_TIMEOUT");
    let _recovered = queued.await.unwrap();
    let mut disconnected = Box::pin(rpc.response_start());
    assert!(futures_util::poll!(&mut disconnected).is_pending());
    rpc.close();
    assert_eq!(disconnected.await.err().unwrap().code, "RPC_CLOSED");
    assert!(frames.try_recv().is_err());
    assert!(rpc.inner.pending.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn stalled_response_drains_in_order_and_next_turn_survives_previous_overflow() {
    let (rpc, mut frames) = test_rpc();
    let provider = crate::provider::Provider {
        execution: Default::default(),
        id: "p".into(),
        model: "m".into(),
        base_url: "http://127.0.0.1/v1".into(),
        auth: "api-key".into(),
        forward_headers: vec![],
        required_headers: vec![],
        mcp_servers: vec![],
    };

    let mut sibling = rpc.subscribe_thread("sibling");
    for (turn, count) in [("overloaded", 9000), ("next", 2048)] {
        let (tx, mut rx) = mpsc::channel(1);
        let active = rpc.clone();
        let provider = provider.clone();
        let work = tokio::spawn(async move {
            let dir = tempfile::tempdir().unwrap();
            // Plain user input travels via turn/start. Include prior history so
            // the test actually exercises injection echoes under backpressure.
            let request = crate::responses::Request::parse(json!({"model":"m","input":[
                {"role":"developer","content":"prior context"},
                {"role":"user","content":"continue"}
            ],"stream":true}))
            .unwrap();
            crate::responses::run(
                &active,
                &provider,
                dir.path(),
                &request,
                &request.input,
                tx,
                CancellationToken::new(),
            )
            .await
        });
        let downstream = async {
            for (method, result) in [
                (
                    "thread/start",
                    json!({"thread":{"id":"t"},"model":"m","modelProvider":"p","sandbox":{"type":"readOnly"},"approvalPolicy":"untrusted"}),
                ),
                ("thread/inject_items", json!({})),
                ("turn/start", json!({"turn":{"id":turn}})),
            ] {
                let frame = frames.recv().await.unwrap();
                assert_eq!(frame["method"], method);
                if method == "thread/inject_items" {
                    assert_eq!(frame["params"]["items"][0]["role"], "developer");
                }
                if method == "thread/inject_items" && turn == "next" {
                    let echo = json!({"method":"rawResponseItem/completed","params":{"threadId":"t","turnId":"auto-compact-0","item":{"type":"message"}}}).to_string();
                    for _ in 0..9000 {
                        rpc.receive(&echo).unwrap();
                    }
                }
                rpc.receive(&json!({"id":frame["id"],"result":result}).to_string())
                    .unwrap();
            }
            assert_eq!(rx.recv().await.unwrap()["type"], "response.created");
            // Leave the one-slot output queue full while the RPC reader runs.
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert_eq!(rx.len(), 1);
            let mut expected = String::new();
            for n in 0..count {
                let delta = format!("{n}界");
                expected.push_str(&delta);
                rpc.receive(&json!({"method":"item/agentMessage/delta","params":{"threadId":"t","turnId":turn,"itemId":"msg","delta":delta}}).to_string()).unwrap();
            }
            rpc.receive(&json!({"method":"thread/status/changed","params":{"threadId":"sibling","turnId":turn}}).to_string()).unwrap();
            assert_eq!(sibling.recv().await.unwrap()["params"]["turnId"], turn);
            for event in [
                json!({"method":"rawResponseItem/completed","params":{"threadId":"t","turnId":turn,"item":{"type":"message","id":"msg","role":"assistant","content":[{"type":"output_text","text":expected}]}}}),
                json!({"method":"rawResponse/completed","params":{"threadId":"t","turnId":turn,"usage":{"inputTokens":10,"outputTokens":2,"totalTokens":12}}}),
                json!({"method":"turn/completed","params":{"threadId":"t","turn":{"id":turn,"status":"completed"}}}),
            ] {
                rpc.receive(&event.to_string()).unwrap();
            }
            tokio::time::sleep(Duration::from_secs(7)).await;
            let mut text = String::new();
            let mut terminal = None;
            let mut sequence = 1;
            while let Some(event) = rx.recv().await {
                assert!(terminal.is_none());
                assert_eq!(event["sequence_number"], sequence);
                sequence += 1;
                match event["type"].as_str().unwrap() {
                    "response.output_text.delta" => text.push_str(event["delta"].as_str().unwrap()),
                    "response.completed" | "response.failed" => terminal = Some(event),
                    _ => {}
                }
            }
            let terminal = terminal.expect("missing terminal");
            if turn == "next" {
                assert_eq!(text, expected);
                assert_eq!(terminal["type"], "response.completed");
                assert_eq!(
                    terminal["response"]["output"][0]["content"][0]["text"],
                    expected
                );
            } else {
                assert_eq!(terminal["type"], "response.failed");
                assert_eq!(terminal["response"]["error"]["code"], "STREAM_BACKPRESSURE");
            }
        };
        tokio::time::timeout(Duration::from_secs(30), downstream)
            .await
            .unwrap();
        let summary = work.await.unwrap().unwrap();
        assert!(summary.cleanup_confirmed);
        if turn == "next" {
            assert_eq!(summary.outcome, "completed");
            assert_eq!(summary.delta_count, count);
            assert_eq!(summary.usage.unwrap().total_tokens, 12);
        } else {
            assert_eq!(summary.outcome, "failed");
            assert_eq!(summary.error_code.as_deref(), Some("STREAM_BACKPRESSURE"));
        }
        assert!(
            frames.try_recv().is_err(),
            "no duplicate submission or interrupt"
        );
    }
}

#[tokio::test]
async fn native_session_buffers_bursts_and_only_filters_synthetic_input_echoes() {
    let (rpc, mut frames) = test_rpc();
    let mut session = rpc.subscribe_session();
    let echo = json!({"method":"rawResponseItem/completed","params":{"threadId":"t","turnId":"auto-compact-1"}});
    rpc.receive(&echo.to_string()).unwrap();
    assert_eq!(
        session.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    );
    let mut callback = echo.clone();
    callback["id"] = json!(5);
    rpc.receive(&callback.to_string()).unwrap();
    assert_eq!(frames.recv().await.unwrap()["id"], 5);
    assert_eq!(
        session.recv().await.unwrap()["method"],
        "bridge/callbackRejected"
    );
    let mut real = echo;
    real["params"]["turnId"] = json!("generated");
    rpc.receive(&real.to_string()).unwrap();
    for index in 0..1024 {
        rpc.receive(&json!({"method":"item/agentMessage/delta","params":{"threadId":"t","turnId":"generated","delta":index.to_string()}}).to_string()).unwrap();
    }
    assert_eq!(session.recv().await.unwrap(), real);
    for index in 0..1024 {
        assert_eq!(
            session.recv().await.unwrap()["params"]["delta"],
            index.to_string()
        );
    }
}
